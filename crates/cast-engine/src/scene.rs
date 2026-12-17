//! Scenes: a recording of several sources at once, composed on the GPU. Each source has its own capture thread with a
//! GL context that shares textures with the compositor's: it copies its newest frame into one of three textures of its
//! own and marks it with a fence. The compositor, at the recording's frame rate and in the context the encoder works
//! in, waits for those fences on the GPU, draws every layer onto the canvas (placed, cropped and trimmed, turned,
//! masked, chroma keyed, colour adjusted, with an opacity; bottom to top, one draw each) and hands the canvas to the
//! encoder as a frame. No frame goes through the CPU.
//!
//! A layer whose background is blurred keeps the person in it sharp: its source gets a segmentation worker
//! ([`crate::blur`]) fed by its capture thread with a small frame read back from the GPU now and then (only that small
//! frame reaches the CPU); the compositor uploads the newest person mask as a small texture when it changed and blurs
//! around it (a few passes at a fraction of the layer's size, before its draw).
//!
//! A recording's sources stay captured for the whole recording, on the air or not (like a studio's): the captures of
//! every scene it may switch to start with it ([`SceneCapture::keep`]), and a switch draws from the running ones, so
//! none is ever restarted (a webcam reopened, a screencast asked for again) and the scene coming in shows its sources
//! from its first canvas. A source no scene of the recording shows any more (a preview showing another scene) stops
//! once no scene on the air draws from it, after its transition, and everything it held on the GPU goes with it. A
//! source off the air whose background a scene blurs keeps its segmentation loaded but idle (fed nothing).
//!
//! A source lost during a recording (a window closed, a camera unplugged, its PipeWire node gone) does not end it: one
//! closed window must not end a live show. Its layer is no longer drawn (what is under it shows, never a frozen
//! picture), it is logged, listed in [`LostSources`] (the recording's status) and told at once (the daemon's event).
//! A capture is never moved to another node; when the source is back ([`SceneCapture::relink`], or the next switch to a
//! scene that shows it) it is captured anew in the same place, under the same checks as at the start (a window still
//! the approved app's, a camera the very node approved), and it leaves the list.
//!
//! A picture (a background, a name tag) is no capture: its file is read once when the layer first appears, and the
//! compositor uploads it once as a texture of its own, drawn with its transparency over the layers under it (frames of
//! the screen are opaque). The app may change what a picture shows while the scene is on the air (the live captions it
//! draws): [`SceneCapture::refresh_picture`] reads the file at the same path again, under the same rules, and the
//! compositor writes the new pixels into the picture's texture before its next canvas (the same texture when the size
//! is the same: nothing is allocated). A picture captures nothing, so this asks nobody.
//!
//! A layer may be drawn in some formats only (`formats`): the app's captions, wrapped to each format's own place, are a
//! picture per format.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use cast_capture::video::{StreamFormat, VideoCapture, VideoSink};
use cast_capture::ScreenCast;
use cast_core::clock::monotonic_ns;
use cast_core::{fourcc, tr, trf, Format, FormatPlaces, Place, Rect, Source, TextureFrame, VideoFrame};
use cast_encode::gl::{LayerEffects, LayerMask};
use cast_encode::{Fence, GlContext, ShareRoot};
use serde::{Deserialize, Serialize};

use crate::blur::{Segmentation, SegmentationStats, Worker, SAMPLE_H, SAMPLE_W};

/// How long a media file has to show its first picture (or start its sound) when its layer first appears.
const MEDIA_START: Duration = Duration::from_secs(10);

/// Why a layer shown only while its window has the focus cannot be drawn (English: translate with `tr`).
pub const FOCUS_UNKNOWN: &str = cast_core::i18n::n_(
    "Showing a window only while it has the focus needs a compositor that says which window has it (niri); this session's does not",
);

/// At most this many layers in a scene (each is a capture of its own).
pub const MAX_LAYERS: usize = 8;

/// The largest radius or feather of a mask, canvas pixels.
pub const MAX_MASK_PX: f32 = 2000.0;
/// No frame is this many pixels wide or tall: a trim that takes this much of a side leaves nothing of any picture.
const MAX_FRAME_SIDE: u64 = 16384;

/// One source of a scene and where it goes. Every effect is optional: a layer without them (the JSON of before) is
/// drawn as it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layer {
    pub source: Source,
    /// Where it goes on the canvas (stretched to it; it may stick out of any side, left and top as right and bottom:
    /// the canvas cuts it).
    pub place: Place,
    /// The part of the source it shows (the whole when none).
    #[serde(default)]
    pub crop: Option<Rect>,
    /// 0 (invisible) to 1 (opaque).
    #[serde(default = "opaque")]
    pub opacity: f32,
    /// Pixels cut from each side of what it shows (after `crop`), against the frame's real size when drawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim: Option<Trim>,
    /// Degrees clockwise around the centre of `place`, -360 to 360.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rotation: f32,
    /// The shape it is cut to (the whole place when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask: Option<Mask>,
    /// A colour that becomes transparent (a green screen).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_key: Option<ChromaKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<ColorAdjust>,
    /// The background blurred around the person (a camera's, a window's or a screen's layer; never a picture's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_blur: Option<BackgroundBlur>,
    /// Where it goes in the other formats a recording makes at the same time (9:16, 1:1), each in that format's canvas
    /// pixels; a format left out puts it where the whole canvas, fitted to that format and centred, does
    /// ([`cast_core::formats::fitted_place`]).
    #[serde(default, skip_serializing_if = "FormatPlaces::is_empty")]
    pub places: FormatPlaces,
    /// The formats it is drawn in (every one when empty): a picture made for one format's place (the captions, wrapped
    /// to its width) is not drawn stretched in another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<Format>,
    /// Drawn only while its window has the focus (a window's layer only): the compositor says which window has it
    /// ([`crate::focus`]); while that is not known, it is not drawn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_focused: bool,
}

fn opaque() -> f32 {
    1.0
}

fn is_zero(v: &f32) -> bool {
    *v == 0.0
}

/// Pixels cut from each side of a layer's picture; a side left out cuts nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Trim {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

/// The shape a layer is cut to, in its place (it turns with it). Sizes in canvas pixels, 0 to [`MAX_MASK_PX`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "lowercase")]
pub enum Mask {
    /// The place's rectangle, its corners rounded by `radius`, its edges soft over `feather`.
    Rect {
        #[serde(default)]
        radius: f32,
        #[serde(default)]
        feather: f32,
    },
    /// The ellipse that fills the place, its edge soft over `feather`.
    Ellipse {
        #[serde(default)]
        feather: f32,
    },
    /// A linear fade to transparent toward `angle` degrees (0: the right, 90, the default: the bottom), over the last
    /// `feather` pixels before the far edge (0: across the whole layer).
    Gradient {
        #[serde(default = "toward_the_bottom")]
        angle: f32,
        #[serde(default)]
        feather: f32,
    },
}

fn toward_the_bottom() -> f32 {
    90.0
}

/// Pixels near `color` become transparent, with a soft edge, and lose its tint at the edges (spill).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromaKey {
    /// Red, green, blue.
    pub color: [u8; 3],
    /// How far from the colour a pixel still goes, 0 to 1.
    #[serde(default = "key_tolerance")]
    pub tolerance: f32,
}

fn key_tolerance() -> f32 {
    0.3
}

/// The background of a layer blurred, the person in it kept sharp (found by a model that runs on this computer).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackgroundBlur {
    /// Off: drawn as it is (and nothing is segmented).
    #[serde(default = "yes")]
    pub on: bool,
    /// How strong, 0 (none) to 1 (the strongest: a gaussian of 3 % of the layer's height).
    #[serde(default = "blur_strength")]
    pub strength: f32,
}

fn yes() -> bool {
    true
}

fn blur_strength() -> f32 {
    0.6
}

/// A colour adjustment, each -100 to 100 (0: none).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorAdjust {
    /// Toward red (warmer) or blue (cooler).
    pub temperature: f32,
    /// Around mid-grey: -100 is flat grey, 100 twice the contrast.
    pub contrast: f32,
}

impl Layer {
    /// A layer of `source` at `place`, as it is (no crop, opaque, no effect).
    pub fn plain(source: Source, place: impl Into<Place>) -> Layer {
        Layer {
            source,
            place: place.into(),
            crop: None,
            opacity: 1.0,
            trim: None,
            rotation: 0.0,
            mask: None,
            chroma_key: None,
            color: None,
            background_blur: None,
            places: FormatPlaces::default(),
            formats: Vec::new(),
            only_focused: false,
        }
    }

    /// Whether it is drawn now, `focused` being the window that has the focus: always, unless it shows only while its
    /// window has the focus.
    pub fn shown_with(&self, focused: &crate::focus::Focused) -> bool {
        shown_with(&self.source, self.only_focused, focused)
    }

    /// Where it goes in format `f` of a scene whose canvas is `main`: its place there, or the fitted one.
    pub fn place_in(&self, f: Format, main: (u32, u32)) -> Place {
        cast_core::formats::place_in(self.place, &self.places, main, f)
    }

    /// Whether it is drawn in format `f`.
    pub fn shows_in(&self, f: Format) -> bool {
        self.formats.is_empty() || self.formats.contains(&f)
    }

    /// How strong its background blur is, when it is blurred at all (on, and stronger than nothing).
    pub fn blur_strength(&self) -> Option<f32> {
        self.background_blur.filter(|b| b.on && b.strength > 0.0).map(|b| b.strength)
    }

    /// The effects as the compositor draws them.
    pub fn effects(&self) -> LayerEffects {
        let t = self.trim.unwrap_or_default();
        LayerEffects {
            trim: [t.top, t.right, t.bottom, t.left],
            rotation_deg: self.rotation,
            mask: match self.mask {
                None => LayerMask::None,
                Some(Mask::Rect { radius, feather }) => LayerMask::Rect { radius, feather },
                Some(Mask::Ellipse { feather }) => LayerMask::Ellipse { feather },
                Some(Mask::Gradient { angle, feather }) => LayerMask::Gradient { angle_deg: angle, feather },
            },
            chroma_key: self.chroma_key.map(|k| (k.color, k.tolerance)),
            temperature: self.color.map_or(0.0, |c| c.temperature),
            contrast: self.color.map_or(0.0, |c| c.contrast),
            picture_alpha: self.source.is_file(),
            background_blur: self.blur_strength(),
        }
    }

    /// Refuses effects the compositor cannot draw (out of range, not numbers, a trim that leaves nothing).
    fn check_effects(&self) -> Result<(), String> {
        if !(-360.0..=360.0).contains(&self.rotation) {
            return Err(tr("A layer's rotation goes from -360 to 360 degrees").into());
        }
        let px = |v: f32| (0.0..=MAX_MASK_PX).contains(&v);
        match self.mask {
            Some(Mask::Rect { radius, feather }) if !px(radius) || !px(feather) => {
                return Err(tr("A layer's mask radius and feather go from 0 to 2000 px").into())
            }
            Some(Mask::Ellipse { feather }) | Some(Mask::Gradient { feather, .. }) if !px(feather) => {
                return Err(tr("A layer's mask radius and feather go from 0 to 2000 px").into())
            }
            Some(Mask::Gradient { angle, .. }) if !(-360.0..=360.0).contains(&angle) => {
                return Err(tr("A layer's mask angle goes from -360 to 360 degrees").into())
            }
            _ => {}
        }
        if self.only_focused && !matches!(self.source, Source::Window { .. }) {
            return Err(tr("Only a window's layer can be shown only while it has the focus").into());
        }
        if self.chroma_key.is_some_and(|k| !(0.0..=1.0).contains(&k.tolerance)) {
            return Err(tr("A layer's chroma key tolerance goes from 0 to 1").into());
        }
        if self.color.is_some_and(|c| !(-100.0..=100.0).contains(&c.temperature) || !(-100.0..=100.0).contains(&c.contrast)) {
            return Err(tr("A layer's temperature and contrast go from -100 to 100").into());
        }
        if let Some(b) = self.background_blur {
            if !(0.0..=1.0).contains(&b.strength) {
                return Err(tr("A layer's background blur strength goes from 0 to 1").into());
            }
            if b.on && self.source.is_file() {
                return Err(tr("The background blur is for a camera's, a window's or a screen's layer, not a picture's").into());
            }
        }
        if let Some(t) = self.trim {
            // against what is known of the picture now (the crop, an area's size); the frame decides the rest when drawn
            let (w, h) = layer_crop(&self.source, self.crop)
                .flatten()
                .map_or((MAX_FRAME_SIDE, MAX_FRAME_SIDE), |c| (u64::from(c.width).min(MAX_FRAME_SIDE), u64::from(c.height).min(MAX_FRAME_SIDE)));
            if u64::from(t.left) + u64::from(t.right) >= w || u64::from(t.top) + u64::from(t.bottom) >= h {
                return Err(tr("A layer's trim must leave part of its picture").into());
            }
        }
        Ok(())
    }
}

/// What a recording shows when it is more than one source: a canvas of the recording's size and its layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub width: u32,
    pub height: u32,
    /// Bottom to top.
    pub layers: Vec<Layer>,
}

impl Scene {
    /// Refuses a scene the compositor cannot draw (sizes, counts, opacities), with a reason for people.
    pub fn check(&self) -> Result<(), String> {
        if !(16..=7680).contains(&self.width)
            || !(16..=4320).contains(&self.height)
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return Err(tr("The scene's size must be even, from 16 × 16 to 7680 × 4320").into());
        }
        // at most MAX_LAYERS drawn in each format (a layer drawn in one format only counts there)
        if self.layers.is_empty() || Format::ALL.iter().any(|f| self.layers.iter().filter(|l| l.shows_in(*f)).count() > MAX_LAYERS) {
            return Err(trf("A scene has from 1 to {n} layers", &[("n", MAX_LAYERS.to_string())]));
        }
        for l in &self.layers {
            if !cast_core::formats::place_fits(l.place, (self.width, self.height)) {
                return Err(tr("A layer's place must be on the canvas and not empty").into());
            }
            // its own places in the other formats, each on that format's canvas (a fitted one always is)
            for f in Format::ALL {
                if l.places.get(f).is_some_and(|p| !cast_core::formats::place_fits(p, f.canvas((self.width, self.height)))) {
                    return Err(trf("A layer's place in {format} must be on that canvas and not empty", &[("format", f.name().to_string())]));
                }
            }
            if l.crop.is_some_and(|c| c.width == 0 || c.height == 0) {
                return Err(tr("A layer's crop must not be empty").into());
            }
            if !(0.0..=1.0).contains(&l.opacity) {
                return Err(tr("A layer's opacity goes from 0 to 1").into());
            }
            if matches!(&l.source, Source::Image { path } if !path.is_absolute()) {
                return Err(tr("A picture's path must be absolute").into());
            }
            // (no "..": what the person reads is where the file is)
            let up = |p: &std::path::Path| p.components().any(|c| c == std::path::Component::ParentDir);
            if matches!(&l.source, Source::Media { path, .. } if !path.is_absolute() || up(path)) {
                return Err(tr("A media file's path must be absolute, with no .. in it").into());
            }
            // an area too small or past any screen: refused, never drawn as its whole monitor
            l.source.check_area()?;
            l.check_effects()?;
        }
        Ok(())
    }
}

/// What the compositor draws into: the encoder's side of a scene (the recording's video state), or the preview's.
/// Runs on the compositor's thread.
pub trait SceneSink: VideoSink {
    /// The GL context the canvas is drawn in (the encoder's, once it is open), current on this thread.
    fn gl(&mut self) -> Option<&mut GlContext>;

    /// Whether a canvas is wanted at `now_ns` (a preview nobody looks at wants none: nothing is drawn for it).
    fn wanted(&self, _now_ns: u64) -> bool {
        true
    }

    /// Whether the canvas of format `f` is wanted (a format whose encoder could not open is not drawn at all).
    fn draws(&self, _f: Format) -> bool {
        true
    }

    /// Whether the canvas of the `k`-th source drawn alone is wanted (one whose encoder could not open is not drawn).
    fn draws_iso(&self, _k: usize) -> bool {
        true
    }

    /// A tick's drawing begins (a benchmark marks the GPU's clock here).
    fn tick_begins(&mut self) {}

    /// `ticks` canvases due before `now_ns` were never drawn (the compositor was late: a stall, a slow encoder): frames
    /// missing from the recording, to be counted as lost, never hidden.
    fn missed(&mut self, _ticks: u64, _now_ns: u64) {}

    /// This tick's canvases, one per format the capture draws, the scene's own first (see [`SceneCapture::start`]), then
    /// one per source drawn alone ([`SceneCapture::start_outputs`]): all drawn from the same frames of the sources, so
    /// every canvas shows the same moment. A canvas [`SceneSink::draws`] or [`SceneSink::draws_iso`] turned down has id
    /// 0. By default only the first goes on, as a frame.
    fn canvases(&mut self, canvases: &[TextureFrame], now_ns: u64) {
        if let Some(c) = canvases.first() {
            self.frame(&VideoFrame::Texture(*c), now_ns);
        }
    }

    /// From this tick's canvas on (`now_ns`), format `format`'s canvas (`canvas` its size) shows the captions' words in
    /// `boxes` (none: no caption): said once at each change, before that tick's [`SceneSink::canvases`].
    fn burned(&mut self, _format: Format, _canvas: (u32, u32), _boxes: &[cast_core::burned::Boxed], _now_ns: u64) {}
}

/// Whether `source` is drawn now, `focused` being the window that has the focus: always, unless it shows only while its
/// window has the focus (`only_focused`).
fn shown_with(source: &Source, only_focused: bool, focused: &crate::focus::Focused) -> bool {
    match (source, only_focused) {
        (_, false) => true,
        (Source::Window { id }, true) => focused.is(*id),
        // (refused by the check: never drawn)
        (_, true) => false,
    }
}

/// A source drawn alone on a canvas of its own every tick, for its ISO file ([`SceneCapture::start_outputs`]), fitted to
/// the scene's canvas with its proportions, whether a scene on the air shows it or not: never more of it than each
/// layer of the recording's scenes that shows it shows ([`IsoSource::of`]); covered as the recording covers it,
/// nothing of it while it is lost.
#[derive(Clone, Debug, PartialEq)]
pub struct IsoSource {
    pub source: Source,
    /// A layer of it shows only while its window has the focus: alone, it shows only then too (what the person keeps
    /// out of the recording is out of its ISO file).
    pub only_focused: bool,
    /// Each different part of it a layer shows (its crop and its trim: top, right, bottom, left): alone, only what all
    /// of them show.
    pub parts: Vec<(Option<Rect>, [u32; 4])>,
    /// The shape its layers cut it to, once with the size of each place it is cut in (each format a layer is drawn
    /// in): alone, cut at least as much as in each of them (one shape, in one part of it: [`IsoSource::of`]).
    pub masks: Vec<(Mask, (u32, u32))>,
    /// The strongest background blur of its layers (alone, the background is blurred as much).
    pub blur: Option<f32>,
}

impl IsoSource {
    /// `source` alone as `layers` (every layer of the recording's scenes that shows it) let it show, drawn in
    /// `formats` of a scene whose canvas is `main`: only the part every one of them shows, cut to their shape, its
    /// background blurred as the most blurred one does, shown only with the focus when one is. Why it cannot be drawn
    /// alone without showing what one of them hides (English: translate with `tr`): no part of it is shown by every
    /// layer; layers cut it to different shapes, or to a shape in a part of it another layer does not show the same.
    pub fn of(source: &Source, layers: &[&Layer], formats: &[Format], main: (u32, u32)) -> Result<IsoSource, &'static str> {
        const NO_PART: &str = cast_core::i18n::n_("no part of it is shown by every layer that shows it");
        const SHAPES: &str = cast_core::i18n::n_(
            "its layers cut it to different shapes, or to a shape in a part of it another layer shows differently: drawn alone, no one shape hides what each hides",
        );
        let mut iso = IsoSource { source: source.clone(), only_focused: false, parts: Vec::new(), masks: Vec::new(), blur: None };
        let mut common: Option<Rect> = None;
        for l in layers {
            iso.only_focused |= l.only_focused;
            let t = l.trim.unwrap_or_default();
            let part = (l.crop, [t.top, t.right, t.bottom, t.left]);
            if !iso.parts.contains(&part) {
                iso.parts.push(part);
            }
            // (a crop off its area shows nothing; two crops that do not meet: nothing is shown by both)
            let Some(crop) = layer_crop(source, l.crop) else { return Err(NO_PART) };
            if let Some(c) = crop {
                common = Some(match common {
                    None => c,
                    Some(k) => meet(k, c).ok_or(NO_PART)?,
                });
            }
            if let Some(b) = l.blur_strength() {
                iso.blur = Some(iso.blur.map_or(b, |k: f32| k.max(b)));
            }
            if let Some(m) = l.mask {
                let mut sizes: Vec<(u32, u32)> =
                    formats.iter().filter(|f| l.shows_in(**f)).map(|f| l.place_in(*f, main)).map(|p| (p.width, p.height)).collect();
                if sizes.is_empty() {
                    sizes.push((l.place.width, l.place.height));
                }
                for size in sizes {
                    if !iso.masks.contains(&(m, size)) {
                        iso.masks.push((m, size));
                    }
                }
            }
        }
        if let Some(&(first, size)) = iso.masks.first() {
            let masked: Vec<_> = layers.iter().filter(|l| l.mask.is_some()).map(|l| (l.crop, l.trim.unwrap_or_default())).collect();
            let (crop, trim) = masked[0];
            // one shape, in one part of it: every masked layer shows the same part, every other one that part or the whole
            let same_part = masked.iter().all(|m| *m == (crop, trim))
                && layers.iter().all(|l| {
                    (l.crop, l.trim.unwrap_or_default()) == (crop, trim) || (l.crop.is_none() && l.trim.unwrap_or_default() == Trim::default())
                });
            let toward = |m: &Mask, (w, h): (u32, u32)| match m {
                // (the direction of the fade over the part shown, whatever the place stretches it to)
                Mask::Gradient { angle, .. } => {
                    let (dx, dy) = (angle.to_radians().cos() * w as f32, angle.to_radians().sin() * h as f32);
                    Some(dy.atan2(dx))
                }
                _ => None,
            };
            let a0 = toward(&first, size);
            let same_shape = iso.masks.iter().all(|(m, s)| {
                std::mem::discriminant(m) == std::mem::discriminant(&first)
                    && match (toward(m, *s), a0) {
                        (Some(a), Some(b)) => {
                            let d = (a - b).abs() % std::f32::consts::TAU;
                            d.min(std::f32::consts::TAU - d) < 0.5f32.to_radians()
                        }
                        _ => true,
                    }
            });
            if !same_part || !same_shape {
                return Err(SHAPES);
            }
        }
        Ok(iso)
    }

    /// `source` alone, whole (as a layer that shows all of it, with no effect, would).
    pub fn whole(source: Source, only_focused: bool) -> IsoSource {
        IsoSource { source, only_focused, parts: vec![(None, [0; 4])], masks: Vec::new(), blur: None }
    }

    /// What of a `w` × `h` frame of it is drawn alone: the part every layer shows (as each shows it: [`layer_src`]'s
    /// crop clipped to the frame, then trimmed), in pixels of the frame. None: nothing.
    pub fn shown(&self, w: u32, h: u32) -> Option<Rect> {
        let mut out: Option<Rect> = None;
        for (crop, [top, right, bottom, left]) in &self.parts {
            let c = match layer_crop(&self.source, *crop)? {
                Some(c) => c.clipped(w, h)?,
                None => Rect { x: 0, y: 0, width: w, height: h },
            };
            let width = c.width.checked_sub(left.checked_add(*right)?).filter(|v| *v > 0)?;
            let height = c.height.checked_sub(top.checked_add(*bottom)?).filter(|v| *v > 0)?;
            let part = Rect { x: c.x + left, y: c.y + top, width, height };
            out = Some(match out {
                None => part,
                Some(k) => meet(k, part)?,
            });
        }
        // (as a layer's crop is drawn: even sides)
        out?.clipped(w, h)
    }

    /// The shape it is cut to drawn alone at a place of `size`: its layers' one, each size in it scaled up by as much
    /// as this place is bigger than that layer's on either side, the biggest of them (at least as much is cut as in
    /// each); a fade's direction as it goes over the part shown.
    pub fn mask_at(&self, size: (u32, u32)) -> LayerMask {
        let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
        let scale = |(pw, ph): (u32, u32)| (w / pw.max(1) as f32).max(h / ph.max(1) as f32);
        let most = |f: &dyn Fn(&Mask) -> f32| self.masks.iter().map(|(m, s)| f(m) * scale(*s)).fold(0.0f32, f32::max);
        match self.masks.first() {
            None => LayerMask::None,
            Some((Mask::Rect { .. }, _)) => LayerMask::Rect {
                radius: most(&|m| if let Mask::Rect { radius, .. } = m { *radius } else { 0.0 }),
                feather: most(&|m| if let Mask::Rect { feather, .. } = m { *feather } else { 0.0 }),
            },
            Some((Mask::Ellipse { .. }, _)) => {
                LayerMask::Ellipse { feather: most(&|m| if let Mask::Ellipse { feather } = m { *feather } else { 0.0 }) }
            }
            Some((Mask::Gradient { angle, .. }, (pw, ph))) => {
                let (dx, dy) = (angle.to_radians().cos() * *pw as f32 / w, angle.to_radians().sin() * *ph as f32 / h);
                // (a fade across the whole layer, 0, fades the most)
                let whole = self.masks.iter().any(|(m, _)| matches!(m, Mask::Gradient { feather, .. } if *feather <= 0.0));
                let feather = if whole { 0.0 } else { most(&|m| if let Mask::Gradient { feather, .. } = m { *feather } else { 0.0 }) };
                LayerMask::Gradient { angle_deg: dy.atan2(dx).to_degrees(), feather }
            }
        }
    }
}

/// Where two rectangles meet (None: they do not).
fn meet(a: Rect, b: Rect) -> Option<Rect> {
    let (x0, y0) = (a.x.max(b.x), a.y.max(b.y));
    let x1 = (u64::from(a.x) + u64::from(a.width)).min(u64::from(b.x) + u64::from(b.width));
    let y1 = (u64::from(a.y) + u64::from(a.height)).min(u64::from(b.y) + u64::from(b.height));
    (x1 > u64::from(x0) && y1 > u64::from(y0)).then(|| Rect { x: x0, y: y0, width: (x1 - u64::from(x0)) as u32, height: (y1 - u64::from(y0)) as u32 })
}

/// A canvas the compositor draws every tick: a format of the scene, its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Output {
    format: Format,
    width: u32,
    height: u32,
}

/// A texture of one layer, in the share group.
#[derive(Clone, Copy, Debug)]
struct Buf {
    tex: u32,
    width: u32,
    height: u32,
}

/// One layer's three textures: the one its capture writes, the newest one ready (`front`), and the one the
/// compositor draws from (`reading`). A texture the compositor stopped reading carries a fence its capture waits on
/// before writing it again (the compositor's draw may still be running on the GPU).
#[derive(Default)]
pub(crate) struct LayerShared {
    /// It shows the captions' picture (it never shows another one).
    captions: bool,
    bufs: [Option<Buf>; 3],
    front: Option<usize>,
    /// The fence of the newest frame, for the compositor to wait on before drawing it.
    ready: Option<Fence>,
    reading: Option<usize>,
    released: [Option<Fence>; 3],
    /// Frames its capture handed (a picture counts as one: it is there once read).
    frames: u64,
    /// When its capture last gave anything, a picture or an empty buffer (a cursor that moved), or (nothing yet) when
    /// it started (CLOCK_MONOTONIC ns): a source on the air that sends nothing is said ([`SceneCapture::stalled`]).
    seen_ns: u64,
    /// A picture's pixels, until the compositor uploads them (into `bufs[0]`, then its `front` for good).
    picture: Option<cast_core::picture::Picture>,
    /// The captions' picture's words with it, until the compositor uploads it: the box of its pixels that are not clear
    /// (None: it shows none; found where it is set, never on the compositor's thread).
    words: Option<Option<[u32; 4]>>,
    /// A media file's pictures as it plays: the compositor writes the newest into `bufs[0]` each tick there is one.
    media: Option<Arc<Mutex<cast_capture::media::MediaFrames>>>,
    /// A media file played once, to its end: nothing of it is drawn any more (never its last picture, frozen).
    over: bool,
    /// A picture no scene on the air shows any more, or a capture stopped: its textures went to the compositor to
    /// delete (until it is captured again in this slot).
    retired: bool,
    /// Its capture ended on its own (the source went away): nothing of it is drawn any more.
    lost: bool,
    /// A layer on the air blurs its background: the person segmentation its capture feeds (none otherwise).
    seg: Option<Arc<Segmentation>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A source of a scene whose capture ended on its own during the recording.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LostSource {
    /// The source as it is captured (an area's monitor, for an area: one capture serves the monitor and its areas).
    pub source: Source,
    /// Why, as the capture says it (or why it cannot come back by itself).
    pub error: String,
    /// It is back, but as another device than the one the person approved (a camera plugged again is a new node): it
    /// is not captured again without a new approval.
    #[serde(skip_serializing_if = "is_false")]
    pub needs_approval: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// How long a relink waits for the first picture of a source captured again.
pub const RELINK_WAIT: Duration = Duration::from_millis(1500);
/// How long a source captured again in vain waits before it is tried again by itself (doubled each time, at most
/// [`RELINK_BACKOFF_MAX`]: a source back after a few seconds is not kept waiting long).
const RELINK_BACKOFF: Duration = Duration::from_secs(2);
const RELINK_BACKOFF_MAX: Duration = Duration::from_secs(8);

/// A relink under way ([`SceneCapture::relink_begin`]): the sources captured anew, each waiting for its first picture,
/// and what is already known of the others.
pub struct Relinking {
    tried: Vec<(usize, Arc<Mutex<LayerShared>>)>,
    done: Vec<Relinked>,
}

impl Relinking {
    /// Waits (at most `max`) until every source captured anew sent its first picture or was lost again. Holds nothing
    /// of the capture: it runs while switches and the compositor go on.
    pub fn wait(&self, max: Duration) {
        let until = std::time::Instant::now() + max;
        while self.tried.iter().any(|(_, sh)| {
            let l = lock(sh);
            l.frames == 0 && !l.lost
        }) && std::time::Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// What [`SceneCapture::relink`] did with a source the recording had lost.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Relinked {
    pub source: Source,
    /// Captured again: back in the recording.
    pub back: bool,
    /// Why not (None: it is not there yet).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub needs_approval: bool,
}

/// Who is told at once that a scene's source was lost (the daemon: an event for the person's app). Its `Debug` says
/// nothing of it: it is no part of what a request asks for.
#[derive(Clone)]
pub struct LostNotify(pub Arc<dyn Fn(&LostSource) + Send + Sync>);

impl std::fmt::Debug for LostNotify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LostNotify")
    }
}

/// The sources a scene recording lost and has not captured again (shared with its status), and who is told at once.
#[derive(Clone, Default)]
pub struct LostSources {
    list: Arc<Mutex<Vec<LostSource>>>,
    notify: Option<LostNotify>,
}

impl LostSources {
    pub fn new(notify: Option<LostNotify>) -> LostSources {
        LostSources { list: Arc::default(), notify }
    }

    /// The sources lost now (oldest first).
    pub fn now(&self) -> Vec<LostSource> {
        lock(&self.list).clone()
    }

    /// `l` was lost: listed (once per source, the newest reason) and told.
    fn lose(&self, l: LostSource) {
        {
            let mut list = lock(&self.list);
            list.retain(|o| o.source != l.source);
            list.push(l.clone());
        }
        if let Some(n) = &self.notify {
            (n.0)(&l);
        }
    }

    /// `source` is captured again.
    fn found(&self, source: &Source) {
        lock(&self.list).retain(|o| &o.source != source);
    }

    /// Why `source`, still lost, cannot come back by itself now (nobody is told again: the status says it).
    fn note(&self, source: &Source, error: String, needs_approval: bool) {
        if let Some(l) = lock(&self.list).iter_mut().find(|l| &l.source == source) {
            (l.error, l.needs_approval) = (error, needs_approval);
        }
    }
}

/// Where the words of the captions' pictures may show.
#[derive(Clone, Default)]
pub enum Speech {
    /// Nowhere (until it is said): the captions' places stay clear.
    #[default]
    Nowhere,
    /// In a preview, which only the person sees.
    Here,
    /// In a recording: what its gate lets out.
    Gated(Arc<crate::speech::SpeechGate>),
}

/// Puts a picture read from its file in a place: the captions' only as `speech` lets it (else the place is clear, and
/// why), and nothing else ever where the captions were.
pub(crate) fn put_picture(speech: &Speech, place: &PicturePlace, picture: cast_core::picture::Picture) -> Result<(), String> {
    let captions = picture.words != cast_core::picture::Words::None;
    {
        let mut l = lock(&place.0);
        if l.captions && !captions {
            l.picture = Some(picture.cleared());
            l.words = Some(None);
            return Err(tr("The captions' picture is another picture now: nothing shows there").into());
        }
        l.captions |= captions;
    }
    match speech {
        Speech::Gated(gate) if captions => return gate.fill(place, picture),
        Speech::Nowhere if captions => place.set(picture.cleared()),
        _ => place.set(picture),
    }
    Ok(())
}

/// A picture read again for the layers on the air that show it ([`SceneCapture::read_picture`]).
struct NewPicture {
    places: Vec<PicturePlace>,
    picture: cast_core::picture::Picture,
    speech: Speech,
}

impl NewPicture {
    /// Shows it, from the compositor's next canvas ([`put_picture`]): how many places show it.
    fn show(self) -> Result<usize, String> {
        let on: Vec<&PicturePlace> = self.places.iter().filter(|p| !lock(&p.0).retired).collect();
        let (n, mut picture) = (on.len(), Some(self.picture));
        for (k, place) in on.into_iter().enumerate() {
            // (one place shows it, nearly always: its pixels are moved there, not copied)
            let pixels = if k + 1 == n { picture.take() } else { picture.clone() };
            pixels.map_or(Ok(()), |p| put_picture(&self.speech, place, p))?;
        }
        Ok(n)
    }
}

/// A picture's place on the air: it can be cleared without the capture's lock (a pause that takes the captions off never
/// waits for a scene switch).
pub(crate) struct PicturePlace(Arc<Mutex<LayerShared>>);

/// A [`PicturePlace`] that may be gone.
pub(crate) type WeakPlace = std::sync::Weak<Mutex<LayerShared>>;

impl PicturePlace {
    pub(crate) fn of(place: Arc<Mutex<LayerShared>>) -> PicturePlace {
        PicturePlace(place)
    }

    pub(crate) fn downgrade(&self) -> WeakPlace {
        Arc::downgrade(&self.0)
    }

    /// Whether `other` is this place.
    pub(crate) fn is(&self, other: &WeakPlace) -> bool {
        std::ptr::eq(Arc::as_ptr(&self.0), other.as_ptr())
    }

    /// Shows `picture` there from the compositor's next canvas.
    pub(crate) fn set(&self, picture: cast_core::picture::Picture) {
        // (the captions' words found before the lock: the compositor never waits for it)
        let words = match picture.words {
            cast_core::picture::Words::None => None,
            cast_core::picture::Words::Captions(None) => Some(None),
            cast_core::picture::Words::Captions(Some(_)) => Some(cast_core::burned::words_box(&picture.rgba, picture.width, picture.height)),
        };
        let mut l = lock(&self.0);
        if !l.retired {
            if l.captions {
                l.words = Some(words.flatten());
            }
            l.picture = Some(picture);
        }
    }

    /// Shows nothing there (clear pixels of the same size) from the compositor's next canvas, until it is shown again.
    pub(crate) fn clear(&self) {
        let mut l = lock(&self.0);
        let size = l.picture.as_ref().map(|p| (p.width, p.height)).or(l.bufs[0].map(|b| (b.width, b.height)));
        if let (false, Some((width, height))) = (l.retired, size) {
            l.picture = Some(cast_core::picture::Picture::clear(width, height));
            if l.captions {
                l.words = Some(None);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn new() -> PicturePlace {
        PicturePlace(Arc::default())
    }

    /// Whether what it shows next has anything but clear pixels.
    #[cfg(test)]
    pub(crate) fn shows_anything(&self) -> bool {
        lock(&self.0).picture.as_ref().is_some_and(|p| p.rgba.iter().any(|x| *x != 0))
    }
}

/// The capture thread's side of a layer: each frame copied into a texture of the share group.
struct LayerSink {
    gl: GlContext,
    /// What is covered (the compositor covers it; here a screen's frame waits for the word on it).
    covers: crate::privacy::Covers,
    shared: Arc<Mutex<LayerShared>>,
    /// The layer's capture hands DMA-BUF frames (no copy through memory).
    dmabuf: Arc<AtomicBool>,
    /// What it captures, and where its end is told.
    source: Source,
    lost: LostSources,
}

/// How long the capture thread waits for the GPU's read back of a frame for the segmentation, at most (most often
/// done well within it; else taken at the next frame).
const SAMPLE_WAIT_NS: u64 = 1_000_000;

impl LayerSink {
    /// Feeds the segmentation of this source, when a layer blurs it: a read back under way, once the GPU wrote it, goes
    /// to the worker; when the worker is ready for another frame, `buf` (the frame just copied) is shrunk to the model's
    /// size and read back, without waiting for the GPU (only a little, in case it is done at once).
    fn sample(&mut self, seg: Option<&Segmentation>, buf: Buf) {
        if self.gl.shrink_pending() {
            match seg {
                Some(s) => s.offer(|px| self.gl.shrink_take(0, Some(px)).unwrap_or(false)),
                // nobody blurs it any more: let go
                None => {
                    let _ = self.gl.shrink_take(0, None);
                }
            }
        }
        let Some(seg) = seg else { return };
        if !seg.wants_frame() || self.gl.shrink_pending() {
            return;
        }
        if let Err(e) = self.gl.shrink_start(buf.tex, buf.width, buf.height, SAMPLE_W, SAMPLE_H) {
            eprintln!("{}: {e}", tr("scene layer"));
            return;
        }
        seg.offer(|px| self.gl.shrink_take(SAMPLE_WAIT_NS, Some(px)).unwrap_or(false));
    }
}

/// A layer's capture ended on its own: nothing more of it is drawn, and it is logged, listed and told.
fn lose_layer(shared: &Mutex<LayerShared>, lost: &LostSources, source: &Source, why: &str) {
    lock(shared).lost = true;
    eprintln!("{} {source:?}: {why}", tr("A source of the scene was lost, the recording goes on without it:"));
    lost.lose(LostSource { source: source.clone(), error: why.to_string(), needs_approval: false });
}

impl VideoSink for LayerSink {
    fn format(&mut self, f: &StreamFormat) {
        if f.modifier.is_some() {
            self.dmabuf.store(true, Ordering::Relaxed);
        }
        // new buffers: the old fds are gone
        self.gl.forget_imports();
    }

    fn frame(&mut self, frame: &VideoFrame, received_ns: u64) -> Option<u64> {
        let (src, w, h) = match self.gl.frame_texture(frame) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{}: {e}", tr("scene layer"));
                return None;
            }
        };
        // a texture neither ready nor being drawn (one of the three always is)
        let (idx, wait, old, seg) = {
            let mut s = lock(&self.shared);
            let idx = (0..3).find(|i| Some(*i) != s.front && Some(*i) != s.reading)?;
            let wait = s.released[idx].take();
            let old = s.bufs[idx].filter(|b| b.width != w || b.height != h);
            if s.bufs[idx].is_none() || old.is_some() {
                s.bufs[idx] = None;
            }
            (idx, wait, old, s.seg.clone())
        };
        if let Some(f) = wait {
            self.gl.wait(f);
        }
        if let Some(b) = old {
            self.gl.delete_texture(b.tex);
        }
        let buf = {
            let s = lock(&self.shared);
            s.bufs[idx]
        }
        .unwrap_or_else(|| Buf { tex: self.gl.create_texture(w, h), width: w, height: h });
        if let Err(e) = self.gl.blit(src, w, h, None, buf.tex, w, h) {
            eprintln!("{}: {e}", tr("scene layer"));
            return None;
        }
        let fence = self.gl.fence();
        self.covers.settle(&self.source);
        let stale = {
            let mut s = lock(&self.shared);
            s.bufs[idx] = Some(buf);
            s.front = Some(idx);
            s.frames += 1;
            s.seen_ns = s.seen_ns.max(received_ns);
            s.ready.replace(fence)
        };
        // a frame the compositor never drew: its fence goes unwaited
        if let Some(f) = stale {
            self.gl.drop_fence(f);
        }
        self.sample(seg.as_deref(), buf);
        None
    }

    /// The capture is over (its node went away, the link could not be made, a callback panicked): the recording goes
    /// on without this layer.
    fn failed(&mut self, why: &str) {
        lose_layer(&self.shared, &self.lost, &self.source, why);
    }

    /// An empty buffer (a cursor that moved over a still screen): the capture is alive.
    fn skipped(&mut self) {
        let now = monotonic_ns();
        let mut s = lock(&self.shared);
        s.seen_ns = s.seen_ns.max(now);
    }
}

/// How one scene gives way to the next.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Transition {
    /// At once.
    Cut,
    /// The new scene fades in over the old one.
    Fade { ms: u32 },
    /// The new scene comes in from the right, pushing the old one out.
    Slide { ms: u32 },
}

/// The longest transition, ms.
pub const MAX_TRANSITION_MS: u32 = 5000;

impl Transition {
    fn ms(self) -> u32 {
        match self {
            Transition::Cut => 0,
            Transition::Fade { ms } | Transition::Slide { ms } => ms,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        if self.ms() > MAX_TRANSITION_MS {
            return Err(trf("A transition lasts at most {ms} ms", &[("ms", MAX_TRANSITION_MS.to_string())]));
        }
        Ok(())
    }
}

/// How far a transition is, 0…1, eased (slow at both ends), `elapsed_ns` after it began.
pub fn transition_progress(t: Transition, elapsed_ns: u64) -> f64 {
    let ms = t.ms();
    if ms == 0 {
        return 1.0;
    }
    let a = (elapsed_ns as f64 / (f64::from(ms) * 1e6)).clamp(0.0, 1.0);
    a * a * (3.0 - 2.0 * a)
}

/// One draw of a transition: (the new scene's canvas or the old one's, the part of it, where it goes, its opacity).
pub type TransitionDraw = (bool, Rect, Rect, f32);

/// What a transition draws at progress `a` on a `w` × `h` canvas, in order (at most two draws; none is allocated:
/// this runs every frame of a transition).
pub fn transition_draws(t: Transition, a: f64, w: u32, h: u32) -> [Option<TransitionDraw>; 2] {
    let whole = Rect { x: 0, y: 0, width: w, height: h };
    match t {
        Transition::Cut => [Some((true, whole, whole, 1.0)), None],
        Transition::Fade { .. } => [Some((false, whole, whole, 1.0)), Some((true, whole, whole, a as f32))],
        Transition::Slide { .. } => {
            // the new one's left `off` columns come in at the right; the old one's right part slides to the left
            let off = ((a * f64::from(w)).round() as u32).min(w);
            [
                (off < w).then(|| (false, Rect { x: off, y: 0, width: w - off, height: h }, Rect { x: 0, y: 0, width: w - off, height: h }, 1.0)),
                (off > 0).then(|| (true, Rect { x: 0, y: 0, width: off, height: h }, Rect { x: w - off, y: 0, width: off, height: h }, 1.0)),
            ]
        }
    }
}

/// The part of a layer's capture it shows. An area of a monitor is captured as the whole monitor, so the area is
/// always its crop (what the person approved), and a crop given on top of it stays inside it. None: nothing to show.
pub fn layer_crop(source: &Source, crop: Option<Rect>) -> Option<Option<Rect>> {
    let Some(area) = source.crop() else { return Some(crop) };
    match crop {
        None => Some(Some(area)),
        Some(c) => {
            if c.x >= area.width || c.y >= area.height {
                return None;
            }
            Some(Some(Rect { x: area.x + c.x, y: area.y + c.y, width: c.width.min(area.width - c.x), height: c.height.min(area.height - c.y) }))
        }
    }
}

/// A scene's layers, each with the capture (slot) it draws from: shared, never copied (the compositor reads it every
/// frame).
type Drawn = Arc<[(Layer, usize)]>;

/// What is on the air: the scene's layers with the capture each draws from, and the scene coming in (its layers, the
/// transition, when it began). Never changed in place: a switch puts a new one in (an `Arc` swap), so the compositor
/// holds the one it draws without copying it.
#[derive(Clone, Default)]
struct Program {
    current: Drawn,
    next: Option<(Drawn, Transition, u64)>,
    /// Counts the switches: a transition the compositor ends is the one still asked for.
    generation: u64,
}

/// What feeds a layer's textures.
enum Feed {
    /// A source's capture (a screen's, with the compositor's stream).
    Capture(VideoCapture, Option<cast_capture::Stream>),
    /// A picture: read once, its texture uploaded by the compositor.
    Picture,
    /// A media file playing (its pictures uploaded by the compositor as they come; its sound to its own stream).
    Media(cast_capture::media::MediaPlayer),
}

impl Feed {
    fn stop(self) {
        match self {
            Feed::Capture(v, stream) => {
                let _ = v.stop();
                if let Some(s) = stream {
                    s.stop();
                }
            }
            // the file stops playing, and its sound's stream goes with it
            Feed::Media(player) => drop(player),
            Feed::Picture => {}
        }
    }
}

/// One source's capture, shared by every scene that shows it (None once it stopped; captured again in the same slot,
/// its index never given to another source).
struct Slot {
    key: String,
    /// The source as it is captured (an area's monitor).
    source: Source,
    feed: Option<Feed>,
    /// Lost, captured again in vain this many times in a row: the next try by itself waits until `retry_at` (longer
    /// each time), so a source that keeps failing is not captured again and again.
    failures: u32,
    retry_at: Option<std::time::Instant>,
}

/// How the background blur of one source goes (`record.status`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BlurStatus {
    /// The source as it is captured.
    pub source: Source,
    #[serde(flatten)]
    pub stats: SegmentationStats,
}

/// A scene's capture: a capture per source and the compositor that draws the scene on the air (and, while it comes
/// in, the next one) for the encoder.
pub struct SceneCapture {
    slots: Vec<Slot>,
    /// The layers' textures, by slot, for the compositor (only grows during a recording).
    shared: Arc<Mutex<Vec<Arc<Mutex<LayerShared>>>>>,
    /// The textures and fences of the pictures no scene shows any more and of the stopped captures, for the
    /// compositor to delete (in its context).
    retired: Arc<Mutex<Retired>>,
    program: Arc<Mutex<Arc<Program>>>,
    root: ShareRoot,
    node: String,
    cursor: u32,
    dbus_address: Option<String>,
    /// The scenes' windows and cameras as approved.
    approved: Approved,
    canvas: (u32, u32),
    stop: Arc<AtomicBool>,
    compositor: Option<JoinHandle<()>>,
    dmabuf: Arc<AtomicBool>,
    /// Canvases handed to the encoder.
    pub frames: Arc<AtomicU64>,
    /// The sources lost during it.
    lost: LostSources,
    /// Where the captions' words may show.
    speech: Speech,
    /// The sources (as captured: their slots' keys) of the scenes this capture may switch to: captured for as long
    /// as it runs, on the air or not.
    kept: Vec<String>,
    /// The sources a layer on the air blurs, by slot, each with its segmentation worker; the workers of kept sources
    /// no layer on the air blurs now (paused: fed nothing, their model loaded); and the workers no layer needs any
    /// more, told to stop (let go once over, the rest waited for when the capture stops).
    blurring: Vec<(usize, Worker)>,
    parked: Vec<(usize, Worker)>,
    retiring: Vec<Worker>,
    /// How many workers run (they share a pace).
    blur_running: Arc<AtomicUsize>,
    /// The window with the focus, for the layers shown only while theirs has it (read by the compositor every tick),
    /// and its watch, started with the first such layer.
    focused: crate::focus::Focused,
    focus: Option<crate::focus::FocusWatch>,
    /// What is covered of the screens and the windows ([`crate::privacy`]).
    covers: crate::privacy::Covers,
    /// The media layers of the scene being put on the air (the size their files are decoded at).
    media_layers: Vec<Layer>,
    /// The sources drawn alone (their ISO files), and the slot of each one's capture, for the compositor (None while it
    /// has none).
    isos: Vec<IsoSource>,
    iso_slots: Arc<Mutex<Vec<Option<usize>>>>,
}

/// What the compositor deletes in its context before its next canvas: textures nothing draws any more, and fences
/// nobody will wait on.
#[derive(Default)]
struct Retired {
    textures: Vec<u32>,
    fences: Vec<Fence>,
}

/// A source as it is captured: an area as its whole monitor (one capture serves the monitor and its areas).
fn captured_of(source: &Source) -> Source {
    match source {
        Source::Area { connector, .. } => Source::Monitor { connector: connector.clone() },
        s => s.clone(),
    }
}

/// The key of a source's slot (its captured form).
fn slot_key(source: &Source) -> String {
    format!("{:?}", captured_of(source))
}

impl SceneCapture {
    /// Starts the compositor (its context; `make_sink` builds the encoder's side on its thread with it), then a
    /// capture of every layer's source through the compositor at `dbus_address` (with the cursor when `cursor` says
    /// so), drawn at `fps`. A source lost on the way goes to `lost`. Only the scene's own canvas is drawn (16:9).
    #[allow(clippy::too_many_arguments)]
    pub fn start<F>(
        scene: Scene,
        dbus_address: Option<String>,
        approved: Approved,
        cursor: u32,
        fps: u32,
        lost: LostSources,
        make_sink: F,
    ) -> Result<SceneCapture, String>
    where
        F: FnOnce(GlContext) -> Result<Box<dyn SceneSink>, String> + Send + 'static,
    {
        Self::start_formats(scene, Format::Landscape.bit(), dbus_address, approved, cursor, fps, lost, make_sink)
    }

    /// As [`SceneCapture::start`], drawing a canvas of each format of `formats` every tick (the scene's own always,
    /// first; then 9:16 and 1:1 when asked), each from the same frames of the sources: every source is captured once
    /// whatever the formats.
    #[allow(clippy::too_many_arguments)]
    pub fn start_formats<F>(
        scene: Scene,
        formats: cast_core::FormatSet,
        dbus_address: Option<String>,
        approved: Approved,
        cursor: u32,
        fps: u32,
        lost: LostSources,
        make_sink: F,
    ) -> Result<SceneCapture, String>
    where
        F: FnOnce(GlContext) -> Result<Box<dyn SceneSink>, String> + Send + 'static,
    {
        Self::start_outputs(scene, formats, Vec::new(), dbus_address, approved, cursor, fps, lost, make_sink)
    }

    /// As [`SceneCapture::start_formats`], also drawing each of `isos` alone on a canvas of the scene's size every tick,
    /// after the formats' (for its ISO file): from the same frames, at the same moment. Each is read every tick from
    /// the capture of its source, which [`SceneCapture::keep`] (or a scene on the air) starts.
    #[allow(clippy::too_many_arguments)]
    pub fn start_outputs<F>(
        scene: Scene,
        formats: cast_core::FormatSet,
        isos: Vec<IsoSource>,
        dbus_address: Option<String>,
        approved: Approved,
        cursor: u32,
        fps: u32,
        lost: LostSources,
        make_sink: F,
    ) -> Result<SceneCapture, String>
    where
        F: FnOnce(GlContext) -> Result<Box<dyn SceneSink>, String> + Send + 'static,
    {
        scene.check()?;
        let mut outputs = [Output { format: Format::Landscape, width: scene.width, height: scene.height }; 3];
        let mut n = 0;
        for f in cast_core::formats::formats_of(formats | Format::Landscape.bit()) {
            let (width, height) = f.canvas((scene.width, scene.height));
            outputs[n] = Output { format: f, width, height };
            n += 1;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let shared: Arc<Mutex<Vec<Arc<Mutex<LayerShared>>>>> = Arc::default();
        let retired: Arc<Mutex<Retired>> = Arc::default();
        let program: Arc<Mutex<Arc<Program>>> = Arc::default();
        let focused = crate::focus::Focused::default();
        let covers = crate::privacy::Covers::here();
        let (root_tx, root_rx) = mpsc::channel::<Result<(ShareRoot, String), String>>();
        let (w, h) = (scene.width, scene.height);
        let iso_slots: Arc<Mutex<Vec<Option<usize>>>> = Arc::new(Mutex::new(vec![None; isos.len()]));
        let compositor = {
            let (stop, frames, shared, program, retired) = (stop.clone(), frames.clone(), shared.clone(), program.clone(), retired.clone());
            let (focused, covers) = (focused.clone(), covers.clone());
            let (alone, iso_at) = (isos.clone(), iso_slots.clone());
            std::thread::Builder::new()
                .name("cast-scene".into())
                .spawn(move || {
                    let gl = match GlContext::new(None) {
                        Ok(g) => g,
                        Err(e) => {
                            let _ = root_tx.send(Err(format!("{}: {e}", tr("The scene needs the GPU's OpenGL context"))));
                            return;
                        }
                    };
                    let _ = root_tx.send(Ok((gl.share_root(), gl.render_node.clone())));
                    let mut sink = match make_sink(gl) {
                        Ok(s) => s,
                        Err(e) => {
                            eprintln!("{}: {e}", tr("scene"));
                            return;
                        }
                    };
                    let seen = Seen { focused, covers, cover: None };
                    compose(&outputs[..n], (&alone, &iso_at), &shared, &retired, &program, &mut *sink, fps, &stop, &frames, seen);
                })
                .map_err(|e| e.to_string())?
        };
        let (root, node) = match root_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let _ = compositor.join();
                return Err(e);
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                return Err(tr("The scene's compositor did not start").into());
            }
        };
        let mut out = SceneCapture {
            slots: Vec::new(),
            shared,
            retired,
            program,
            root,
            node,
            cursor,
            dbus_address,
            approved,
            canvas: (w, h),
            stop,
            compositor: Some(compositor),
            dmabuf: Arc::new(AtomicBool::new(false)),
            frames,
            lost,
            speech: Speech::default(),
            kept: Vec::new(),
            blurring: Vec::new(),
            parked: Vec::new(),
            retiring: Vec::new(),
            blur_running: Arc::default(),
            focused,
            focus: None,
            covers,
            media_layers: Vec::new(),
            isos,
            iso_slots,
        };
        let layers = out.layers_of(&scene)?;
        *lock(&out.program) = Arc::new(Program { current: layers, ..Program::default() });
        Ok(out)
    }

    /// The scene's layers, each with the capture of its source (a running one when the source is already captured);
    /// a source whose background a layer blurs gets its segmentation.
    fn layers_of(&mut self, scene: &Scene) -> Result<Drawn, String> {
        if scene.layers.iter().any(|l| l.only_focused) {
            self.watch_focus()?;
        }
        // (a media file is decoded at the size its layers show it at)
        self.media_layers = scene.layers.iter().filter(|l| matches!(l.source, Source::Media { .. })).cloned().collect();
        let mut out = Vec::with_capacity(scene.layers.len());
        for l in &scene.layers {
            out.push((l.clone(), self.slot_for(&l.source)?));
        }
        for (l, slot) in &out {
            if l.blur_strength().is_some() {
                self.segment(*slot);
            }
        }
        self.publish_isos();
        for i in self.iso_blurs() {
            self.segment(i);
        }
        Ok(out.into())
    }

    /// The captures of the sources drawn alone with their background blurred: their person is found all along, on the
    /// air or not (never the background shown sharp in an ISO file).
    fn iso_blurs(&self) -> Vec<usize> {
        let at = lock(&self.iso_slots).clone();
        self.isos.iter().zip(at).filter(|(iso, _)| iso.blur.is_some()).filter_map(|(_, at)| at).collect()
    }

    /// Tells the compositor the slot of each source drawn alone (a source's slot never changes once it has one: a
    /// capture started again stays in it).
    fn publish_isos(&self) {
        if self.isos.is_empty() {
            return;
        }
        let at: Vec<Option<usize>> = self
            .isos
            .iter()
            .map(|i| {
                let key = slot_key(&i.source);
                self.slots.iter().position(|s| s.key == key)
            })
            .collect();
        *lock(&self.iso_slots) = at;
    }

    /// The size a media file's pictures are decoded at: the largest place a layer of the scenes on the air or kept shows
    /// it at (never more than the scene's canvas), the canvas when none is known yet. A file drawn alone (its ISO file) is
    /// decoded as big as that place fits in the canvas (its ISO file is not a small layer blown up).
    fn media_size(&self, source: &Source) -> (u32, u32) {
        let (w, h) = self.media_place_size(source);
        if !self.isos.iter().any(|i| &i.source == source) {
            return (w, h);
        }
        let (cw, ch) = self.canvas;
        let s = (f64::from(cw) / f64::from(w.max(1))).min(f64::from(ch) / f64::from(h.max(1)));
        (((f64::from(w) * s).round() as u32).clamp(1, cw.max(1)), ((f64::from(h) * s).round() as u32).clamp(1, ch.max(1)))
    }

    /// The largest place a layer of the scenes on the air or kept shows a media file at (never more than the scene's
    /// canvas), the canvas when none is known yet.
    fn media_place_size(&self, source: &Source) -> (u32, u32) {
        let p = lock(&self.program).clone();
        let biggest = p
            .current
            .iter()
            .chain(p.next.iter().flat_map(|(n, _, _)| n.iter()))
            .map(|(l, _)| l)
            .chain(self.media_layers.iter())
            .filter(|l| &l.source == source)
            .map(|l| (l.place.width, l.place.height))
            .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h));
        let (cw, ch) = self.canvas;
        biggest.map_or((cw, ch), |(w, h)| (w.min(cw), h.min(ch)))
    }

    /// Starts following which window has the focus (once), or why it cannot be (a compositor that does not say it).
    fn watch_focus(&mut self) -> Result<(), String> {
        if self.focus.is_some() {
            return Ok(());
        }
        let socket = crate::focus::socket().ok_or_else(|| tr(FOCUS_UNKNOWN).to_string())?;
        self.focus = Some(crate::focus::FocusWatch::start(&socket, self.focused.clone()).map_err(|e| e.to_string())?);
        Ok(())
    }

    /// Starts the segmentation of slot `i`'s source (once; a picture has none): its paused worker taken up again, or a
    /// new one.
    fn segment(&mut self, i: usize) {
        if !matches!(self.slots.get(i).and_then(|s| s.feed.as_ref()), Some(Feed::Capture(..))) {
            return;
        }
        let Some(sh) = lock(&self.shared).get(i).cloned() else { return };
        // fed again when the compositor let go of it at the end of a transition that took its scene off the air
        if let Some((_, w)) = self.blurring.iter().find(|(s, _)| *s == i) {
            let mut l = lock(&sh);
            if l.seg.is_none() {
                l.seg = Some(w.seg.clone());
                w.seg.feed_on();
            }
            return;
        }
        let w = match self.parked.iter().position(|(s, _)| *s == i) {
            Some(k) => {
                let (_, mut w) = self.parked.swap_remove(k);
                w.resume();
                w
            }
            None => match Worker::start(self.blur_running.clone()) {
                Ok(w) => w,
                // drawn blurred whole: the background is never shown sharp because the person cannot be found
                Err(e) => {
                    eprintln!("{}: {e}", tr("The background blur cannot find the person"));
                    return;
                }
            },
        };
        lock(&sh).seg = Some(w.seg.clone());
        self.blurring.push((i, w));
    }

    /// The segmentations no layer on the air needs any more: their capture stops feeding them at once; a kept source's
    /// worker is paused (taken up again when a scene that blurs it is back on the air), any other's is told to stop.
    /// Workers that ended are let go.
    fn prune_blur(&mut self) {
        let wanted: Vec<usize> = {
            let p = lock(&self.program);
            p.current
                .iter()
                .chain(p.next.iter().flat_map(|(n, _, _)| n.iter()))
                .filter(|(l, _)| l.blur_strength().is_some())
                .map(|(_, i)| *i)
                .chain(self.iso_blurs())
                .collect()
        };
        let shared = lock(&self.shared).clone();
        let mut k = 0;
        while k < self.blurring.len() {
            let i = self.blurring[k].0;
            if wanted.contains(&i) {
                k += 1;
                continue;
            }
            let (_, mut w) = self.blurring.swap_remove(k);
            if let Some(sh) = shared.get(i) {
                lock(sh).seg = None;
            }
            if self.is_kept(i) {
                w.pause();
                self.parked.push((i, w));
            } else {
                w.stop();
                self.retiring.push(w);
            }
        }
        self.retiring.retain(|w| !w.is_finished());
    }

    /// Whether slot `i` captures a source of the scenes this capture keeps, and still runs.
    fn is_kept(&self, i: usize) -> bool {
        self.slots.get(i).is_some_and(|s| s.feed.is_some() && self.kept.contains(&s.key))
    }

    /// Keeps the captures of every source of `scenes` (the scenes a recording may switch to) for as long as this
    /// capture runs, on the air or not, and starts the ones not captured yet now: a switch then never starts or
    /// restarts one, and the scene coming in shows its sources from its first canvas. A source one of them blurs gets
    /// its segmentation loaded now, paused until a scene that blurs it is on the air. A source that cannot be captured
    /// now is only logged: it is tried again when a scene that shows it comes on the air.
    pub fn keep<'a>(&mut self, scenes: impl IntoIterator<Item = &'a Scene>) {
        let layers: Vec<&Layer> = scenes.into_iter().flat_map(|sc| sc.layers.iter()).collect();
        // (a scene it may switch to shows a window only while it has the focus: followed from now on)
        if layers.iter().any(|l| l.only_focused) {
            if let Err(e) = self.watch_focus() {
                eprintln!("{e}");
            }
        }
        for l in &layers {
            let key = slot_key(&l.source);
            if !self.kept.contains(&key) {
                self.kept.push(key);
            }
        }
        for l in layers {
            match self.slot_for(&l.source) {
                Ok(i) => {
                    let has_worker = self.blurring.iter().chain(self.parked.iter()).any(|(s, _)| *s == i);
                    if l.blur_strength().is_some() && !has_worker && matches!(self.slots[i].feed, Some(Feed::Capture(..))) {
                        match Worker::start(self.blur_running.clone()) {
                            Ok(mut w) => {
                                w.pause();
                                self.parked.push((i, w));
                            }
                            Err(e) => eprintln!("{}: {e}", tr("The background blur cannot find the person")),
                        }
                    }
                }
                Err(e) => eprintln!("{} {:?}: {e}", tr("A source of the recording's scenes cannot be captured now:"), captured_of(&l.source)),
            }
        }
        self.publish_isos();
        for i in self.iso_blurs() {
            self.segment(i);
        }
    }

    /// The sources a layer on the air shows that send nothing now (the compositor keeps drawing their last picture): a
    /// screen, a window or a camera captured, never a picture or a media file, nor one lost (said apart).
    pub fn stalled(&self, now_ns: u64) -> Vec<crate::stats::StalledSource> {
        let program = lock(&self.program).clone();
        let shared = lock(&self.shared).clone();
        let mut out: Vec<crate::stats::StalledSource> = Vec::new();
        let on_air = program.current.iter().chain(program.next.iter().flat_map(|(d, ..)| d.iter())).map(|(_, i)| *i);
        for i in on_air {
            let (Some(slot), Some(sh)) = (self.slots.get(i), shared.get(i)) else { continue };
            if !matches!(slot.feed, Some(Feed::Capture(..))) || out.iter().any(|s| s.source == slot.source) {
                continue;
            }
            let (seen, frames, gone) = {
                let l = lock(sh);
                (l.seen_ns, l.frames, l.lost || l.retired)
            };
            if let Some(s) = (!gone).then(|| crate::stats::StalledSource::at(&slot.source, now_ns, 0, seen, frames)).flatten() {
                out.push(s);
            }
        }
        out
    }

    /// How the background blur of each source a layer on the air blurs goes.
    pub fn blur_status(&self) -> Vec<BlurStatus> {
        self.blurring
            .iter()
            .filter(|(_, w)| w.seg.is_fed())
            .filter_map(|(i, w)| self.slots.get(*i).map(|s| BlurStatus { source: s.source.clone(), stats: w.seg.stats() }))
            .collect()
    }

    /// The picture at `path`, which a layer on the air shows, changed (the app drew the captions again): its file is
    /// read again, under the rules of any picture ([`cast_core::picture::load`]), and the compositor shows the new
    /// pixels from its next canvas. Only a picture already shown can change: nothing new is captured, no layer is
    /// added. How many pictures changed (0: none shows it).
    pub fn refresh_picture(&self, path: &std::path::Path) -> Result<usize, String> {
        self.read_picture(path)?.map_or(Ok(0), NewPicture::show)
    }

    /// Where the words of the captions' pictures may show from now on (nowhere until this is said): the ones on the air
    /// are read again and shown as it lets them.
    pub fn set_speech(&mut self, speech: Speech) {
        self.speech = speech;
        let shared = lock(&self.shared).clone();
        let captions = self.slots.iter().zip(&shared).filter(|(_, sh)| lock(sh).captions);
        let paths: Vec<_> = captions.filter_map(|(s, _)| if let Source::Image { path } = &s.source { Some(path.clone()) } else { None }).collect();
        for path in paths {
            // (one that may not show stays clear: that is what it is asked for)
            let _ = self.refresh_picture(&path);
        }
    }

    /// The picture at `path` read again (it may wait for its disk), to be shown at once ([`NewPicture::show`]). None when no
    /// layer on the air shows it.
    fn read_picture(&self, path: &std::path::Path) -> Result<Option<NewPicture>, String> {
        let shown: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.feed, Some(Feed::Picture)) && matches!(&s.source, Source::Image { path: p } if p == path))
            .map(|(i, _)| i)
            .collect();
        if shown.is_empty() {
            return Ok(None);
        }
        let picture = cast_core::picture::load(path)?;
        let shared = lock(&self.shared).clone();
        let places = shown.into_iter().filter_map(|i| shared.get(i).cloned().map(PicturePlace)).collect();
        Ok(Some(NewPicture { places, picture, speech: self.speech.clone() }))
    }

    /// The capture of `source`: the running one (never restarted), or, for a source not captured yet, a new one (its
    /// own context, sharing the compositor's textures). A source whose capture stopped (no scene showed it) or ended
    /// on its own (lost) is captured anew in its slot, under the same checks as at the start; one lost that cannot be
    /// captured again stays lost (not drawn, still listed): a scene that shows it goes on the air without it, as the
    /// recording went on.
    fn slot_for(&mut self, source: &Source) -> Result<usize, String> {
        let key = slot_key(source);
        let Some(i) = self.slots.iter().position(|s| s.key == key) else {
            return self.start_slot(captured_of(source), key);
        };
        if self.slots[i].feed.is_some() && !self.slot_lost(i) {
            return Ok(i);
        }
        let was_lost = self.slot_lost(i);
        match self.recapture(i) {
            Ok(()) => {
                if was_lost {
                    self.lost.found(&self.slots[i].source);
                }
                Ok(i)
            }
            Err(e) if self.slot_lost(i) => {
                eprintln!("{} {:?}: {e}", tr("A source of the scene was lost, the recording goes on without it:"), self.slots[i].source);
                Ok(i)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether the capture of slot `i` ended on its own.
    fn slot_lost(&self, i: usize) -> bool {
        lock(&self.shared).get(i).is_some_and(|sh| lock(sh).lost)
    }

    /// Stops slot `i`'s feed (a capture's thread is waited for) and lets go of everything it held: its textures and
    /// fences go to the compositor to delete; its segmentation worker is told to stop too unless it is captured again
    /// at once (`and_workers` false: the new capture feeds the same one).
    fn stop_slot(&mut self, i: usize, and_workers: bool) {
        if let Some(f) = self.slots[i].feed.take() {
            f.stop();
        }
        let Some(sh) = lock(&self.shared).get(i).cloned() else { return };
        {
            let mut l = lock(&sh);
            let mut r = lock(&self.retired);
            for b in l.bufs.iter_mut() {
                if let Some(b) = b.take() {
                    r.textures.push(b.tex);
                }
            }
            for f in l.released.iter_mut() {
                if let Some(f) = f.take() {
                    r.fences.push(f);
                }
            }
            if let Some(f) = l.ready.take() {
                r.fences.push(f);
            }
            l.front = None;
            l.reading = None;
            l.picture = None;
            l.seg = None;
            l.retired = true;
        }
        if !and_workers {
            return;
        }
        let mut workers = Vec::new();
        for list in [&mut self.blurring, &mut self.parked] {
            while let Some(k) = list.iter().position(|(s, _)| *s == i) {
                workers.push(list.swap_remove(k).1);
            }
        }
        for mut w in workers {
            w.stop();
            self.retiring.push(w);
        }
    }

    /// Captures slot `i`'s source anew in the same slot (its feed stopped or ended on its own: let go first), under the
    /// same checks as at the start. A lost source stays listed: the caller says when it is back.
    fn recapture(&mut self, i: usize) -> Result<(), String> {
        let was_lost = self.slot_lost(i);
        self.stop_slot(i, false);
        let source = self.slots[i].source.clone();
        let Some(sh) = lock(&self.shared).get(i).cloned() else { return Err(tr("No such source").into()) };
        {
            let mut l = lock(&sh);
            l.retired = false;
            l.lost = false;
            l.frames = 0;
        }
        match self.start_feed(&source, &sh) {
            Ok(feed) => {
                self.slots[i].feed = Some(feed);
                // a layer on the air blurs it: its segmentation is fed by the new capture
                if let Some((_, w)) = self.blurring.iter().find(|(s, _)| *s == i) {
                    lock(&sh).seg = Some(w.seg.clone());
                }
                Ok(())
            }
            Err(e) => {
                let mut l = lock(&sh);
                l.retired = true;
                l.lost = was_lost;
                Err(e)
            }
        }
    }

    /// Starts the capture of `captured` (keyed `key`) in a new slot.
    fn start_slot(&mut self, captured: Source, key: String) -> Result<usize, String> {
        let sh = Arc::new(Mutex::new(LayerShared::default()));
        let feed = self.start_feed(&captured, &sh)?;
        // the compositor's list and ours keep the same indexes
        let mut shared = lock(&self.shared);
        shared.push(sh);
        self.slots.push(Slot { key, source: captured, feed: Some(feed), failures: 0, retry_at: None });
        Ok(self.slots.len() - 1)
    }

    /// Starts feeding `sh` with `captured`: a picture read now, once (the compositor uploads it when it first draws
    /// it), a media file playing (decoded at the scene's size at most), or a capture of its own (its context shares the
    /// compositor's textures).
    fn start_feed(&self, captured: &Source, sh: &Arc<Mutex<LayerShared>>) -> Result<Feed, String> {
        if let Source::Image { path } = captured {
            let picture = cast_core::picture::load(path)?;
            // (the captions' place starts clear unless its words may show)
            let _ = put_picture(&self.speech, &PicturePlace(sh.clone()), picture);
            lock(sh).frames = 1;
            return Ok(Feed::Picture);
        }
        if let Source::Media { path, looped } = captured {
            // one that stops on an error while it plays is lost like any other source (not drawn, listed, told); one that
            // never started is the start's error
            let playing = Arc::new(AtomicBool::new(false));
            let (p2, sh2, lost, source) = (playing.clone(), sh.clone(), self.lost.clone(), captured.clone());
            let on_error = move |why: &str| {
                if p2.load(Ordering::Acquire) {
                    lose_layer(&sh2, &lost, &source, why);
                }
            };
            let player = cast_capture::media::MediaPlayer::start(path, *looped, self.media_size(captured), on_error).map_err(|e| e.0)?;
            player.started(MEDIA_START).map_err(|e| e.0)?;
            playing.store(true, Ordering::Release);
            let mut l = lock(sh);
            l.media = Some(player.frames.clone());
            l.over = false;
            l.frames = 1;
            return Ok(Feed::Media(player));
        }
        let (root, node, dmabuf, sink_shared) = (self.root, self.node.clone(), self.dmabuf.clone(), sh.clone());
        let (source, lost, covers) = (captured.clone(), self.lost.clone(), self.covers.clone());
        // (its first picture is waited for from now)
        lock(sh).seen_ns = monotonic_ns();
        let make_sink = move || {
            let gl = GlContext::new_shared(root, node).map_err(|e| e.0)?;
            let mut modifiers = gl.dmabuf_modifiers(fourcc::XRGB8888);
            modifiers.dedup();
            Ok((Box::new(LayerSink { gl, covers, shared: sink_shared, dmabuf, source, lost }) as Box<dyn VideoSink>, modifiers))
        };
        let (started, stream) = match captured {
            // a camera: the very node the person approved (its serial), never another of that name; gone: refused
            Source::Camera { node } => {
                let camera = cast_capture::cameras::by_serial(approved_camera(node, &self.approved.cameras)?, node).map_err(|e| e.0)?;
                (VideoCapture::start_camera(&camera, make_sink), None)
            }
            Source::Image { .. } | Source::Media { .. } => return Err(tr("A picture is shown only as a layer of a scene").into()),
            Source::Window { id } => {
                let cast = ScreenCast::connect(self.dbus_address.as_deref()).map_err(|e| e.0)?;
                // a window is captured only while it is still the window the person approved (its app): an id the
                // compositor reuses, or a window gone, is refused rather than captured
                check_window(*id, &self.approved.windows, &cast.sources().map_err(|e| e.0)?.windows)?;
                let stream = cast.record_window(*id, self.cursor).map_err(|e| e.0)?;
                (VideoCapture::start(stream.node_id, make_sink), Some(stream))
            }
            Source::Monitor { connector } | Source::Area { connector, .. } => {
                let cast = ScreenCast::connect(self.dbus_address.as_deref()).map_err(|e| e.0)?;
                let stream = cast.record_monitor(connector, self.cursor).map_err(|e| e.0)?;
                (VideoCapture::start(stream.node_id, make_sink), Some(stream))
            }
        };
        match started {
            Ok(v) => Ok(Feed::Capture(v, stream)),
            Err(e) => {
                if let Some(s) = stream {
                    s.stop();
                }
                Err(e.0)
            }
        }
    }

    /// Puts `scene` on the air with `transition`, drawn from the running captures (a source not captured yet starts
    /// now; one lost is tried again). Then the captures no scene on the air draws from, and none of the kept scenes
    /// shows, stop: the scene going out keeps its sources through its transition (it is still on the air), and a
    /// transition's outgoing scene lets go of them at the next switch. One transition at a time.
    pub fn switch(&mut self, scene: &Scene, transition: Transition) -> Result<(), String> {
        scene.check()?;
        transition.check()?;
        if (scene.width, scene.height) != self.canvas {
            return Err(tr("The scene's size must be the recording's").into());
        }
        if lock(&self.program).next.is_some() {
            return Err(tr("A transition is under way").into());
        }
        let layers = self.layers_of(scene)?;
        {
            let mut on_air = lock(&self.program);
            let mut p = Program::clone(&on_air);
            p.generation += 1;
            if transition == Transition::Cut {
                p.current = layers;
            } else {
                p.next = Some((layers, transition, monotonic_ns()));
            }
            *on_air = Arc::new(p);
        }
        self.prune();
        Ok(())
    }

    /// Stops the captures (and lets go of the pictures) no scene on the air draws from and no kept scene shows: all
    /// their textures and fences go to the compositor, deleted before its next canvas (a draw already queued that reads
    /// one is done first: GL deletes it after). Segmentations no layer on the air needs go idle or stop.
    pub(crate) fn prune(&mut self) {
        self.prune_blur();
        let used: Vec<usize> = {
            let p = lock(&self.program);
            p.current.iter().chain(p.next.iter().flat_map(|(n, _, _)| n.iter())).map(|(_, i)| *i).collect()
        };
        for i in 0..self.slots.len() {
            if used.contains(&i) || self.slots[i].feed.is_none() || self.kept.contains(&self.slots[i].key) {
                continue;
            }
            self.stop_slot(i, true);
        }
    }

    /// Captures again the sources this recording lost that are back now, each in its place in the scenes (the same
    /// slot), under the same checks as at the start: a monitor by its connector, a window by its id while it is still
    /// the approved app's, a camera by the very node approved (a camera plugged again is a new node: it is not
    /// captured, and is listed as needing a new approval). A source is back once its first picture came
    /// ([`RELINK_WAIT`] at most); one that does not send one is let go again and stays lost. See
    /// [`SceneCapture::relink_begin`] for the steps (the wait needs no hold on the capture).
    pub fn relink(&mut self) -> Vec<Relinked> {
        let r = self.relink_begin(true);
        r.wait(RELINK_WAIT);
        self.relink_end(r)
    }

    /// The first step of a relink: the compositor and PipeWire are asked first, once, which of the lost sources are
    /// there now (one still missing costs no capture attempt), and those are captured anew. Unless `now` (the person
    /// asked), a source whose last tries failed is tried again only once its wait is over (2 s, 4 s, then 8 s).
    pub fn relink_begin(&mut self, now: bool) -> Relinking {
        let at = std::time::Instant::now();
        let lost: Vec<usize> =
            (0..self.slots.len()).filter(|&i| self.slot_lost(i) && (now || self.slots[i].retry_at.is_none_or(|t| t <= at))).collect();
        let mut out = Relinking { tried: Vec::new(), done: Vec::new() };
        if lost.is_empty() {
            return out;
        }
        let screens = lost
            .iter()
            .any(|&i| matches!(self.slots[i].source, Source::Monitor { .. } | Source::Window { .. }))
            .then(|| ScreenCast::connect(self.dbus_address.as_deref()).and_then(|c| c.sources()).ok())
            .flatten();
        for i in lost {
            let source = self.slots[i].source.clone();
            let there = match &source {
                Source::Monitor { connector } => screens.as_ref().is_some_and(|s| s.monitors.iter().any(|m| &m.connector == connector)),
                Source::Window { id } => screens.as_ref().is_some_and(|s| s.windows.iter().any(|w| w.id == *id)),
                Source::Camera { node } => cast_capture::cameras::offered(node).unwrap_or(false),
                _ => true,
            };
            if !there {
                out.done.push(Relinked { source, back: false, error: None, needs_approval: false });
                continue;
            }
            match self.recapture(i) {
                Ok(()) => {
                    let sh = lock(&self.shared)[i].clone();
                    out.tried.push((i, sh));
                }
                Err(e) => {
                    // a camera of that name that is not the node approved: plugged again, a new device
                    let (error, needs_approval) = match &source {
                        Source::Camera { node } => (
                            trf(
                                "The camera {name} came back as a new device: it needs your approval again (stop and record again to use it)",
                                &[("name", node.clone())],
                            ),
                            true,
                        ),
                        _ => (e, false),
                    };
                    self.lost.note(&source, error.clone(), needs_approval);
                    self.failed_again(i);
                    out.done.push(Relinked { source, back: false, error: Some(error), needs_approval });
                }
            }
        }
        out
    }

    /// The last step of a relink: a source captured anew that sent its first picture is back (it leaves the lost
    /// list); one that did not, or that was lost again, is let go again and stays lost.
    pub fn relink_end(&mut self, r: Relinking) -> Vec<Relinked> {
        let mut out = r.done;
        for (i, sh) in r.tried {
            let source = self.slots[i].source.clone();
            let (frames, lost_again) = {
                let l = lock(&sh);
                (l.frames, l.lost)
            };
            if frames > 0 && !lost_again {
                self.slots[i].failures = 0;
                self.slots[i].retry_at = None;
                self.lost.found(&source);
                out.push(Relinked { source, back: true, error: None, needs_approval: false });
                continue;
            }
            let why = if lost_again {
                self.lost.now().into_iter().find(|l| l.source == source).map(|l| l.error).unwrap_or_default()
            } else {
                tr("It is listed again but sent no picture").to_string()
            };
            self.stop_slot(i, false);
            lock(&sh).lost = true;
            self.lost.note(&source, why.clone(), false);
            self.failed_again(i);
            out.push(Relinked { source, back: false, error: Some(why), needs_approval: false });
        }
        out
    }

    /// Slot `i` was captured again in vain: its next try by itself waits longer.
    fn failed_again(&mut self, i: usize) {
        let s = &mut self.slots[i];
        s.failures = s.failures.saturating_add(1);
        let wait = RELINK_BACKOFF.saturating_mul(1 << (s.failures - 1).min(2)).min(RELINK_BACKOFF_MAX);
        s.retry_at = Some(std::time::Instant::now() + wait);
    }

    /// Whether a layer's capture hands DMA-BUF frames.
    pub fn dmabuf(&self) -> bool {
        self.dmabuf.load(Ordering::Relaxed)
    }

    /// Stops the captures (their contexts go first: they share the compositor's), then the segmentations and the
    /// compositor. Safe to repeat.
    pub fn stop(&mut self) {
        let t0 = std::time::Instant::now();
        for s in &mut self.slots {
            if let Some(f) = s.feed.take() {
                f.stop();
            }
        }
        crate::recorder::timing("scene stop: captures stopped", t0);
        // every worker told to stop; none is waited for here: one still loading its model (seconds on a busy computer)
        // ends after it, and a recording that starts right after a preview never waits for that
        let mut workers: Vec<Worker> = self.blurring.drain(..).chain(self.parked.drain(..)).map(|(_, w)| w).chain(self.retiring.drain(..)).collect();
        end_workers(&mut workers);
        crate::recorder::timing("scene stop: segmentations told to end", t0);
        self.stop.store(true, Ordering::Release);
        if let Some(c) = self.compositor.take() {
            let _ = c.join();
        }
        crate::recorder::timing("scene stop: compositor ended", t0);
    }
}

/// Tells `workers` to stop and lets them end on a thread of their own (joined there): nobody waits for a model still
/// loading. Workers already over are let go at once.
fn end_workers(workers: &mut Vec<Worker>) {
    for w in workers.iter_mut() {
        w.stop();
    }
    workers.retain(|w| !w.is_finished());
    if workers.is_empty() {
        return;
    }
    let left = std::mem::take(workers);
    if let Err(e) = std::thread::Builder::new().name("cast-segment-end".into()).spawn(move || drop(left)) {
        eprintln!("{}: {e}", tr("The background blur cannot find the person"));
    }
}

impl Drop for SceneCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the person approved of a recording's or a preview's sources, held to at every capture: its windows by their
/// app, its cameras by their node's serial (resolved once, when the person was asked).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Approved {
    /// (id, app).
    pub windows: Vec<(u64, String)>,
    /// (node name, serial).
    pub cameras: Vec<(String, u64)>,
}

/// The serial of camera `node` as the person approved it: its capture is linked to that node or to nothing (never
/// looked up by name again).
pub fn approved_camera(node: &str, approved: &[(String, u64)]) -> Result<u64, String> {
    approved
        .iter()
        .find(|(n, _)| n == node)
        .map(|(_, serial)| *serial)
        .ok_or_else(|| trf("The camera {name} was not approved for this recording", &[("name", node.to_string())]))
}

/// Whether window `id` may be captured: approved (as its app) and still open as that app's.
pub fn check_window(id: u64, approved: &[(u64, String)], open: &[cast_capture::screencast::Window]) -> Result<(), String> {
    let Some((_, app)) = approved.iter().find(|(i, _)| *i == id) else {
        return Err(trf("Window {id} was not approved for this recording", &[("id", id.to_string())]));
    };
    match open.iter().find(|w| w.id == id) {
        Some(w) if &w.app_id == app => Ok(()),
        Some(_) => Err(trf("Window {id} is not the one approved any more", &[("id", id.to_string())])),
        None => Err(trf("Window {id} is not open", &[("id", id.to_string())])),
    }
}

/// Takes a layer's newest frame for this tick: (the texture to draw, the fence to wait on first, the texture it
/// stops reading).
fn take_frame(sh: &Mutex<LayerShared>) -> (Option<Buf>, Option<Fence>, Option<usize>) {
    let mut s = lock(sh);
    let ready = s.ready.take();
    // a source gone: nothing of it is drawn (never its last picture, frozen)
    if s.lost || s.over {
        return (None, ready, None);
    }
    let front = s.front;
    let prev = if front != s.reading { std::mem::replace(&mut s.reading, front) } else { None };
    (s.reading.and_then(|i| s.bufs[i]), ready, prev)
}

/// One capture's part of a tick: its slot, its frame (None: nothing to draw), its person mask's texture (when a layer
/// blurs its background).
type TickFrame = (usize, Option<Buf>, Option<u32>);

/// What decides which layers are drawn, and as what: the window with the focus, what is covered, and the texture drawn in
/// a covered layer's place.
struct Seen {
    focused: crate::focus::Focused,
    covers: crate::privacy::Covers,
    cover: Option<u32>,
}

/// The cover's texture's side, and its colour (the design's background).
const COVER_SIDE: u32 = 16;
const COVER: [f32; 4] = [0.055, 0.059, 0.071, 1.0];

/// Draws `layers` onto `target`, the canvas of `out` (cleared first), from the frames of this tick: each layer where
/// that format puts it on a scene whose own canvas is `main`.
fn render(
    gl: &mut GlContext,
    layers: &[(Layer, usize)],
    frames: &[TickFrame],
    target: u32,
    out: Output,
    main: (u32, u32),
    seen: &Seen,
) -> Result<(), String> {
    let (w, h) = (out.width, out.height);
    gl.clear(target, w, h, [0.0, 0.0, 0.0, 1.0]).map_err(|e| e.0)?;
    for (layer, slot) in layers {
        if !layer.shows_in(out.format) || !layer.shown_with(&seen.focused) {
            continue;
        }
        let Some((Some(b), person)) = frames.iter().find(|(i, _, _)| i == slot).map(|(_, b, m)| (*b, *m)) else { continue };
        // covered: a plain picture where the layer is, and nothing of what it captures
        if seen.covers.covers(&layer.source) {
            let Some(cover) = seen.cover else { continue };
            let place = layer.place_in(out.format, main);
            if let Err(e) = gl.draw_layer(cover, COVER_SIDE, COVER_SIDE, None, target, w, h, place, 1.0, &LayerEffects::NONE) {
                eprintln!("{}: {e}", tr("scene"));
            }
            continue;
        }
        let Some(crop) = layer_crop(&layer.source, layer.crop) else { continue };
        let place = layer.place_in(out.format, main);
        if let Err(e) = gl.draw_layer_with_person(b.tex, b.width, b.height, crop, target, w, h, place, layer.opacity, &layer.effects(), person) {
            eprintln!("{}: {e}", tr("scene"));
        }
    }
    Ok(())
}

/// The scene coming in during this tick, and (while its transition runs) the transition and how far it is.
type Incoming<'a> = Option<(&'a [(Layer, usize)], Option<(Transition, f64)>)>;

/// Draws the canvas of `out` into `tex[0]` for this tick: the scene on the air, or, while a transition runs (`mix`: its
/// kind and progress), the two scenes each on their own canvas (`tex[1]`, `tex[2]`) mixed into it.
#[allow(clippy::too_many_arguments)]
fn render_output(
    gl: &mut GlContext,
    current: &[(Layer, usize)],
    incoming: Incoming<'_>,
    frames: &[TickFrame],
    tex: [u32; 3],
    out: Output,
    main: (u32, u32),
    seen: &Seen,
) -> Result<(), String> {
    let (w, h) = (out.width, out.height);
    match incoming {
        None => render(gl, current, frames, tex[0], out, main, seen),
        Some((next, None)) => render(gl, next, frames, tex[0], out, main, seen),
        Some((next, Some((t, a)))) => {
            render(gl, current, frames, tex[1], out, main, seen)?;
            render(gl, next, frames, tex[2], out, main, seen)?;
            gl.clear(tex[0], w, h, [0.0, 0.0, 0.0, 1.0]).map_err(|e| e.0)?;
            for (new, part, place, alpha) in transition_draws(t, a, w, h).into_iter().flatten() {
                let src = if new { tex[2] } else { tex[1] };
                gl.draw_layer(src, w, h, Some(part), tex[0], w, h, place, alpha, &LayerEffects::NONE).map_err(|e| e.0)?;
            }
            Ok(())
        }
    }
}

/// Draws `iso`'s source alone onto `target` (a canvas of `size`, cleared first) from this tick's frame of its capture
/// (`slot`): the part of it every layer that shows it shows ([`IsoSource::shown`]; an area: of its part of the
/// monitor), fitted with its proportions, cut to their shape and its background blurred as theirs are; the cover over
/// the whole canvas while the recording covers it; nothing (black) while it has no frame (lost, over, never captured),
/// no part of it is shown by all of them on this frame or (shown only with the focus) its window does not have the
/// focus.
fn render_iso(
    gl: &mut GlContext,
    iso: &IsoSource,
    slot: Option<usize>,
    frames: &[TickFrame],
    target: u32,
    size: (u32, u32),
    seen: &Seen,
) -> Result<(), String> {
    let (w, h) = size;
    gl.clear(target, w, h, [0.0, 0.0, 0.0, 1.0]).map_err(|e| e.0)?;
    if !shown_with(&iso.source, iso.only_focused, &seen.focused) {
        return Ok(());
    }
    let Some((b, person)) = slot.and_then(|s| frames.iter().find(|(i, _, _)| *i == s)).and_then(|(_, b, m)| Some(((*b)?, *m))) else {
        return Ok(());
    };
    let whole = Place { x: 0, y: 0, width: w, height: h };
    let drawn = if seen.covers.covers(&iso.source) {
        let Some(cover) = seen.cover else { return Ok(()) };
        gl.draw_layer(cover, COVER_SIDE, COVER_SIDE, None, target, w, h, whole, 1.0, &LayerEffects::NONE)
    } else {
        let Some(part) = iso.shown(b.width, b.height) else { return Ok(()) };
        let place = fitted((part.width, part.height), size);
        let effects = LayerEffects {
            mask: iso.mask_at((place.width, place.height)),
            picture_alpha: iso.source.is_file(),
            background_blur: iso.blur,
            ..LayerEffects::NONE
        };
        gl.draw_layer_with_person(b.tex, b.width, b.height, Some(part), target, w, h, place, 1.0, &effects, person)
    };
    if let Err(e) = drawn {
        eprintln!("{}: {e}", tr("scene"));
    }
    Ok(())
}

/// Where a picture of size `src` goes on a canvas of `size`: as big as it fits with its proportions, centred.
fn fitted(src: (u32, u32), size: (u32, u32)) -> Place {
    let (sw, sh) = (f64::from(src.0.max(1)), f64::from(src.1.max(1)));
    let s = (f64::from(size.0) / sw).min(f64::from(size.1) / sh);
    let width = ((sw * s).round() as u32).clamp(1, size.0.max(1));
    let height = ((sh * s).round() as u32).clamp(1, size.1.max(1));
    Place { x: (size.0.saturating_sub(width) / 2) as i32, y: (size.1.saturating_sub(height) / 2) as i32, width, height }
}

/// A capture's person mask as the compositor holds it: its texture and the mask it holds.
struct MaskTexture {
    slot: usize,
    tex: u32,
    generation: u64,
}

/// The texture of slot `slot`'s person mask, with the newest mask in it (made the first time, all background until
/// the first mask; uploaded only when the mask changed).
fn person_texture(gl: &GlContext, masks: &mut Vec<MaskTexture>, slot: usize, seg: &Segmentation) -> Option<u32> {
    let k = match masks.iter().position(|m| m.slot == slot) {
        Some(k) => k,
        None => {
            masks.push(MaskTexture { slot, tex: gl.create_mask_texture(SAMPLE_W, SAMPLE_H), generation: u64::MAX });
            masks.len() - 1
        }
    };
    let m = &mut masks[k];
    let mask = seg.mask();
    if mask.generation != m.generation {
        if let Err(e) = gl.upload_mask(m.tex, SAMPLE_W, SAMPLE_H, &mask.pixels) {
            eprintln!("{}: {e}", tr("scene"));
            return None;
        }
        m.generation = mask.generation;
    }
    Some(m.tex)
}

/// What the compositor keeps from frame to frame so a steady frame allocates nothing: the layers' textures it knows of
/// (the list only grows, so it is copied only when it grew), and a tick's lists, emptied and filled again.
struct Scratch {
    slots: Vec<Arc<Mutex<LayerShared>>>,
    /// The captures the scenes on the air draw from, each once.
    used: Vec<usize>,
    /// Each used capture's frame for this tick (and its person mask's texture).
    this_tick: Vec<TickFrame>,
    /// (capture, texture) let go this tick: each gets a fence once the draws that read it are queued.
    released: Vec<(usize, usize)>,
    /// The person masks' textures, one per capture a layer blurs (only grows during a recording).
    masks: Vec<MaskTexture>,
}

impl Scratch {
    fn new() -> Scratch {
        // two scenes on the air at most (one coming in), each of at most MAX_LAYERS captures in each format
        let n = 2 * MAX_LAYERS * Format::ALL.len();
        Scratch {
            slots: Vec::with_capacity(4 * n),
            used: Vec::with_capacity(n),
            this_tick: Vec::with_capacity(n),
            released: Vec::with_capacity(n),
            masks: Vec::with_capacity(4 * n),
        }
    }

    /// Catches up with the captures started since the last tick (new ones only come at the end).
    fn sync_slots(&mut self, shared: &Mutex<Vec<Arc<Mutex<LayerShared>>>>) {
        let all = lock(shared);
        if all.len() > self.slots.len() {
            let known = self.slots.len();
            self.slots.extend(all[known..].iter().cloned());
        }
    }
}

/// How long the first canvas waits at most for the first frames of the scene's sources (a source that sends none by
/// then is drawn without: the rest shows).
const FIRST_FRAMES_WAIT_NS: u64 = 3_000_000_000;

/// Before the first canvas: waits until the scene is on the air (the compositor starts before its sources do: an
/// empty program is one not set yet, a scene always has a layer) and every source it shows sent its first frame (a
/// picture is there once read; a source lost counts as there), `wait_ns` at most or until `stop`: a file never starts
/// black. Says whether everything was there.
fn wait_first_frames(
    program: &Mutex<Arc<Program>>,
    shared: &Mutex<Vec<Arc<Mutex<LayerShared>>>>,
    scratch: &mut Scratch,
    stop: &AtomicBool,
    wait_ns: u64,
) -> bool {
    let until = monotonic_ns() + wait_ns;
    loop {
        let p = Arc::clone(&lock(program));
        scratch.sync_slots(shared);
        let there = |i: &usize| {
            scratch.slots.get(*i).is_some_and(|sh| {
                let l = lock(sh);
                l.frames > 0 || l.lost
            })
        };
        if !p.current.is_empty() && p.current.iter().all(|(_, i)| there(i)) {
            return true;
        }
        if stop.load(Ordering::Acquire) || monotonic_ns() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Where the captions' words are on each canvas, told to the sink at each change ([`SceneSink::burned`]): what a clip
/// cut from the recording later covers. Placed again every tick (a few layers: nothing allocated while nothing changes).
/// A captions picture's capture as last uploaded: its slot, the box of its words (None: none), its size.
type Words = (usize, Option<[u32; 4]>, (u32, u32));

struct Burn {
    /// Each captions picture's capture as last uploaded (see [`Words`]).
    words: Vec<Words>,
    /// What each output's canvas shows, as last told.
    shown: [Vec<cast_core::burned::Boxed>; 3],
    /// This tick's boxes of one output (made once).
    now: Vec<cast_core::burned::Boxed>,
}

impl Burn {
    fn new() -> Burn {
        Burn { words: Vec::with_capacity(8), shown: Default::default(), now: Vec::with_capacity(8) }
    }

    /// Slot `slot`'s picture was uploaded: a captions one with `words` (its words' box) or another one (None).
    fn uploaded(&mut self, slot: usize, words: Option<Option<[u32; 4]>>, size: (u32, u32)) {
        self.words.retain(|(s, _, _)| *s != slot);
        if let Some(w) = words {
            self.words.push((slot, w, size));
        }
    }

    /// Places the words of the layers drawn this tick (`layers`, the scene on the air and, during a transition, the one
    /// coming in: both are seen) in every output, and tells the sink what changed.
    fn tell<'a>(
        &mut self,
        layers: impl Iterator<Item = &'a (Layer, usize)> + Clone,
        drawn: impl Fn(&Layer) -> bool,
        outputs: &[Output],
        main: (u32, u32),
        sink: &mut dyn SceneSink,
        now: u64,
    ) {
        for (k, out) in outputs.iter().enumerate().take(self.shown.len()) {
            self.now.clear();
            if !self.words.is_empty() {
                for (layer, slot) in layers.clone() {
                    if !layer.shows_in(out.format) || layer.opacity <= 0.0 || !drawn(layer) {
                        continue;
                    }
                    let Some(&(_, Some(w), size)) = self.words.iter().find(|(s, _, _)| s == slot) else { continue };
                    let Some(crop) = layer_crop(&layer.source, layer.crop) else { continue };
                    let place = layer.place_in(out.format, main);
                    if let Some(b) = cast_core::burned::on_canvas(w, size, crop, place, layer.rotation, (out.width, out.height)) {
                        self.now.push(b);
                    }
                }
                self.now.sort_unstable();
                self.now.dedup();
            }
            if self.now != self.shown[k] {
                sink.burned(out.format, (out.width, out.height), &self.now, now);
                std::mem::swap(&mut self.now, &mut self.shown[k]);
            }
        }
    }
}

/// The sources drawn alone ([`IsoSource`]), and the slot of each one's capture (None while it has none).
type Alone<'a> = (&'a [IsoSource], &'a Mutex<Vec<Option<usize>>>);

/// The compositor's loop: the encoder's side learns the scene's canvas's format, then gets the canvases of every output
/// (`outputs`: the scene's own first, then its other formats; then each source of `alone` by itself) every frame until
/// `stop` (the scene on the air; during a transition, the two scenes mixed, at the same point in every format).
#[allow(clippy::too_many_arguments)]
fn compose(
    outputs: &[Output],
    (isos, iso_slots): Alone<'_>,
    shared: &Mutex<Vec<Arc<Mutex<LayerShared>>>>,
    retired: &Mutex<Retired>,
    program: &Mutex<Arc<Program>>,
    sink: &mut dyn SceneSink,
    fps: u32,
    stop: &AtomicBool,
    frames: &AtomicU64,
    mut seen: Seen,
) {
    let main = (outputs[0].width, outputs[0].height);
    sink.format(&StreamFormat { width: main.0, height: main.1, fourcc: fourcc::XRGB8888, modifier: None });
    let step = 1_000_000_000 / u64::from(fps.clamp(1, 240));
    // per output: the canvas handed on, and the two scenes' own during a transition (made on first use); a source drawn
    // alone has one canvas
    let mut canvases: Vec<[Option<u32>; 3]> = vec![[None; 3]; outputs.len() + isos.len()];
    // what is handed on each tick (an output not drawn keeps id 0)
    let mut handed = vec![TextureFrame { id: 0, width: 0, height: 0 }; outputs.len() + isos.len()];
    // each source drawn alone: its slot this tick, and whether its canvas is wanted
    let mut iso_at: Vec<Option<usize>> = vec![None; isos.len()];
    let mut drawn_isos = vec![false; isos.len()];
    let mut scratch = Scratch::new();
    let mut burn = Burn::new();
    wait_first_frames(program, shared, &mut scratch, stop, FIRST_FRAMES_WAIT_NS);
    let mut next = monotonic_ns();
    while !stop.load(Ordering::Acquire) {
        let now = monotonic_ns();
        if now < next {
            std::thread::sleep(Duration::from_nanos((next - now).min(step)));
            continue;
        }
        // a late tick goes on with the next one due (no burst of frames to catch up); the canvases it missed are told.
        // (Going on from now drew one more at once, and each stall put the told time one tick ahead of the clock.)
        let missed = (now - next) / step;
        next += (missed + 1) * step;
        if missed > 0 {
            sink.missed(missed, now);
        }
        // nothing is drawn for nobody (the captures go on: their newest frame is drawn when it is wanted again)
        if !sink.wanted(now) {
            continue;
        }
        // the program on the air, held (not copied) for this tick
        let p = Arc::clone(&lock(program));
        scratch.sync_slots(shared);
        // the formats drawn this tick (asked before the context is borrowed)
        let mut drawn_formats = [false; 3];
        for (d, o) in drawn_formats.iter_mut().zip(outputs) {
            *d = sink.draws(o.format);
        }
        for (k, d) in drawn_isos.iter_mut().enumerate() {
            *d = sink.draws_iso(k);
        }
        if !isos.is_empty() {
            iso_at.copy_from_slice(&lock(iso_slots)[..isos.len()]);
        }
        sink.tick_begins();
        let Some(gl) = sink.gl() else {
            sink.failed(tr("The scene has no GPU context"));
            return;
        };
        // textures of the pictures no scene shows and of the captures stopped (the draws that read them were queued
        // before this tick), and fences nobody waits on
        {
            let mut r = lock(retired);
            for t in r.textures.drain(..) {
                gl.delete_texture(t);
            }
            for f in r.fences.drain(..) {
                gl.drop_fence(f);
            }
        }
        // every capture used now gives its newest frame once (a source in both scenes is read once, whatever the
        // formats drawn from it)
        let Scratch { slots, used, this_tick, released, masks } = &mut scratch;
        used.clear();
        used.extend(p.current.iter().chain(p.next.iter().flat_map(|(n, _, _)| n.iter())).map(|(_, i)| *i));
        // (and the sources drawn alone, on the air or not)
        used.extend(iso_at.iter().zip(&drawn_isos).filter_map(|(at, d)| at.filter(|_| *d)));
        used.sort_unstable();
        used.dedup();
        this_tick.clear();
        released.clear();
        for &i in used.iter() {
            let Some(sh) = slots.get(i) else { continue };
            // a picture shown for the first time: uploaded now, once (its texture is then its frame for good); a picture
            // that changed (refreshed by the app) is written into the same texture when its size is the same
            let (picture, words, held, media) = {
                let mut l = lock(sh);
                (l.picture.take(), l.words.take(), l.bufs[0], l.media.clone())
            };
            if let Some(pic) = picture.as_ref() {
                burn.uploaded(i, words, (pic.width, pic.height));
            }
            // a media file's newest picture, when it has a new one: written into its texture (the same one while the
            // size stays), and its buffer given back to the player (nothing is allocated per picture)
            if let Some(m) = media {
                let (fresh, over) = {
                    let mut f = lock(&m);
                    (f.take(), f.over)
                };
                if over {
                    lock(sh).over = true;
                }
                if let Some((w, h, rgba)) = fresh {
                    match held {
                        Some(b) if b.width == w && b.height == h => {
                            if let Err(e) = gl.upload_picture(b.tex, w, h, &rgba) {
                                eprintln!("{}: {e}", tr("scene"));
                            }
                        }
                        _ => match gl.picture_texture(w, h, &rgba) {
                            Ok(t) => {
                                let mut l = lock(sh);
                                if l.retired {
                                    gl.delete_texture(t);
                                } else {
                                    if let Some(old) = l.bufs[0].replace(Buf { tex: t, width: w, height: h }) {
                                        gl.delete_texture(old.tex);
                                    }
                                    l.front = Some(0);
                                }
                            }
                            Err(e) => eprintln!("{}: {e}", tr("scene")),
                        },
                    }
                    lock(&m).give_back(rgba);
                }
            }
            if let Some(pic) = picture {
                match held {
                    Some(b) if b.width == pic.width && b.height == pic.height => {
                        if let Err(e) = gl.upload_picture(b.tex, pic.width, pic.height, &pic.rgba) {
                            eprintln!("{}: {e}", tr("scene"));
                        }
                    }
                    _ => match gl.picture_texture(pic.width, pic.height, &pic.rgba) {
                        Ok(t) => {
                            let mut l = lock(sh);
                            if l.retired {
                                gl.delete_texture(t);
                            } else {
                                // (a texture the draws queued before still read is deleted by GL once they ran)
                                if let Some(old) = l.bufs[0].replace(Buf { tex: t, width: pic.width, height: pic.height }) {
                                    gl.delete_texture(old.tex);
                                }
                                l.front = Some(0);
                            }
                        }
                        Err(e) => eprintln!("{}: {e}", tr("scene")),
                    },
                }
            }
            let (buf, ready, prev) = take_frame(sh);
            if let Some(f) = ready {
                gl.wait(f);
            }
            if let Some(pv) = prev {
                released.push((i, pv));
            }
            // a source a layer blurs: its newest person mask (held by an Arc for this tick, not copied)
            let seg = lock(sh).seg.clone();
            let person = seg.and_then(|s| person_texture(gl, masks, i, &s));
            this_tick.push((i, buf, person));
        }
        // a transition's point, once for every format (they show the same moment of it), and its end
        let incoming = match &p.next {
            None => None,
            Some((incoming, t, began)) => {
                let a = transition_progress(*t, now.saturating_sub(*began));
                if a >= 1.0 {
                    // the transition is over: the new scene is on the air (unless another switch came meanwhile); the
                    // segmentation of a source only the outgoing scene blurred is fed no more (before a new switch can
                    // come: one that blurs it again feeds it again)
                    let mut g = lock(program);
                    if g.generation == p.generation {
                        *g = Arc::new(Program { current: incoming.clone(), next: None, generation: p.generation });
                        for (l, i) in p.current.iter() {
                            let still = |(n, k): &(Layer, usize)| k == i && n.blur_strength().is_some();
                            // (a source drawn alone blurred keeps it)
                            let alone = isos.iter().zip(iso_at.iter()).any(|(iso, at)| iso.blur.is_some() && *at == Some(*i));
                            if l.blur_strength().is_some() && !incoming.iter().any(still) && !alone {
                                if let Some(seg) = slots.get(*i).and_then(|sh| lock(sh).seg.take()) {
                                    seg.feed_off();
                                }
                            }
                        }
                    }
                    drop(g);
                    Some((&incoming[..], None))
                } else {
                    Some((&incoming[..], Some((*t, a))))
                }
            }
        };
        // the cover's texture, made once (one that cannot be made draws nothing in a covered layer's place)
        if seen.cover.is_none() {
            let tex = gl.create_texture(COVER_SIDE, COVER_SIDE);
            match gl.clear(tex, COVER_SIDE, COVER_SIDE, COVER) {
                Ok(()) => seen.cover = Some(tex),
                Err(e) => {
                    eprintln!("{}: {e}", tr("scene"));
                    gl.delete_texture(tex);
                }
            }
        }
        let mut drawn = Ok(());
        for (k, out) in outputs.iter().enumerate() {
            if !drawn_formats[k] {
                handed[k] = TextureFrame { id: 0, width: out.width, height: out.height };
                continue;
            }
            let mut tex = [0u32; 3];
            for (t, c) in tex.iter_mut().zip(canvases[k].iter_mut()) {
                *t = *c.get_or_insert_with(|| gl.create_texture(out.width, out.height));
            }
            drawn = render_output(gl, &p.current, incoming, this_tick, tex, *out, main, &seen);
            if drawn.is_err() {
                break;
            }
            handed[k] = TextureFrame { id: tex[0], width: out.width, height: out.height };
        }
        // each source alone, from the same frames
        for (j, iso) in isos.iter().enumerate() {
            let k = outputs.len() + j;
            if drawn.is_err() || !drawn_isos[j] {
                handed[k] = TextureFrame { id: 0, width: main.0, height: main.1 };
                continue;
            }
            let tex = *canvases[k][0].get_or_insert_with(|| gl.create_texture(main.0, main.1));
            drawn = render_iso(gl, iso, iso_at[j], this_tick, tex, main, &seen);
            handed[k] = TextureFrame { id: tex, width: main.0, height: main.1 };
        }
        if let Err(e) = drawn {
            sink.failed(&e);
            return;
        }
        // what the draws read is free once they ran: each texture let go carries a fence for its capture
        for &(i, pv) in released.iter() {
            // (a capture stopped meanwhile writes nothing more: no fence for it)
            if lock(&slots[i]).retired {
                continue;
            }
            let f = gl.fence();
            let old = lock(&slots[i]).released[pv].replace(f);
            if let Some(o) = old {
                gl.drop_fence(o);
            }
        }
        // where the captions' words are now in each canvas, said before the canvases that show them
        let on_air = p.current.iter().chain(p.next.iter().flat_map(|(n, _, _)| n.iter()));
        burn.tell(on_air, |l| l.shown_with(&seen.focused) && !seen.covers.covers(&l.source), outputs, main, sink, now);
        drop(p);
        sink.canvases(&handed, now);
        frames.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(gl) = sink.gl() {
        if let Some(t) = seen.cover.take() {
            gl.delete_texture(t);
        }
        for m in scratch.masks.drain(..) {
            gl.delete_texture(m.tex);
        }
        let mut r = lock(retired);
        for t in r.textures.drain(..) {
            gl.delete_texture(t);
        }
        for f in r.fences.drain(..) {
            gl.drop_fence(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn layer(x: u32, y: u32, w: u32, h: u32) -> Layer {
        Layer::plain(Source::Monitor { connector: "DP-1".into() }, Rect { x, y, width: w, height: h })
    }

    /// A layer may stick out of every edge alike: past the left and the top (a negative corner, as the app sends it) as
    /// past the right and the bottom; one with nothing of it on the canvas is refused, in every format.
    #[test]
    fn a_layer_sticks_out_of_every_edge_alike_and_never_wholly_off() {
        let scene = |place: serde_json::Value, places: serde_json::Value| -> Scene {
            serde_json::from_value(json!({"width": 1920, "height": 1080, "layers": [
                {"source": {"kind": "monitor", "connector": "DP-1"}, "place": place, "places": places}]}))
            .unwrap()
        };
        let p = |x: i32, y: i32| json!({"x": x, "y": y, "width": 640, "height": 360});
        for (x, y) in [(-639, 0), (1919, 0), (0, -359), (0, 1079), (-639, -359)] {
            assert_eq!(scene(p(x, y), json!({})).check(), Ok(()), "{x},{y}");
            assert_eq!(scene(p(0, 0), json!({"9:16": p(x.min(1079), y), "1:1": p(x.min(1079), y.min(1079))})).check(), Ok(()), "{x},{y}");
        }
        for (x, y) in [(-640, 0), (1920, 0), (0, -360), (0, 1080)] {
            assert!(scene(p(x, y), json!({})).check().is_err(), "{x},{y}");
        }
        assert!(scene(p(0, 0), json!({"9:16": p(-640, 0)})).check().is_err());
    }

    #[test]
    fn a_scene_is_checked_before_anything_starts() {
        let ok = Scene { width: 1920, height: 1080, layers: vec![layer(0, 0, 1920, 1080), layer(1440, 760, 400, 300)] };
        assert!(ok.check().is_ok());
        for (bad, why) in [
            (Scene { width: 1921, ..ok.clone() }, "odd width"),
            (Scene { width: 8, ..ok.clone() }, "too small"),
            (Scene { width: 9000, ..ok.clone() }, "too big"),
            (Scene { layers: vec![], ..ok.clone() }, "no layer"),
            (Scene { layers: vec![layer(0, 0, 10, 10); MAX_LAYERS + 1], ..ok.clone() }, "too many layers"),
            (Scene { layers: vec![layer(0, 0, 0, 10)], ..ok.clone() }, "empty place"),
            (Scene { layers: vec![layer(1920, 0, 10, 10)], ..ok.clone() }, "off the canvas"),
            (Scene { layers: vec![Layer { opacity: 1.5, ..layer(0, 0, 10, 10) }], ..ok.clone() }, "opacity over 1"),
            (Scene { layers: vec![Layer { opacity: f32::NAN, ..layer(0, 0, 10, 10) }], ..ok.clone() }, "opacity not a number"),
            (
                Scene { layers: vec![Layer { crop: Some(Rect { x: 0, y: 0, width: 0, height: 4 }), ..layer(0, 0, 10, 10) }], ..ok.clone() },
                "empty crop",
            ),
        ] {
            assert!(bad.check().is_err(), "{why}");
        }
        // a layer sticking out of the canvas is fine (the canvas cuts it)
        assert!(Scene { layers: vec![layer(1800, 1000, 400, 300)], ..ok.clone() }.check().is_ok());
        // the JSON the app sends: opacity and crop may be left out
        let s: Scene = serde_json::from_value(serde_json::json!({
            "width": 1280, "height": 720,
            "layers": [{"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1280, "height": 720}}]
        }))
        .unwrap();
        assert_eq!(s.layers[0].opacity, 1.0);
        assert!(s.layers[0].crop.is_none());
    }

    #[test]
    fn a_layers_places_in_the_other_formats_come_in_the_apps_json_and_are_checked() {
        let monitor = json!({"kind": "monitor", "connector": "DP-1"});
        let place = json!({"x": 1408, "y": 778, "width": 480, "height": 270});
        let l: Layer = serde_json::from_value(json!({
            "source": monitor, "place": place,
            "places": {"9:16": {"x": 40, "y": 1400, "width": 1000, "height": 480}}
        }))
        .unwrap();
        assert_eq!(l.places.vertical, Some(Place { x: 40, y: 1400, width: 1000, height: 480 }));
        assert_eq!(l.place_in(Format::Vertical, (1920, 1080)), Place { x: 40, y: 1400, width: 1000, height: 480 });
        // none of its own in 1:1: where the whole canvas fitted and centred puts it
        assert_eq!(l.place_in(Format::Square, (1920, 1080)), Place { x: 792, y: 674, width: 270, height: 152 });
        assert_eq!(l.place_in(Format::Landscape, (1920, 1080)), l.place);
        // it goes back out as it came in; a layer without any is the JSON of before
        let again: Layer = serde_json::from_value(serde_json::to_value(&l).unwrap()).unwrap();
        assert_eq!(again, l);
        assert!(serde_json::to_value(layer(0, 0, 10, 10)).unwrap().get("places").is_none());
        // a format the engine does not make is refused, not dropped
        assert!(serde_json::from_value::<Layer>(json!({"source": monitor, "place": place, "places": {"4:5": place}})).is_err());
        // each of its own places is on its format's canvas and not empty
        let scene = |places: FormatPlaces| Scene { width: 1920, height: 1080, layers: vec![Layer { places, ..layer(0, 0, 640, 360) }] };
        let at = |x, y, w, h| Some(Place { x, y, width: w, height: h });
        assert_eq!(scene(FormatPlaces { vertical: at(1079, 1919, 10, 10), square: at(0, 0, 4320, 4320) }).check(), Ok(()));
        let vertical = trf("A layer's place in {format} must be on that canvas and not empty", &[("format", "9:16".into())]);
        let square = trf("A layer's place in {format} must be on that canvas and not empty", &[("format", "1:1".into())]);
        for (bad, why) in [
            (FormatPlaces { vertical: at(1080, 0, 10, 10), square: None }, &vertical),
            (FormatPlaces { vertical: at(0, 1920, 10, 10), square: None }, &vertical),
            (FormatPlaces { vertical: at(0, 0, 0, 10), square: None }, &vertical),
            (FormatPlaces { vertical: None, square: at(0, 1080, 10, 10) }, &square),
            (FormatPlaces { vertical: None, square: at(0, 0, 4321, 10) }, &square),
        ] {
            assert_eq!(scene(bad).check(), Err(why.clone()), "{bad:?}");
        }
    }

    #[test]
    fn layer_effects_come_in_the_apps_json_and_old_json_still_reads() {
        let monitor = json!({"kind": "monitor", "connector": "DP-1"});
        let place = json!({"x": 0, "y": 0, "width": 640, "height": 360});
        // the JSON of before: no effect at all, drawn as it is, written back the same
        let old = json!({"source": monitor, "place": place, "opacity": 0.5});
        let l: Layer = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(
            l,
            Layer { opacity: 0.5, ..Layer::plain(Source::Monitor { connector: "DP-1".into() }, Rect { x: 0, y: 0, width: 640, height: 360 }) }
        );
        assert_eq!(l.effects(), LayerEffects::NONE);
        assert_eq!(serde_json::to_value(&l).unwrap(), json!({"source": monitor, "place": place, "crop": null, "opacity": 0.5}));
        // every effect, as the app sends them
        let l: Layer = serde_json::from_value(json!({
            "source": monitor, "place": place,
            "trim": {"top": 24, "right": 0, "bottom": 0, "left": 0},
            "rotation": -12.5,
            "mask": {"shape": "rect", "radius": 6, "feather": 0},
            "chroma_key": {"color": [0, 255, 0], "tolerance": 0.32},
            "color": {"temperature": -4, "contrast": 6}
        }))
        .unwrap();
        assert_eq!(l.trim, Some(Trim { top: 24, ..Trim::default() }));
        assert_eq!(l.mask, Some(Mask::Rect { radius: 6.0, feather: 0.0 }));
        assert_eq!(l.chroma_key, Some(ChromaKey { color: [0, 255, 0], tolerance: 0.32 }));
        assert_eq!(l.color, Some(ColorAdjust { temperature: -4.0, contrast: 6.0 }));
        let fx = l.effects();
        assert_eq!(fx.trim, [24, 0, 0, 0], "top, right, bottom, left");
        assert_eq!(fx.rotation_deg, -12.5);
        assert_eq!(fx.mask, LayerMask::Rect { radius: 6.0, feather: 0.0 });
        assert_eq!(fx.chroma_key, Some(([0, 255, 0], 0.32)));
        assert_eq!((fx.temperature, fx.contrast), (-4.0, 6.0));
        // and it goes back out as it came in
        let again: Layer = serde_json::from_value(serde_json::to_value(&l).unwrap()).unwrap();
        assert_eq!(again, l);
        // the other masks, nulls, and what may be left out
        let mask = |v: serde_json::Value| serde_json::from_value::<Mask>(v).unwrap();
        assert_eq!(mask(json!({"shape": "ellipse", "feather": 4})), Mask::Ellipse { feather: 4.0 });
        assert_eq!(mask(json!({"shape": "gradient", "angle": 90, "feather": 0})), Mask::Gradient { angle: 90.0, feather: 0.0 });
        assert_eq!(mask(json!({"shape": "gradient"})), Mask::Gradient { angle: 90.0, feather: 0.0 });
        assert_eq!(mask(json!({"shape": "rect"})), Mask::Rect { radius: 0.0, feather: 0.0 });
        assert!(serde_json::from_value::<Mask>(json!({"shape": "star"})).is_err());
        let l: Layer =
            serde_json::from_value(json!({"source": monitor, "place": place, "mask": null, "chroma_key": null, "color": null, "trim": {"left": 8}}))
                .unwrap();
        assert_eq!((l.mask, l.chroma_key, l.color), (None, None, None));
        assert_eq!(l.effects().trim, [0, 0, 0, 8]);
        assert_eq!(serde_json::from_value::<ColorAdjust>(json!({"contrast": 10})).unwrap(), ColorAdjust { temperature: 0.0, contrast: 10.0 });
        // a key colour is three bytes
        assert!(serde_json::from_value::<ChromaKey>(json!({"color": [0, 300, 0], "tolerance": 0.3})).is_err());
        assert!(serde_json::from_value::<ChromaKey>(json!({"color": [0, 255], "tolerance": 0.3})).is_err());
    }

    #[test]
    fn a_background_blur_comes_in_the_apps_json_and_reaches_the_compositor() {
        let camera = json!({"kind": "camera", "node": "cam"});
        let place = json!({"x": 0, "y": 0, "width": 640, "height": 360});
        let read =
            |blur: serde_json::Value| serde_json::from_value::<Layer>(json!({"source": camera, "place": place, "background_blur": blur})).unwrap();
        // as the app sends it (only when on): its strength
        let l = read(json!({"strength": 0.45}));
        assert_eq!(l.background_blur, Some(BackgroundBlur { on: true, strength: 0.45 }));
        assert_eq!(l.effects().background_blur, Some(0.45));
        // as written whole; left out: on, at its default strength
        assert_eq!(read(json!({"on": true, "strength": 1})).effects().background_blur, Some(1.0));
        assert_eq!(read(json!({})).background_blur, Some(BackgroundBlur { on: true, strength: 0.6 }));
        // off, or of no strength: drawn as it is, nothing segmented
        assert_eq!(read(json!({"on": false, "strength": 0.8})).effects().background_blur, None);
        assert_eq!(read(json!({"strength": 0})).blur_strength(), None);
        assert_eq!(read(serde_json::Value::Null).background_blur, None);
        // without it, the JSON of before: none, and nothing written for it
        let plain = Layer::plain(Source::Camera { node: "cam".into() }, Rect { x: 0, y: 0, width: 640, height: 360 });
        assert_eq!(plain.effects().background_blur, None);
        assert!(serde_json::to_value(&plain).unwrap().get("background_blur").is_none());
        // and it goes back out as it came in
        let again: Layer = serde_json::from_value(serde_json::to_value(&l).unwrap()).unwrap();
        assert_eq!(again, l);
        assert!(serde_json::from_value::<BackgroundBlur>(json!({"on": "yes"})).is_err());
    }

    #[test]
    fn a_background_blur_is_for_a_video_layer_and_of_a_strength_from_0_to_1() {
        let blur = |strength: f32| Some(BackgroundBlur { on: true, strength });
        let at = |source: Source, b: Option<BackgroundBlur>| Scene {
            width: 1280,
            height: 720,
            layers: vec![Layer { background_blur: b, ..Layer::plain(source, Rect { x: 0, y: 0, width: 640, height: 360 }) }],
        };
        let camera = Source::Camera { node: "cam".into() };
        let picture = Source::Image { path: "/tmp/p.kci".into() };
        for source in [
            camera.clone(),
            Source::Window { id: 7 },
            Source::Monitor { connector: "DP-1".into() },
            Source::Area { connector: "DP-1".into(), x: 0, y: 0, width: 400, height: 300 },
        ] {
            for s in [0.0, 0.6, 1.0] {
                assert_eq!(at(source.clone(), blur(s)).check(), Ok(()), "{source:?} {s}");
            }
        }
        let strength = tr("A layer's background blur strength goes from 0 to 1");
        for s in [1.01, -0.1, f32::NAN, f32::INFINITY] {
            assert_eq!(at(camera.clone(), blur(s)).check(), Err(strength.to_string()), "{s}");
        }
        // a picture has no person to find: refused while on (a blur left off on it is no harm)
        let not_picture = tr("The background blur is for a camera's, a window's or a screen's layer, not a picture's");
        assert_eq!(at(picture.clone(), blur(0.5)).check(), Err(not_picture.to_string()));
        assert_eq!(at(picture, Some(BackgroundBlur { on: false, strength: 0.5 })).check(), Ok(()));
    }

    /// A window's layer shown only while the window has the focus: drawn exactly while the compositor says that window
    /// has it, never while it is not known; refused on any other kind of layer; its JSON without it is as before.
    #[test]
    fn a_layer_shown_only_with_the_focus() {
        let rect = Rect { x: 0, y: 0, width: 640, height: 360 };
        let win = Layer { only_focused: true, ..Layer::plain(Source::Window { id: 7 }, rect) };
        let always = Layer::plain(Source::Window { id: 7 }, rect);
        let f = crate::focus::Focused::default();
        assert!(!win.shown_with(&f), "not known: not drawn");
        assert!(always.shown_with(&f));
        f.set(Some(7));
        assert!(win.shown_with(&f));
        f.set(Some(8));
        assert!(!win.shown_with(&f) && always.shown_with(&f));
        f.set(None);
        assert!(!win.shown_with(&f));
        let ok = Scene { width: 1280, height: 720, layers: vec![win.clone()] };
        assert_eq!(ok.check(), Ok(()));
        let screen = Layer { only_focused: true, ..Layer::plain(Source::Monitor { connector: "DP-1".into() }, rect) };
        assert_eq!(
            Scene { layers: vec![screen], ..ok.clone() }.check(),
            Err(tr("Only a window's layer can be shown only while it has the focus").into())
        );
        assert!(!serde_json::to_value(&always).unwrap().as_object().unwrap().contains_key("only_focused"));
        assert_eq!(serde_json::to_value(&win).unwrap()["only_focused"], json!(true));
        let back: Layer = serde_json::from_value(json!({"source": {"kind": "window", "id": 7}, "place": rect})).unwrap();
        assert!(!back.only_focused);
    }

    #[test]
    fn effects_out_of_range_are_refused_with_a_reason() {
        let ok = Scene { width: 1280, height: 720, layers: vec![layer(0, 0, 640, 360)] };
        let with = |l: Layer| Scene { layers: vec![l], ..ok.clone() };
        let good = Layer {
            trim: Some(Trim { top: 24, right: 0, bottom: 0, left: 0 }),
            rotation: 360.0,
            mask: Some(Mask::Rect { radius: 2000.0, feather: 0.0 }),
            chroma_key: Some(ChromaKey { color: [0, 255, 0], tolerance: 1.0 }),
            color: Some(ColorAdjust { temperature: -100.0, contrast: 100.0 }),
            ..layer(0, 0, 640, 360)
        };
        assert_eq!(with(good.clone()).check(), Ok(()));
        let rotation = tr("A layer's rotation goes from -360 to 360 degrees");
        let mask = tr("A layer's mask radius and feather go from 0 to 2000 px");
        let angle = tr("A layer's mask angle goes from -360 to 360 degrees");
        let key = tr("A layer's chroma key tolerance goes from 0 to 1");
        let color = tr("A layer's temperature and contrast go from -100 to 100");
        let trim = tr("A layer's trim must leave part of its picture");
        let t = |top, right, bottom, left| Some(Trim { top, right, bottom, left });
        let area = Source::Area { connector: "DP-1".into(), x: 0, y: 0, width: 400, height: 300 };
        for (bad, why) in [
            (Layer { rotation: 360.5, ..good.clone() }, rotation),
            (Layer { rotation: -400.0, ..good.clone() }, rotation),
            (Layer { rotation: f32::NAN, ..good.clone() }, rotation),
            (Layer { rotation: f32::INFINITY, ..good.clone() }, rotation),
            (Layer { mask: Some(Mask::Rect { radius: 2000.5, feather: 0.0 }), ..good.clone() }, mask),
            (Layer { mask: Some(Mask::Rect { radius: 0.0, feather: -1.0 }), ..good.clone() }, mask),
            (Layer { mask: Some(Mask::Ellipse { feather: f32::NAN }), ..good.clone() }, mask),
            (Layer { mask: Some(Mask::Gradient { angle: 90.0, feather: 2001.0 }), ..good.clone() }, mask),
            (Layer { mask: Some(Mask::Gradient { angle: 720.0, feather: 0.0 }), ..good.clone() }, angle),
            (Layer { mask: Some(Mask::Gradient { angle: f32::NAN, feather: 0.0 }), ..good.clone() }, angle),
            (Layer { chroma_key: Some(ChromaKey { color: [0, 255, 0], tolerance: 1.01 }), ..good.clone() }, key),
            (Layer { chroma_key: Some(ChromaKey { color: [0, 255, 0], tolerance: -0.1 }), ..good.clone() }, key),
            (Layer { chroma_key: Some(ChromaKey { color: [0, 255, 0], tolerance: f32::NAN }), ..good.clone() }, key),
            (Layer { color: Some(ColorAdjust { temperature: 101.0, contrast: 0.0 }), ..good.clone() }, color),
            (Layer { color: Some(ColorAdjust { temperature: 0.0, contrast: -100.5 }), ..good.clone() }, color),
            (Layer { color: Some(ColorAdjust { temperature: f32::NEG_INFINITY, contrast: 0.0 }), ..good.clone() }, color),
            // a trim that leaves nothing: of the crop, of an area, of any picture at all
            (Layer { crop: Some(Rect { x: 0, y: 0, width: 100, height: 100 }), trim: t(0, 50, 0, 50), ..good.clone() }, trim),
            (Layer { crop: Some(Rect { x: 0, y: 0, width: 100, height: 100 }), trim: t(100, 0, 0, 0), ..good.clone() }, trim),
            (Layer { source: area.clone(), trim: t(150, 0, 150, 0), ..good.clone() }, trim),
            (Layer { trim: t(0, u32::MAX, 0, u32::MAX), ..good.clone() }, trim),
            (Layer { trim: t(16384, 0, 0, 0), ..good.clone() }, trim),
        ] {
            assert_eq!(with(bad.clone()).check(), Err(why.to_string()), "{bad:?}");
        }
        // what the crop or the area leaves room for passes
        assert_eq!(with(Layer { crop: Some(Rect { x: 0, y: 0, width: 100, height: 100 }), trim: t(0, 49, 0, 50), ..good.clone() }).check(), Ok(()));
        assert_eq!(with(Layer { source: area, trim: t(0, 199, 0, 200), ..good.clone() }).check(), Ok(()));
        assert_eq!(with(Layer { trim: t(4000, 0, 0, 0), ..good }).check(), Ok(()), "a monitor's size is known when it is drawn");
    }

    #[test]
    fn an_area_is_always_its_layers_crop() {
        let monitor = Source::Monitor { connector: "DP-1".into() };
        let area = Source::Area { connector: "DP-1".into(), x: 100, y: 50, width: 800, height: 600 };
        let c = |x, y, w, h| Rect { x, y, width: w, height: h };
        assert_eq!(layer_crop(&monitor, None), Some(None), "a monitor: the whole capture");
        assert_eq!(layer_crop(&monitor, Some(c(1, 2, 3, 4))), Some(Some(c(1, 2, 3, 4))));
        // an area is captured as its monitor: only the area shows (what the person approved)
        assert_eq!(layer_crop(&area, None), Some(Some(c(100, 50, 800, 600))));
        // a crop on an area stays inside it
        assert_eq!(layer_crop(&area, Some(c(10, 20, 5000, 5000))), Some(Some(c(110, 70, 790, 580))));
        assert_eq!(layer_crop(&area, Some(c(900, 0, 10, 10))), None, "a crop off the area shows nothing");
    }

    #[test]
    fn a_window_is_captured_only_while_it_is_the_approved_apps() {
        let open = |id: u64, app: &str| cast_capture::screencast::Window { id, title: "t".into(), app_id: app.into() };
        let approved = vec![(7, "org.gnome.TextEditor".to_string())];
        assert!(check_window(7, &approved, &[open(7, "org.gnome.TextEditor")]).is_ok());
        assert!(check_window(7, &approved, &[open(7, "org.mozilla.firefox")]).is_err(), "another app under the same id");
        assert!(check_window(7, &approved, &[]).is_err(), "gone");
        assert!(check_window(8, &approved, &[open(8, "org.gnome.TextEditor")]).is_err(), "never approved");
    }

    #[test]
    fn a_camera_is_captured_only_as_the_node_approved() {
        let approved = vec![("kalango-test-cam".to_string(), 721)];
        assert_eq!(approved_camera("kalango-test-cam", &approved), Ok(721));
        assert_eq!(
            approved_camera("v4l2_input.other", &approved),
            Err(trf("The camera {name} was not approved for this recording", &[("name", "v4l2_input.other".into())]))
        );
    }

    #[test]
    fn a_picture_layer_comes_as_the_app_sends_it_and_its_path_is_absolute() {
        let l: Layer = serde_json::from_value(json!({
            "source": {"kind": "image", "path": "/home/me/.cache/kalango-cast/tag.kci"},
            "place": {"x": 40, "y": 600, "width": 480, "height": 96},
            "opacity": 0.9
        }))
        .unwrap();
        assert_eq!(l.source, Source::Image { path: "/home/me/.cache/kalango-cast/tag.kci".into() });
        assert!(l.effects().picture_alpha, "a picture is drawn with its own transparency");
        assert!(!layer(0, 0, 10, 10).effects().picture_alpha, "a screen is opaque");
        let scene = |path: &str| Scene { width: 1280, height: 720, layers: vec![Layer { source: Source::Image { path: path.into() }, ..l.clone() }] };
        assert_eq!(scene("/home/me/tag.kci").check(), Ok(()));
        assert_eq!(scene("tag.kci").check(), Err(tr("A picture's path must be absolute").to_string()));
        assert_eq!(scene("").check(), Err(tr("A picture's path must be absolute").to_string()));
    }

    /// The compositor's side of a test: each canvas read back into memory.
    struct ReadBack {
        gl: GlContext,
        buf: Vec<u8>,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl VideoSink for ReadBack {
        fn format(&mut self, _f: &StreamFormat) {}

        fn frame(&mut self, frame: &VideoFrame, _received_ns: u64) -> Option<u64> {
            if let VideoFrame::Texture(t) = frame {
                self.gl.read_bgra(t.id, t.width, t.height, &mut self.buf);
                lock(&self.out).clone_from(&self.buf);
            }
            None
        }
    }

    impl SceneSink for ReadBack {
        fn gl(&mut self) -> Option<&mut GlContext> {
            Some(&mut self.gl)
        }
    }

    /// A canvas drawn after `since` canvases (waits up to 5 s).
    fn canvas_after(capture: &SceneCapture, out: &Mutex<Vec<u8>>, since: u64) -> Vec<u8> {
        let t = std::time::Instant::now();
        while capture.frames.load(Ordering::Relaxed) < since + 2 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        lock(out).clone()
    }

    /// A file never starts black: the first canvas waits for the scene to be set on the air (the compositor starts
    /// before the sources do) and for the first frame of every source it shows; one that sends nothing is drawn
    /// without after the wait, one lost counts as there, and stopping ends the wait at once. Without the wait (the
    /// critic's mutation, `FIRST_FRAMES_WAIT_NS` = 0) the first canvas came before the screen's first frame.
    #[test]
    fn the_first_canvas_waits_for_the_scene_and_its_sources_first_frames() {
        let program: Arc<Mutex<Arc<Program>>> = Arc::default();
        let shared: Arc<Mutex<Vec<Arc<Mutex<LayerShared>>>>> = Arc::default();
        let stop = AtomicBool::new(false);
        let screen = Arc::new(Mutex::new(LayerShared::default()));
        let picture = Arc::new(Mutex::new(LayerShared { frames: 1, ..LayerShared::default() }));
        let feeder = {
            let (program, shared, screen) = (program.clone(), shared.clone(), screen.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                lock(&shared).extend([screen.clone(), picture]);
                let current: Drawn = vec![(layer(0, 0, 10, 10), 0), (layer(10, 0, 10, 10), 1)].into();
                *lock(&program) = Arc::new(Program { current, ..Program::default() });
                std::thread::sleep(Duration::from_millis(150));
                lock(&screen).frames = 1;
            })
        };
        let t = std::time::Instant::now();
        let all_there = wait_first_frames(&program, &shared, &mut Scratch::new(), &stop, FIRST_FRAMES_WAIT_NS);
        let waited = t.elapsed();
        feeder.join().unwrap();
        assert!(all_there, "every source sent its first frame in time");
        assert!(waited >= Duration::from_millis(300), "waited for the scene and the screen's first frame: {waited:?}");
        assert!(waited < Duration::from_secs(2), "not a moment longer than needed: {waited:?}");
        const { assert!(FIRST_FRAMES_WAIT_NS >= 1_000_000_000, "a slow camera gets a second or more") };
        // a source that sends nothing: the canvas goes on without it once the wait is over
        lock(&screen).frames = 0;
        let t = std::time::Instant::now();
        assert!(!wait_first_frames(&program, &shared, &mut Scratch::new(), &stop, 200_000_000));
        assert!(t.elapsed() >= Duration::from_millis(200), "waited the whole wait");
        // lost: counts as there (nothing of it will come)
        lock(&screen).lost = true;
        let t = std::time::Instant::now();
        assert!(wait_first_frames(&program, &shared, &mut Scratch::new(), &stop, FIRST_FRAMES_WAIT_NS));
        assert!(t.elapsed() < Duration::from_millis(100));
        // stopping ends the wait at once
        lock(&screen).lost = false;
        stop.store(true, Ordering::Release);
        let t = std::time::Instant::now();
        assert!(!wait_first_frames(&program, &shared, &mut Scratch::new(), &stop, FIRST_FRAMES_WAIT_NS));
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    /// On the GPU (skipped where there is none): a covered screen's, area's or window's layer is drawn as a plain dark
    /// picture in its place whatever its effects and opacity, nothing of its frame; the other layers are as they are.
    #[test]
    fn a_covered_layer_shows_nothing_of_what_it_captures() {
        let Ok(mut gl) = GlContext::new(None) else {
            eprintln!("skipped: no GPU context");
            return;
        };
        let covers = crate::privacy::Covers::default();
        let cover = gl.create_texture(COVER_SIDE, COVER_SIDE);
        gl.clear(cover, COVER_SIDE, COVER_SIDE, COVER).unwrap();
        let seen = Seen { focused: crate::focus::Focused::default(), covers: covers.clone(), cover: Some(cover) };
        let red = gl.picture_texture(4, 4, &[255, 0, 0, 255].repeat(16)).unwrap();
        let frames: Vec<TickFrame> = vec![(0, Some(Buf { tex: red, width: 4, height: 4 }), None)];
        let target = gl.create_texture(64, 32);
        let out = Output { format: Format::Landscape, width: 64, height: 32 };
        let rect = Rect { x: 0, y: 0, width: 32, height: 32 };
        let camera = Layer::plain(Source::Camera { node: "c".into() }, Rect { x: 32, y: 0, width: 32, height: 32 });
        for source in [
            Source::Monitor { connector: "DP-1".into() },
            Source::Area { connector: "DP-1".into(), x: 0, y: 0, width: 4, height: 4 },
            Source::Window { id: 3 },
        ] {
            let odd =
                Layer { opacity: 0.5, chroma_key: Some(ChromaKey { color: [0, 255, 0], tolerance: 0.1 }), ..Layer::plain(source.clone(), rect) };
            for layer in [Layer::plain(source.clone(), rect), odd] {
                let layers = vec![(layer, 0), (camera.clone(), 0)];
                let mut px = Vec::new();
                let mut left_and_right = |gl: &mut GlContext| {
                    render(gl, &layers, &frames, target, out, (64, 32), &seen).unwrap();
                    gl.read_bgra(target, 64, 32, &mut px);
                    let at = |x: usize, y: usize| [px[(y * 64 + x) * 4], px[(y * 64 + x) * 4 + 1], px[(y * 64 + x) * 4 + 2]];
                    ((0..32).flat_map(|y| (0..31).map(move |x| (x, y))).map(|(x, y)| at(x, y)[2]).max().unwrap(), at(48, 16))
                };
                covers.set_now(false);
                let (l, r) = left_and_right(&mut gl);
                assert!(l > 100 && r == [0, 0, 255], "as it is: {l} {r:?}");
                covers.set_now(true);
                let (l, r) = left_and_right(&mut gl);
                assert!(l < 20, "nothing of the screen ({source:?}): {l}");
                assert_eq!(r, [0, 0, 255], "the camera as it is");
            }
        }
    }

    /// On the GPU (skipped where there is none): a source alone (its ISO file) is the whole of what it captures, fitted
    /// with its proportions (an area: its part); covered as the recording covers it, the cover over the whole canvas and
    /// nothing of its frame (a camera is never covered); nothing at all while it has no frame (lost: never its last
    /// picture) or, shown only with the focus, while its window does not have it.
    #[test]
    fn a_source_alone_is_drawn_whole_covered_or_not_at_all() {
        let Ok(mut gl) = GlContext::new(None) else {
            eprintln!("skipped: no GPU context");
            return;
        };
        let covers = crate::privacy::Covers::default();
        let cover = gl.create_texture(COVER_SIDE, COVER_SIDE);
        gl.clear(cover, COVER_SIDE, COVER_SIDE, COVER).unwrap();
        let focused = crate::focus::Focused::default();
        let seen = Seen { focused: focused.clone(), covers: covers.clone(), cover: Some(cover) };
        // a 4×4 picture: its left half red, its right half green
        let rg: Vec<u8> = (0..16).flat_map(|i| if i % 4 < 2 { [255, 0, 0, 255] } else { [0, 255, 0, 255] }).collect();
        let tex = gl.picture_texture(4, 4, &rg).unwrap();
        let frames: Vec<TickFrame> = vec![(0, Some(Buf { tex, width: 4, height: 4 }), None), (1, None, None)];
        let target = gl.create_texture(64, 32);
        let mut px = Vec::new();
        // the canvas read back: (red, green, blue) at (x, y)
        let mut draw = |gl: &mut GlContext, source: Source, only_focused: bool, slot: Option<usize>| {
            render_iso(gl, &IsoSource::whole(source, only_focused), slot, &frames, target, (64, 32), &seen).unwrap();
            gl.read_bgra(target, 64, 32, &mut px);
            let at = |x: usize, y: usize| (px[(y * 64 + x) * 4 + 2], px[(y * 64 + x) * 4 + 1], px[(y * 64 + x) * 4]);
            (0..32).flat_map(|y| (0..64).map(move |x| (x, y))).map(|(x, y)| at(x, y)).collect::<Vec<_>>()
        };
        let at = |c: &[(u8, u8, u8)], x: usize, y: usize| c[y * 64 + x];
        let screen = Source::Monitor { connector: "DP-1".into() };
        // the square picture fitted: 32×32 in the middle, black beside it
        let c = draw(&mut gl, screen.clone(), false, Some(0));
        assert_eq!((at(&c, 20, 16), at(&c, 44, 16), at(&c, 4, 16), at(&c, 60, 16)), ((255, 0, 0), (0, 255, 0), (0, 0, 0), (0, 0, 0)));
        // an area: its part only (the left half, red), fitted (16×32 in the middle)
        let area = Source::Area { connector: "DP-1".into(), x: 0, y: 0, width: 2, height: 4 };
        let c = draw(&mut gl, area.clone(), false, Some(0));
        assert_eq!((at(&c, 26, 16), at(&c, 34, 16), at(&c, 20, 16)), ((255, 0, 0), (255, 0, 0), (0, 0, 0)), "the area alone");
        // (its edge blends with the next pixel by less than half, as a layer's crop does: never the rest of the monitor)
        assert!(c.iter().all(|p| p.1 < p.0 || *p == (0, 0, 0)), "nothing of the rest of the monitor");
        // covered: the cover over the whole canvas, nothing of the frame; a camera is not a screen
        covers.set_now(true);
        for s in [screen.clone(), area, Source::Window { id: 3 }] {
            let c = draw(&mut gl, s.clone(), false, Some(0));
            assert!(c.iter().all(|p| p.0 < 20 && p.1 < 20), "{s:?} covered: nothing of it");
            assert!(c.iter().all(|p| *p == c[0]) && c[0] != (0, 0, 0), "{s:?}: the cover, whole");
        }
        let c = draw(&mut gl, Source::Camera { node: "c".into() }, false, Some(0));
        assert_eq!(at(&c, 20, 16), (255, 0, 0), "a camera as it is");
        covers.set_now(false);
        // no frame (lost), no capture, or a window without the focus that shows only with it: black
        let black = vec![(0, 0, 0); 64 * 32];
        assert!(draw(&mut gl, screen.clone(), false, Some(1)) == black, "lost: nothing");
        assert!(draw(&mut gl, screen, false, None) == black, "never captured: nothing");
        assert!(draw(&mut gl, Source::Window { id: 3 }, true, Some(0)) == black, "without the focus: nothing");
        focused.set(Some(3));
        assert_eq!(at(&draw(&mut gl, Source::Window { id: 3 }, true, Some(0)), 20, 16), (255, 0, 0), "with it: the window");
        assert_eq!(fitted((1080, 1920), (1920, 1080)), Place { x: 656, y: 0, width: 608, height: 1080 });
        assert_eq!(fitted((1920, 1080), (1920, 1080)), Place { x: 0, y: 0, width: 1920, height: 1080 });
    }

    /// On the GPU (skipped where there is none): drawn alone, a source never shows what a layer of the recording's scenes
    /// that shows it hides, for each way a layer hides part of it (its crop, its trim, its shape, its background blur),
    /// with one layer and with several layers of it hiding by different amounts (in different places, stretched): pixel
    /// by pixel, what it shows alone is in the part every layer shows and no brighter than where each layer, drawn as the
    /// recording draws it, shows it; and it is what the most hiding of them leaves (no less). Layers no one cut could
    /// hide what each hides for (no part shown by all; a shape in a part another layer shows differently; two shapes)
    /// are refused, with why.
    #[test]
    fn a_source_alone_shows_nothing_a_layer_of_it_hides() {
        use cast_encode::gl::layer_src;
        let Ok(mut gl) = GlContext::new(None) else {
            eprintln!("skipped: no GPU context");
            return;
        };
        let seen = Seen { focused: crate::focus::Focused::default(), covers: crate::privacy::Covers::default(), cover: None };
        // a 32×32 frame whose every pixel says where it is: red 8·x, green 8·y, blue full
        const S: u32 = 32;
        let rgba: Vec<u8> = (0..S * S).flat_map(|i| [(i % S * 8) as u8, (i / S * 8) as u8, 255, 255]).collect();
        let tex = gl.picture_texture(S, S, &rgba).unwrap();
        let frames: Vec<TickFrame> = vec![(0, Some(Buf { tex, width: S, height: S }), None)];
        const CANVAS: (u32, u32) = (160, 120);
        let iso_tex = gl.create_texture(CANVAS.0, CANVAS.1);
        let screen = Source::Monitor { connector: "DP-1".into() };
        let mut px = Vec::new();
        let read = |gl: &GlContext, t: u32, (w, h): (u32, u32), px: &mut Vec<u8>| -> Vec<[u8; 3]> {
            gl.read_bgra(t, w, h, px);
            px.chunks(4).map(|p| [p[2], p[1], p[0]]).collect()
        };
        let alone_of = |layers: &[Layer]| IsoSource::of(&screen, &layers.iter().collect::<Vec<_>>(), &[Format::Landscape], CANVAS);
        let mut draw_alone = |gl: &mut GlContext, iso: &IsoSource, frames: &[TickFrame]| {
            render_iso(gl, iso, Some(0), frames, iso_tex, CANVAS, &seen).unwrap();
            read(gl, iso_tex, CANVAS, &mut px)
        };
        // each layer drawn as the recording draws it, alone on a canvas of its place's size
        let mut lpx = Vec::new();
        let mut draw_layer = |gl: &mut GlContext, l: &Layer| {
            let (w, h) = (l.place.width, l.place.height);
            let t = gl.create_texture(w, h);
            gl.clear(t, w, h, [0.0, 0.0, 0.0, 1.0]).unwrap();
            let crop = layer_crop(&l.source, l.crop).unwrap();
            gl.draw_layer(tex, S, S, crop, t, w, h, Place { x: 0, y: 0, width: w, height: h }, 1.0, &l.effects()).unwrap();
            let out = read(gl, t, (w, h), &mut lpx);
            gl.delete_texture(t);
            out
        };
        let place = |w: u32, h: u32| Place { x: 0, y: 0, width: w, height: h };
        let layer = |p: Place| Layer::plain(screen.clone(), p);
        let rect = |x: u32, y: u32, width: u32, height: u32| Rect { x, y, width, height };
        let trim = |top: u32, right: u32, bottom: u32, left: u32| Some(Trim { top, right, bottom, left });
        // alone: nothing outside a layer's part, nothing brighter than that layer shows it; something shown
        let mut check = |gl: &mut GlContext, layers: &[Layer], what: &str| -> Vec<[u8; 3]> {
            let iso = alone_of(layers).unwrap_or_else(|e| panic!("{what}: refused: {e}"));
            let alone = draw_alone(gl, &iso, &frames);
            let drawn: Vec<_> = layers.iter().map(|l| draw_layer(gl, l)).collect();
            let mut shown = 0;
            for (k, p) in alone.iter().enumerate() {
                let b = f32::from(p[2]);
                if b <= 24.0 {
                    continue;
                }
                shown += 1;
                // (the frame's point it shows, over black at its alpha)
                let (u, v) = (f32::from(p[0]) * 255.0 / b / 8.0 + 0.5, f32::from(p[1]) * 255.0 / b / 8.0 + 0.5);
                for (l, lp) in layers.iter().zip(&drawn) {
                    let t = l.trim.unwrap_or_default();
                    let crop = layer_crop(&l.source, l.crop).unwrap();
                    let [u0, v0, u1, v1] = layer_src(S, S, crop, [t.top, t.right, t.bottom, t.left]).unwrap().map(|c| c * S as f32);
                    let (x, y) = (k as u32 % CANVAS.0, k as u32 / CANVAS.0);
                    assert!(
                        u > u0 - 1.5 && u < u1 + 1.5 && v > v0 - 1.5 && v < v1 + 1.5,
                        "{what}: ({x}, {y}) shows the frame's ({u:.1}, {v:.1}), out of a layer's part {:?}",
                        [u0, v0, u1, v1]
                    );
                    // as bright as that layer shows it there at most (its nearest pixels)
                    let (w, h) = (l.place.width as i32, l.place.height as i32);
                    let lx = ((u - u0) / (u1 - u0) * w as f32) as i32;
                    let ly = ((v - v0) / (v1 - v0) * h as f32) as i32;
                    let near = (-1..=1)
                        .flat_map(|dy| (-1..=1).map(move |dx| (dx, dy)))
                        .map(|(dx, dy)| lp[((ly + dy).clamp(0, h - 1) * w + (lx + dx).clamp(0, w - 1)) as usize][2])
                        .max()
                        .unwrap();
                    assert!(p[2] <= near.saturating_add(24), "{what}: ({x}, {y}) is {} bright, a layer shows it {near} at most", p[2]);
                }
            }
            assert!(shown > 100, "{what}: something of it is shown ({shown} pixels)");
            alone
        };
        let whole = place(64, 64);
        // its crop: one layer's part; several layers' parts, only where all meet (as one layer of that part draws it)
        check(&mut gl, &[Layer { crop: Some(rect(4, 6, 20, 16)), ..layer(whole) }], "a crop");
        let two = check(
            &mut gl,
            &[
                Layer { crop: Some(rect(4, 6, 20, 16)), ..layer(whole) },
                Layer { crop: Some(rect(10, 2, 20, 26)), ..layer(place(40, 30)) },
                layer(whole),
            ],
            "crops of several layers",
        );
        assert_eq!(
            two,
            check(&mut gl, &[Layer { crop: Some(rect(10, 6, 14, 16)), ..layer(whole) }], "where they meet"),
            "only where all of them meet"
        );
        // its trim: each side as much as the layer that trims it most
        check(&mut gl, &[Layer { trim: trim(2, 4, 6, 8), ..layer(whole) }], "a trim");
        let trims = check(
            &mut gl,
            &[Layer { trim: trim(2, 9, 0, 3), ..layer(whole) }, Layer { trim: trim(7, 1, 5, 0), ..layer(place(30, 50)) }],
            "trims of several layers",
        );
        assert_eq!(trims, check(&mut gl, &[Layer { trim: trim(7, 9, 5, 3), ..layer(whole) }], "the most of each side"));
        // a crop with a trim, against another crop
        check(
            &mut gl,
            &[
                Layer { crop: Some(rect(2, 2, 26, 26)), trim: trim(3, 0, 0, 5), ..layer(whole) },
                Layer { crop: Some(rect(0, 8, 32, 20)), ..layer(whole) },
            ],
            "a trimmed crop and a crop",
        );
        // an area of the monitor: its part, then the layer's crop inside it
        let area = Source::Area { connector: "DP-1".into(), x: 4, y: 4, width: 24, height: 20 };
        let iso =
            IsoSource::of(&area, &[&Layer { crop: Some(rect(2, 2, 30, 30)), ..Layer::plain(area.clone(), whole) }], &[Format::Landscape], CANVAS)
                .unwrap();
        assert_eq!(iso.shown(S, S), Some(rect(6, 6, 22, 18)), "the area's part, cut by the layer's crop");
        // its shape: a rounded rectangle, an ellipse, a fade; one layer, and several of different sizes (as cut on a
        // bigger, a smaller, a stretched place), each of them hiding most somewhere
        let masked = |m: Mask, p: Place| Layer { mask: Some(m), ..layer(p) };
        for (m, n) in [
            (Mask::Rect { radius: 12.0, feather: 3.0 }, Mask::Rect { radius: 4.0, feather: 9.0 }),
            (Mask::Ellipse { feather: 2.0 }, Mask::Ellipse { feather: 10.0 }),
            (Mask::Gradient { angle: 0.0, feather: 20.0 }, Mask::Gradient { angle: 0.0, feather: 6.0 }),
            (Mask::Gradient { angle: 90.0, feather: 0.0 }, Mask::Gradient { angle: 90.0, feather: 30.0 }),
        ] {
            check(&mut gl, &[masked(m, whole)], &format!("{m:?}"));
            check(&mut gl, &[masked(m, place(30, 30)), masked(n, place(90, 40)), layer(whole)], &format!("{m:?} and {n:?}"));
            // the same part cut by the same shape, or whole: drawn alone as cut
            let crop = Some(rect(3, 5, 22, 18));
            check(
                &mut gl,
                &[Layer { crop, ..masked(m, place(44, 20)) }, Layer { crop, ..masked(n, place(20, 40)) }, Layer { crop, ..layer(whole) }],
                &format!("{m:?} and {n:?} of one part"),
            );
        }
        // its background blurred (here no person is found: all of it is background), as much as the most blurred one:
        // a 256×256 frame of 8-pixel squares, black and white, whose squares a blur turns grey (the more, the stronger)
        const Q: u32 = 256;
        let squares: Vec<u8> = (0..Q * Q).flat_map(|i| if (i % Q / 8 + i / Q / 8).is_multiple_of(2) { [255; 4] } else { [0, 0, 0, 255] }).collect();
        let squares = gl.picture_texture(Q, Q, &squares).unwrap();
        let checked = vec![(0, Some(Buf { tex: squares, width: Q, height: Q }), None)];
        let blurred = |strength: f32, p: Place| Layer { background_blur: Some(BackgroundBlur { on: true, strength }), ..layer(p) };
        // (how far it is from black or white on the whole: 0 sharp, more the more it is blurred)
        let grey =
            |c: &[[u8; 3]]| c.iter().skip((62 * CANVAS.0) as usize).take(CANVAS.0 as usize).map(|p| u32::from(p[0].min(255 - p[0]))).sum::<u32>();
        let sharp = draw_alone(&mut gl, &alone_of(&[layer(whole)]).unwrap(), &checked);
        let soft = draw_alone(&mut gl, &alone_of(&[blurred(0.2, whole)]).unwrap(), &checked);
        let strong = draw_alone(&mut gl, &alone_of(&[blurred(0.9, whole)]).unwrap(), &checked);
        assert!(
            grey(&sharp) < grey(&soft) && grey(&soft) < grey(&strong),
            "blurred, as strongly as asked: {} {} {}",
            grey(&sharp),
            grey(&soft),
            grey(&strong)
        );
        let both = alone_of(&[blurred(0.2, whole), layer(whole), blurred(0.9, place(20, 20))]).unwrap();
        assert_eq!(both.blur, Some(0.9));
        assert!(draw_alone(&mut gl, &both, &checked) == strong, "as blurred as the most blurred layer");
        // with the person found (the left half): the right half blurred, the person sharp
        let person = gl.create_mask_texture(SAMPLE_W, SAMPLE_H);
        let half: Vec<u8> = (0..SAMPLE_W * SAMPLE_H).map(|i| if i % SAMPLE_W < SAMPLE_W / 2 { 255 } else { 0 }).collect();
        gl.upload_mask(person, SAMPLE_W, SAMPLE_H, &half).unwrap();
        let with_person = draw_alone(&mut gl, &both, &[(0, Some(Buf { tex: squares, width: Q, height: Q }), Some(person))]);
        let near = |a: &[[u8; 3]], b: &[[u8; 3]], x: u32, y: u32| {
            let k = (y * CANVAS.0 + x) as usize;
            a[k].iter().zip(&b[k]).all(|(p, q)| p.abs_diff(*q) <= 3)
        };
        assert!(near(&with_person, &sharp, 52, 62) && !near(&with_person, &strong, 52, 62), "the person sharp");
        assert!(near(&with_person, &strong, 110, 62) && !near(&with_person, &sharp, 110, 62), "the background blurred");
        // refused, with why: no part shown by all; a shape in a part another layer shows differently; two shapes
        let no_part = "no part of it is shown by every layer that shows it";
        let shapes = "its layers cut it to different shapes, or to a shape in a part of it another layer shows differently: drawn alone, no one shape hides what each hides";
        let ellipse = Mask::Ellipse { feather: 0.0 };
        for (layers, why) in [
            (vec![Layer { crop: Some(rect(0, 0, 10, 10)), ..layer(whole) }, Layer { crop: Some(rect(12, 0, 10, 10)), ..layer(whole) }], no_part),
            (
                vec![Layer { crop: Some(rect(0, 0, 10, 10)), ..masked(ellipse, whole) }, Layer { crop: Some(rect(4, 0, 10, 10)), ..layer(whole) }],
                shapes,
            ),
            (vec![masked(ellipse, whole), Layer { trim: trim(1, 0, 0, 0), ..layer(whole) }], shapes),
            (vec![masked(ellipse, whole), masked(Mask::Rect { radius: 3.0, feather: 0.0 }, whole)], shapes),
            (vec![masked(Mask::Gradient { angle: 0.0, feather: 0.0 }, whole), masked(Mask::Gradient { angle: 90.0, feather: 0.0 }, whole)], shapes),
            // (a slanted fade over a stretched place goes another way over the frame)
            (
                vec![
                    masked(Mask::Gradient { angle: 45.0, feather: 0.0 }, whole),
                    masked(Mask::Gradient { angle: 45.0, feather: 0.0 }, place(90, 30)),
                ],
                shapes,
            ),
        ] {
            assert_eq!(alone_of(&layers).map(|_| ()), Err(why), "{layers:?}");
        }
        gl.delete_texture(person);
        gl.delete_texture(squares);
    }

    /// On the GPU (skipped where there is none), with no screen at all: two pictures read from their files and composed,
    /// the half-transparent one over the opaque one, then a scene without the second (its texture let go), and a bad
    /// file refused with its reason.
    #[test]
    fn pictures_are_read_once_and_composed_with_their_transparency() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-pictures", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, w: u32, h: u32, rgba: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(w, h, rgba)).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let red = write("red.kci", 4, 4, &[255, 0, 0, 255].repeat(16));
        // the left half blue at half alpha, the right half transparent
        let tag: Vec<u8> = (0..16).flat_map(|i| if i % 4 < 2 { [0, 0, 255, 128] } else { [0, 255, 0, 0] }).collect();
        let tag = write("tag.kci", 4, 4, &tag);
        let whole = Rect { x: 0, y: 0, width: 64, height: 32 };
        let picture = |p: &std::path::Path| Layer::plain(Source::Image { path: p.to_path_buf() }, whole);
        let both = Scene { width: 64, height: 32, layers: vec![picture(&red), picture(&tag)] };
        let out: Arc<Mutex<Vec<u8>>> = Arc::default();
        let o2 = out.clone();
        let mut capture = match SceneCapture::start(both, None, Approved::default(), 0, 60, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBack { gl, buf: Vec::new(), out: o2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let px = |buf: &[u8], x: usize, y: usize| {
            let i = (y * 64 + x) * 4;
            (buf[i], buf[i + 1], buf[i + 2])
        };
        let canvas = canvas_after(&capture, &out, 0);
        assert_eq!(canvas.len(), 64 * 32 * 4, "a canvas came");
        let (b, g, r) = px(&canvas, 8, 16);
        assert!(b.abs_diff(128) <= 2 && g == 0 && r.abs_diff(127) <= 2, "blue at half over red: ({b}, {g}, {r})");
        assert_eq!(px(&canvas, 56, 16), (0, 0, 255), "the transparent half shows the red under it");
        assert_eq!(capture.slots.len(), 2, "one feed per picture");
        // a scene of the red one alone: the tag's feed stops and its texture goes
        capture.switch(&Scene { width: 64, height: 32, layers: vec![picture(&red)] }, Transition::Cut).unwrap();
        capture.prune();
        assert!(capture.slots[1].feed.is_none(), "the tag is let go");
        let since = capture.frames.load(Ordering::Relaxed);
        let canvas = canvas_after(&capture, &out, since);
        assert_eq!(px(&canvas, 8, 16), (0, 0, 255), "only the red one now");
        assert!(lock(&capture.retired).textures.is_empty(), "the tag's texture was deleted");
        assert!(lock(&lock(&capture.shared)[1]).bufs.iter().all(Option::is_none), "nothing of it held");
        // the red one was not read again: its feed is the same
        assert_eq!(capture.slots.len(), 2);
        // a bad file: refused with its reason, the scene on the air stays
        let bad = write("bad.kci", 4, 4, &[0; 8]);
        let e = capture.switch(&Scene { width: 64, height: 32, layers: vec![picture(&bad)] }, Transition::Cut).unwrap_err();
        assert_eq!(e, trf("The picture {name} is not as long as its size says", &[("name", "bad.kci".into())]));
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A canvas read back: its width, height and BGRA pixels.
    type Canvas = (u32, u32, Vec<u8>);

    /// The compositor's side of a test of several formats: every canvas of a tick read back into memory, each its own.
    struct ReadBackAll {
        gl: GlContext,
        out: Arc<Mutex<Vec<Canvas>>>,
        ticks: Arc<AtomicU64>,
    }

    impl VideoSink for ReadBackAll {
        fn format(&mut self, _f: &StreamFormat) {}
        fn frame(&mut self, _frame: &VideoFrame, _received_ns: u64) -> Option<u64> {
            None
        }
    }

    impl SceneSink for ReadBackAll {
        fn gl(&mut self) -> Option<&mut GlContext> {
            Some(&mut self.gl)
        }

        fn canvases(&mut self, canvases: &[TextureFrame], _now_ns: u64) {
            let mut all = lock(&self.out);
            all.resize_with(canvases.len(), || (0, 0, Vec::new()));
            for (c, o) in canvases.iter().zip(all.iter_mut()) {
                self.gl.read_bgra(c.id, c.width, c.height, &mut o.2);
                (o.0, o.1) = (c.width, c.height);
            }
            self.ticks.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// On the GPU (skipped where there is none), with no screen at all: one recording's three formats drawn every tick
    /// from the same pictures, each layer where its format puts it (its own place, or the 16:9 canvas fitted), and a
    /// switch seen in all three at once.
    #[test]
    fn each_format_is_drawn_from_the_same_frames_with_its_own_layout() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-formats", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let (red, blue) = (write("red.kci", [255, 0, 0, 255]), write("blue.kci", [0, 0, 255, 255]));
        let r = |x, y, w, h| Rect { x, y, width: w, height: h };
        let red_layer = Layer::plain(Source::Image { path: red.clone() }, r(0, 0, 64, 32));
        // the blue one: the right half in 16:9, the top of the 9:16 of its own, fitted in 1:1
        let blue_layer = Layer {
            places: FormatPlaces { vertical: Some(r(0, 0, 1080, 400).into()), square: None },
            ..Layer::plain(Source::Image { path: blue.clone() }, r(32, 0, 32, 32))
        };
        let both = Scene { width: 64, height: 32, layers: vec![red_layer.clone(), blue_layer] };
        let out: Arc<Mutex<Vec<Canvas>>> = Arc::default();
        let ticks = Arc::new(AtomicU64::new(0));
        let (o2, t2) = (out.clone(), ticks.clone());
        let all = Format::Landscape.bit() | Format::Vertical.bit() | Format::Square.bit();
        let mut capture = match SceneCapture::start_formats(both, all, None, Approved::default(), 0, 30, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBackAll { gl, out: o2, ticks: t2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let after = |since: u64| {
            let t = std::time::Instant::now();
            while ticks.load(Ordering::Relaxed) < since + 2 && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            lock(&out).clone()
        };
        // (blue, red) at a point of a canvas
        let px = |c: &Canvas, x: u32, y: u32| {
            let i = ((y * c.0 + x) * 4) as usize;
            (c.2[i], c.2[i + 2])
        };
        let canvases = after(0);
        assert_eq!(canvases.iter().map(|c| (c.0, c.1)).collect::<Vec<_>>(), [(64, 32), (1080, 1920), (1080, 1080)], "a canvas per format");
        let (wide, tall, square) = (&canvases[0], &canvases[1], &canvases[2]);
        assert_eq!((px(wide, 8, 16), px(wide, 48, 16)), ((0, 255), (255, 0)), "16:9: red left, blue right");
        assert_eq!(px(tall, 540, 200), (255, 0), "9:16: blue at the top, its own place");
        assert_eq!(px(tall, 200, 900), (0, 255), "9:16: the red fitted in the middle band");
        assert_eq!(px(tall, 540, 1700), (0, 0), "9:16: nothing under the band");
        assert_eq!((px(square, 270, 540), px(square, 810, 540)), ((0, 255), (255, 0)), "1:1: the 16:9 fitted");
        assert_eq!(px(square, 540, 100), (0, 0), "1:1: nothing over the band");
        // a switch shows in every format at once
        capture.switch(&Scene { width: 64, height: 32, layers: vec![red_layer] }, Transition::Cut).unwrap();
        let canvases = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&canvases[0], 48, 16), (0, 255));
        assert_eq!(px(&canvases[1], 540, 200), (0, 0), "9:16: the blue one is gone with the switch");
        assert_eq!(px(&canvases[2], 810, 540), (0, 255), "1:1: the red one fitted alone");
        assert_eq!(capture.slots.len(), 2, "each picture read once, whatever the formats");
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On the GPU (skipped where there is none), with no screen at all: each source alone (its ISO file) is drawn every
    /// tick after the formats, from the same frames, whether a scene on the air shows it or only a kept one does, the
    /// whole of it fitted (never as a layer places it); the formats are drawn as without them, and every source is read
    /// once.
    #[test]
    fn each_source_alone_is_drawn_every_tick_on_the_air_or_not() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-alone", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let (red, blue) = (write("red.kci", [255, 0, 0, 255]), write("blue.kci", [0, 0, 255, 255]));
        let r = |x, y, w, h| Rect { x, y, width: w, height: h };
        // the red one on the air, in the left half; the blue one only in a scene it may switch to
        let on_air = Scene { width: 64, height: 32, layers: vec![Layer::plain(Source::Image { path: red.clone() }, r(0, 0, 32, 32))] };
        let kept = Scene { width: 64, height: 32, layers: vec![Layer::plain(Source::Image { path: blue.clone() }, r(0, 0, 8, 8))] };
        let alone = |p: &std::path::Path| IsoSource::whole(Source::Image { path: p.to_path_buf() }, false);
        let out: Arc<Mutex<Vec<Canvas>>> = Arc::default();
        let ticks = Arc::new(AtomicU64::new(0));
        let (o2, t2) = (out.clone(), ticks.clone());
        let formats = Format::Landscape.bit() | Format::Vertical.bit();
        let isos = vec![alone(&blue), alone(&red)];
        let mut capture =
            match SceneCapture::start_outputs(on_air, formats, isos, None, Approved::default(), 0, 30, LostSources::default(), move |gl| {
                Ok(Box::new(ReadBackAll { gl, out: o2, ticks: t2 }) as Box<dyn SceneSink>)
            }) {
                Ok(c) => c,
                Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                    eprintln!("no GPU here ({e}): skipped");
                    return;
                }
                Err(e) => panic!("{e}"),
            };
        capture.keep([&kept]);
        let since = ticks.load(Ordering::Relaxed);
        let t = std::time::Instant::now();
        while ticks.load(Ordering::Relaxed) < since + 3 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let canvases = lock(&out).clone();
        // (red, blue) at a point of a canvas
        let px = |c: &Canvas, x: u32, y: u32| {
            let i = ((y * c.0 + x) * 4) as usize;
            (c.2[i + 2], c.2[i])
        };
        assert_eq!(canvases.iter().map(|c| (c.0, c.1)).collect::<Vec<_>>(), [(64, 32), (1080, 1920), (64, 32), (64, 32)], "formats, then each alone");
        assert_eq!((px(&canvases[0], 8, 16), px(&canvases[0], 48, 16)), ((255, 0), (0, 0)), "16:9: the scene as it is");
        let (blue_alone, red_alone) = (&canvases[2], &canvases[3]);
        assert_eq!((px(blue_alone, 32, 16), px(blue_alone, 4, 16)), ((0, 255), (0, 0)), "the kept scene's source alone, fitted");
        assert_eq!((px(red_alone, 20, 2), px(red_alone, 44, 30), px(red_alone, 60, 16)), ((255, 0), (255, 0), (0, 0)), "the whole of it");
        assert_eq!(capture.slots.len(), 2, "each source read once");
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// At most [`MAX_LAYERS`] drawn in each format: a layer drawn in one format only (the captions' picture of that
    /// format) counts there alone.
    #[test]
    fn a_layer_of_some_formats_counts_in_those_only() {
        let all = |n: usize| (0..n).map(|i| layer(i as u32, 0, 10, 10)).collect::<Vec<_>>();
        let only = |f: Format| Layer { formats: vec![f], ..layer(0, 0, 10, 10) };
        let scene = |layers| Scene { width: 1280, height: 720, layers };
        let mut seven_and_captions = all(7);
        seven_and_captions.extend(Format::ALL.map(only));
        assert_eq!(scene(seven_and_captions.clone()).check(), Ok(()), "8 in each format, 10 in all");
        seven_and_captions.push(only(Format::Vertical));
        assert!(scene(seven_and_captions).check().is_err(), "9 in 9:16");
        assert!(scene(all(9)).check().is_err());
        assert!(scene(Vec::new()).check().is_err());
        // as the app sends it, and back
        let v: Layer = serde_json::from_value(serde_json::json!({
            "source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 10, "height": 10}, "formats": ["9:16"]
        }))
        .unwrap();
        assert!(v.shows_in(Format::Vertical) && !v.shows_in(Format::Landscape) && !v.shows_in(Format::Square));
        assert!(layer(0, 0, 1, 1).shows_in(Format::Square), "no formats: every one");
        assert!(serde_json::to_value(layer(0, 0, 1, 1)).unwrap().get("formats").is_none(), "the JSON of before");
    }

    /// On the GPU (skipped where there is none): a picture of one format is drawn in that format alone; a picture shown
    /// changes in place when the app draws it again (the same texture when the size is the same, a new one otherwise),
    /// only a picture shown can change, and a bad file is refused with its reason, the picture shown staying.
    #[test]
    fn a_picture_shown_changes_in_place_and_shows_in_its_formats_only() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-refresh", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, w: u32, rgba: [u8; 4]| {
            let p = dir.join(name);
            let tmp = dir.join("tmp.kci");
            std::fs::write(&tmp, cast_core::picture::encode(w, 4, &rgba.repeat(w as usize * 4))).unwrap();
            std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            std::fs::rename(&tmp, &p).unwrap();
            p
        };
        let (wide_pic, tall_pic) = (write("wide.kci", 4, [255, 0, 0, 255]), write("tall.kci", 4, [0, 0, 255, 255]));
        let whole = Rect { x: 0, y: 0, width: 64, height: 32 };
        let wide = Layer { formats: vec![Format::Landscape], ..Layer::plain(Source::Image { path: wide_pic.clone() }, whole) };
        let tall = Layer {
            formats: vec![Format::Vertical],
            places: FormatPlaces { vertical: Some(Rect { x: 0, y: 0, width: 1080, height: 1920 }.into()), square: None },
            ..Layer::plain(Source::Image { path: tall_pic.clone() }, whole)
        };
        let out: Arc<Mutex<Vec<Canvas>>> = Arc::default();
        let ticks = Arc::new(AtomicU64::new(0));
        let (o2, t2) = (out.clone(), ticks.clone());
        let formats = Format::Landscape.bit() | Format::Vertical.bit() | Format::Square.bit();
        let scene = Scene { width: 64, height: 32, layers: vec![wide, tall] };
        let mut capture = match SceneCapture::start_formats(scene, formats, None, Approved::default(), 0, 30, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBackAll { gl, out: o2, ticks: t2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let after = |since: u64| {
            let t = std::time::Instant::now();
            while ticks.load(Ordering::Relaxed) < since + 2 && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            lock(&out).clone()
        };
        // (blue, green, red) at a point of a canvas
        let px = |c: &Canvas, x: u32, y: u32| {
            let i = ((y * c.0 + x) * 4) as usize;
            (c.2[i], c.2[i + 1], c.2[i + 2])
        };
        let c = after(0);
        assert_eq!(px(&c[0], 32, 16), (0, 0, 255), "16:9: its own picture");
        assert_eq!(px(&c[1], 540, 960), (255, 0, 0), "9:16: its own picture, the 16:9 one not drawn there");
        assert_eq!(px(&c[2], 540, 540), (0, 0, 0), "1:1: neither");
        let tex = || lock(&lock(&capture.shared)[0]).bufs[0].map(|b| b.tex);
        let first = tex();
        // the app draws it again (green, the same size): the next canvas shows it, from the same texture
        write("wide.kci", 4, [0, 255, 0, 255]);
        assert_eq!(capture.refresh_picture(&wide_pic), Ok(1));
        let c = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&c[0], 32, 16), (0, 255, 0), "16:9: the new pixels");
        assert_eq!(px(&c[1], 540, 960), (255, 0, 0), "9:16: unchanged");
        assert_eq!(tex(), first, "written into the same texture");
        // its place cleared: nothing there from the next canvas, until it is shown again
        capture.read_picture(&wide_pic).unwrap().unwrap().places[0].clear();
        let c = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&c[0], 32, 16), (0, 0, 0), "16:9: clear");
        assert_eq!(capture.refresh_picture(&wide_pic), Ok(1));
        let c = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&c[0], 32, 16), (0, 255, 0), "16:9: shown again");
        // another size: a texture of that size
        write("wide.kci", 8, [255, 255, 0, 255]);
        assert_eq!(capture.refresh_picture(&wide_pic), Ok(1));
        let c = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&c[0], 32, 16), (0, 255, 255), "16:9: yellow");
        assert_eq!(lock(&lock(&capture.shared)[0]).bufs[0].map(|b| b.width), Some(8));
        // a picture no layer shows: nothing changes; a bad file: refused, the picture shown stays
        assert_eq!(capture.refresh_picture(&dir.join("other.kci")), Ok(0));
        std::fs::write(&wide_pic, b"KCI1").unwrap();
        assert!(capture.refresh_picture(&wide_pic).is_err());
        let c = after(ticks.load(Ordering::Relaxed));
        assert_eq!(px(&c[0], 32, 16), (0, 255, 255), "the picture shown stays");
        // a picture let go (no scene shows it any more) does not change either
        let wide_again = write("wide.kci", 4, [0, 255, 0, 255]);
        capture.switch(&Scene { width: 64, height: 32, layers: vec![layer_of(&tall_pic)] }, Transition::Cut).unwrap();
        capture.prune();
        assert_eq!(capture.refresh_picture(&wide_again), Ok(0));
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The compositor's side of a test of the captions burned in: every canvas read back, and each change of where the
    /// captions' words are, with the tick it came in.
    /// Each change of where the captions' words are: the format, its canvas, the boxes, the tick it came in.
    type Noted = Arc<Mutex<Vec<(Format, (u32, u32), Vec<cast_core::burned::Boxed>, u64)>>>;

    struct Noting {
        all: ReadBackAll,
        burned: Noted,
    }

    impl VideoSink for Noting {
        fn format(&mut self, _f: &StreamFormat) {}
        fn frame(&mut self, _frame: &VideoFrame, _received_ns: u64) -> Option<u64> {
            None
        }
    }

    impl SceneSink for Noting {
        fn gl(&mut self) -> Option<&mut GlContext> {
            Some(&mut self.all.gl)
        }

        fn canvases(&mut self, canvases: &[TextureFrame], now_ns: u64) {
            self.all.canvases(canvases, now_ns);
        }

        fn burned(&mut self, format: Format, canvas: (u32, u32), boxes: &[cast_core::burned::Boxed], now_ns: u64) {
            lock(&self.burned).push((format, canvas, boxes.to_vec(), now_ns));
        }
    }

    /// On the GPU (skipped where there is none): where the captions' words are drawn in each format's canvas is said at
    /// each change, the box of exactly the pixels they cover there (read back from the canvas), from the very canvas that
    /// shows them; their place cleared, that nothing is there.
    #[test]
    fn the_captions_words_are_told_where_each_canvas_shows_them() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-burned", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // a 64 × 16 captions picture, its words white from (8, 4) to (40, 12)
        let write = |name: &str, words: bool| {
            let (p, tmp) = (dir.join(name), dir.join("tmp.kci"));
            let mut rgba = vec![0u8; 64 * 16 * 4];
            for y in 4..12 {
                for x in 8..40 {
                    rgba[(y * 64 + x) * 4..(y * 64 + x) * 4 + 4].copy_from_slice(&[255, 255, 255, if words { 255 } else { 0 }]);
                }
            }
            let spoken = words.then_some(cast_core::clock::Spoken { from_ns: 1, to_ns: 2 });
            let mut bytes = cast_core::picture::captions_header(64, 16, spoken);
            bytes.extend_from_slice(&rgba);
            std::fs::write(&tmp, bytes).unwrap();
            std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            std::fs::rename(&tmp, &p).unwrap();
            p
        };
        let (wide_pic, tall_pic) = (write("wide.kcc", false), write("tall.kcc", false));
        // the 16:9 one across the canvas's lower half, the 9:16 one in its own place, 15 times as big
        let wide = Layer {
            formats: vec![Format::Landscape],
            ..Layer::plain(Source::Image { path: wide_pic.clone() }, Rect { x: 0, y: 16, width: 64, height: 16 })
        };
        let tall = Layer {
            formats: vec![Format::Vertical],
            places: FormatPlaces { vertical: Some(Rect { x: 60, y: 1500, width: 960, height: 240 }.into()), square: None },
            ..Layer::plain(Source::Image { path: tall_pic.clone() }, Rect { x: 0, y: 0, width: 64, height: 32 })
        };
        let out: Arc<Mutex<Vec<Canvas>>> = Arc::default();
        let ticks = Arc::new(AtomicU64::new(0));
        let burned: Noted = Arc::default();
        let (o2, t2, b2) = (out.clone(), ticks.clone(), burned.clone());
        let formats = Format::Landscape.bit() | Format::Vertical.bit();
        let scene = Scene { width: 64, height: 32, layers: vec![wide, tall] };
        let mut capture = match SceneCapture::start_formats(scene, formats, None, Approved::default(), 0, 30, LostSources::default(), move |gl| {
            Ok(Box::new(Noting { all: ReadBackAll { gl, out: o2, ticks: t2 }, burned: b2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        capture.set_speech(Speech::Here);
        let after = |since: u64| {
            let t = std::time::Instant::now();
            while ticks.load(Ordering::Relaxed) < since + 2 && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(10));
            }
            lock(&out).clone()
        };
        after(0);
        assert!(lock(&burned).is_empty(), "no words yet: nothing to say");
        // the words in both
        write("wide.kcc", true);
        write("tall.kcc", true);
        assert_eq!(capture.refresh_picture(&wide_pic), Ok(1));
        assert_eq!(capture.refresh_picture(&tall_pic), Ok(1));
        let c = after(ticks.load(Ordering::Relaxed));
        let told: Vec<_> = lock(&burned).iter().map(|(f, size, b, _)| (*f, *size, b.clone())).collect();
        assert_eq!(told, [(Format::Landscape, (64, 32), vec![[8, 20, 32, 8]]), (Format::Vertical, (1080, 1920), vec![[180, 1560, 480, 120]])]);
        // exactly the pixels the words cover on the canvases
        let lit = |c: &Canvas| {
            let on: Vec<(u32, u32)> =
                (0..c.1).flat_map(|y| (0..c.0).map(move |x| (x, y))).filter(|&(x, y)| c.2[((y * c.0 + x) * 4) as usize] > 128).collect();
            let (x0, y0) = (on.iter().map(|p| p.0).min().unwrap(), on.iter().map(|p| p.1).min().unwrap());
            let (x1, y1) = (on.iter().map(|p| p.0).max().unwrap(), on.iter().map(|p| p.1).max().unwrap());
            [x0 as i32, y0 as i32, (x1 + 1 - x0) as i32, (y1 + 1 - y0) as i32]
        };
        assert_eq!(lit(&c[0]), [8, 20, 32, 8]);
        assert_eq!(lit(&c[1]), [180, 1560, 480, 120]);
        // a tick with no change says nothing again; the 16:9 one cleared: nothing there from then on
        let n = lock(&burned).len();
        after(ticks.load(Ordering::Relaxed));
        assert_eq!(lock(&burned).len(), n);
        capture.read_picture(&wide_pic).unwrap().unwrap().places[0].clear();
        after(ticks.load(Ordering::Relaxed));
        let last = lock(&burned).last().cloned().unwrap();
        assert_eq!((last.0, last.2), (Format::Landscape, vec![]));
        assert_eq!(lock(&burned).len(), n + 1, "the 9:16 one did not change");
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a caption drawn again costs the engine (on the GPU): reading the 1600 × 180 picture again (`scene.picture`'s
    /// work) and the time until a canvas shows it (the upload into the same texture, before the next canvas).
    /// `cargo test --release -p cast-engine --lib -- --ignored --nocapture picture_refresh_cost`
    #[test]
    #[ignore = "a measure, not a check"]
    fn picture_refresh_cost() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-cost", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (1600u32, 180u32);
        let p = dir.join("legenda.kci");
        let write = |v: u8| {
            let tmp = dir.join("tmp.kci");
            std::fs::write(&tmp, cast_core::picture::encode(w, h, &[v, v, v, 255].repeat((w * h) as usize))).unwrap();
            std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            std::fs::rename(&tmp, &p).unwrap();
        };
        write(0);
        let out: Arc<Mutex<Vec<u8>>> = Arc::default();
        let o2 = out.clone();
        let scene = Scene {
            width: 1920,
            height: 1080,
            layers: vec![Layer::plain(Source::Image { path: p.clone() }, Rect { x: 160, y: 836, width: w, height: h })],
        };
        let mut capture = match SceneCapture::start(scene, None, Approved::default(), 0, 60, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBack { gl, buf: Vec::new(), out: o2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
        };
        canvas_after(&capture, &out, 0);
        let at = |buf: &[u8]| buf.get(((900 * 1920 + 960) * 4) as usize).copied();
        let (mut read, mut shown) = (Vec::new(), Vec::new());
        for k in 1..=20u8 {
            let v = k * 10;
            write(v);
            let t = std::time::Instant::now();
            assert_eq!(capture.refresh_picture(&p), Ok(1));
            read.push(t.elapsed().as_secs_f64() * 1000.0);
            while at(&lock(&out)) != Some(v) && t.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_micros(200));
            }
            shown.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        read.sort_by(f64::total_cmp);
        shown.sort_by(f64::total_cmp);
        eprintln!(
            "1600 × 180 picture: read again {:.2} ms (median, worst {:.2}); on a canvas {:.1} ms after (median, worst {:.1}; one canvas every 16.7 ms)",
            read[10], read[19], shown[10], shown[19]
        );
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn layer_of(p: &std::path::Path) -> Layer {
        Layer::plain(Source::Image { path: p.to_path_buf() }, Rect { x: 0, y: 0, width: 64, height: 32 })
    }

    /// On the GPU (skipped where there is none): a layer whose capture ends on its own stops being drawn while the
    /// recording goes on, and a switch to a scene that shows its source captures it anew (it leaves the list). A
    /// picture stands for the capture here (no screen in a test); its loss is the one a capture reports.
    #[test]
    fn a_lost_layer_is_not_drawn_and_a_switch_captures_it_anew() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-lost", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let (red, blue) = (write("red.kci", [255, 0, 0, 255]), write("blue.kci", [0, 0, 255, 255]));
        let picture = |p: &std::path::Path, r: Rect| Layer::plain(Source::Image { path: p.to_path_buf() }, r);
        let (whole, right) = (Rect { x: 0, y: 0, width: 64, height: 32 }, Rect { x: 32, y: 0, width: 32, height: 32 });
        let scene = Scene { width: 64, height: 32, layers: vec![picture(&red, whole), picture(&blue, right)] };
        let out: Arc<Mutex<Vec<u8>>> = Arc::default();
        let o2 = out.clone();
        let lost = LostSources::default();
        let mut capture = match SceneCapture::start(scene.clone(), None, Approved::default(), 0, 60, lost.clone(), move |gl| {
            Ok(Box::new(ReadBack { gl, buf: Vec::new(), out: o2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let px = |buf: &[u8], x: usize| (buf[(16 * 64 + x) * 4], buf[(16 * 64 + x) * 4 + 2]);
        let canvas = canvas_after(&capture, &out, 0);
        assert_eq!(px(&canvas, 48), (255, 0), "blue on the right");
        // the blue one's capture ends on its own: the recording goes on, the red one shows where it was
        let blue_source = Source::Image { path: blue.clone() };
        let sh = lock(&capture.shared)[1].clone();
        lose_layer(&sh, &lost, &blue_source, "the stream was disconnected");
        let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        assert_eq!(px(&canvas, 48), (0, 255), "nothing of the lost layer");
        assert_eq!(lost.now().len(), 1);
        // back (here: the file is there): relinked in its place without a switch, out of the list
        let r = capture.relink();
        assert_eq!(r, vec![Relinked { source: blue_source.clone(), back: true, error: None, needs_approval: false }]);
        assert!(lost.now().is_empty());
        let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        assert_eq!(px(&canvas, 48), (255, 0), "blue again, in its place");
        assert_eq!(capture.slots.len(), 2);
        assert!(capture.relink().is_empty(), "nothing lost: nothing to do");
        // lost again; captured anew but no picture comes (a stream that does not start): let go again, still lost,
        // and not tried again by itself before its wait is over (the person's Relink tries at once)
        lose_layer(&sh, &lost, &blue_source, "the stream was disconnected");
        let r = capture.relink_begin(false);
        lock(&sh).frames = 0;
        let r = capture.relink_end(r);
        assert_eq!(r.len(), 1);
        assert!(!r[0].back && r[0].error.as_deref() == Some(tr("It is listed again but sent no picture")), "{r:?}");
        assert!(capture.slot_lost(1) && capture.slots[1].feed.is_none(), "let go again");
        assert_eq!(lost.now().len(), 1, "still lost");
        assert_eq!(capture.slots[1].failures, 1);
        assert!(capture.relink_begin(false).tried.is_empty(), "waits before it tries by itself again");
        let r = capture.relink_begin(true);
        assert_eq!(r.tried.len(), 1, "the person's Relink tries at once");
        lock(&sh).frames = 0;
        capture.relink_end(r);
        assert_eq!(capture.slots[1].failures, 2, "a longer wait each time");
        canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        // a switch to a scene that shows it: captured anew in its slot (the dead one let go, its texture with it),
        // drawn again, no longer lost
        capture.switch(&scene, Transition::Cut).unwrap();
        assert_eq!(capture.slots.len(), 2, "captured anew in the same slot");
        assert!(capture.slots[1].feed.is_some());
        let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        assert!(lock(&capture.retired).textures.is_empty(), "the dead capture's texture was deleted");
        assert_eq!(held(&capture)[1].len(), 1, "one texture of its own again");
        assert_eq!(px(&canvas, 48), (255, 0), "blue again");
        assert!(lost.now().is_empty(), "captured again: no longer lost");
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every texture held in the slots now (by slot).
    fn held(capture: &SceneCapture) -> Vec<Vec<u32>> {
        lock(&capture.shared).iter().map(|sh| lock(sh).bufs.iter().flatten().map(|b| b.tex).collect()).collect()
    }

    /// On the GPU (skipped where there is none): the critic's ping-pong (switch 1 → 0 again and again while recording)
    /// restarted every capture of the scene coming back and never freed their textures. The scenes a recording may
    /// switch to are kept: their sources are captured once, at the start, and every switch draws from the same
    /// captures (the same slots, the same textures: nothing restarted, nothing allocated, nothing to delete), with
    /// cuts and with transitions. Pictures stand for the captures here (no screen in a test).
    #[test]
    fn switching_between_kept_scenes_restarts_nothing_and_holds_the_same_textures() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-kept", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let (red, yellow, blue) = (write("red.kci", [255, 0, 0, 255]), write("yellow.kci", [255, 255, 0, 255]), write("blue.kci", [0, 0, 255, 255]));
        let picture = |p: &std::path::Path, r: Rect| Layer::plain(Source::Image { path: p.to_path_buf() }, r);
        let (whole, tag) = (Rect { x: 0, y: 0, width: 64, height: 32 }, Rect { x: 0, y: 0, width: 16, height: 16 });
        let s0 = Scene { width: 64, height: 32, layers: vec![picture(&red, whole), picture(&yellow, tag)] };
        let s1 = Scene { width: 64, height: 32, layers: vec![picture(&blue, whole)] };
        let out: Arc<Mutex<Vec<u8>>> = Arc::default();
        let o2 = out.clone();
        let mut capture = match SceneCapture::start(s0.clone(), None, Approved::default(), 0, 60, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBack { gl, buf: Vec::new(), out: o2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        capture.keep([&s0, &s1]);
        assert_eq!(capture.slots.len(), 3, "the off-air scene's source captured at the start too");
        let px = |buf: &[u8], x: usize, y: usize| (buf[(y * 64 + x) * 4], buf[(y * 64 + x) * 4 + 1], buf[(y * 64 + x) * 4 + 2]);
        // every source drawn once, so every slot holds its texture
        capture.switch(&s1, Transition::Cut).unwrap();
        canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        capture.switch(&s0, Transition::Cut).unwrap();
        canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        let first = held(&capture);
        assert!(first.iter().all(|t| t.len() == 1), "{first:?}");
        for round in 0..10 {
            let fade = if round % 2 == 0 { Transition::Cut } else { Transition::Fade { ms: 50 } };
            capture.switch(&s1, fade).unwrap();
            let t = std::time::Instant::now();
            while lock(&capture.program).next.is_some() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
            assert_eq!(px(&canvas, 32, 24), (255, 0, 0), "round {round}: scene 1 (blue) on the air");
            capture.switch(&s0, fade).unwrap();
            while lock(&capture.program).next.is_some() && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
            assert_eq!(px(&canvas, 32, 24), (0, 0, 255), "round {round}: scene 0 (red) on the air");
            assert_eq!(px(&canvas, 8, 8), (0, 255, 255), "round {round}: its picture too, from its first canvas");
            assert_eq!(capture.slots.len(), 3, "round {round}: no new capture");
            assert!(capture.slots.iter().all(|s| s.feed.is_some()), "round {round}: none stopped");
            assert_eq!(held(&capture), first, "round {round}: the very same textures, none made, none let go");
            assert!(lock(&capture.retired).textures.is_empty());
        }
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// On the GPU (skipped where there is none): without kept scenes (a preview showing one scene after another), a
    /// source no scene on the air shows stops and everything it held goes, but only once its scene is off the air:
    /// through a transition the outgoing scene keeps its sources (it is still drawn), and they stop at the next
    /// switch. A source shown again is captured anew in its own slot (the list does not grow).
    #[test]
    fn a_source_no_scene_shows_stops_after_its_transition_and_lets_go_of_its_textures() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-prune", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, rgba: [u8; 4]| {
            let p = dir.join(name);
            std::fs::write(&p, cast_core::picture::encode(4, 4, &rgba.repeat(16))).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            p
        };
        let (red, blue) = (write("red.kci", [255, 0, 0, 255]), write("blue.kci", [0, 0, 255, 255]));
        let whole = Rect { x: 0, y: 0, width: 64, height: 32 };
        let s0 = Scene { width: 64, height: 32, layers: vec![Layer::plain(Source::Image { path: red.clone() }, whole)] };
        let s1 = Scene { width: 64, height: 32, layers: vec![Layer::plain(Source::Image { path: blue.clone() }, whole)] };
        let out: Arc<Mutex<Vec<u8>>> = Arc::default();
        let o2 = out.clone();
        let mut capture = match SceneCapture::start(s0.clone(), None, Approved::default(), 0, 60, LostSources::default(), move |gl| {
            Ok(Box::new(ReadBack { gl, buf: Vec::new(), out: o2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        canvas_after(&capture, &out, 0);
        // a long fade: both scenes on the air, both sources running through it
        capture.switch(&s1, Transition::Fade { ms: 300 }).unwrap();
        assert!(capture.slots.iter().all(|s| s.feed.is_some()), "the outgoing scene keeps its source through its transition");
        let t = std::time::Instant::now();
        while lock(&capture.program).next.is_some() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        // the next switch lets go of the source no scene on the air shows (the red one), textures and all
        capture.switch(&s1, Transition::Cut).unwrap();
        assert!(capture.slots[0].feed.is_none() && capture.slots[1].feed.is_some());
        assert!(held(&capture)[0].is_empty(), "nothing of the red one held");
        canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        assert!(lock(&capture.retired).textures.is_empty(), "and the compositor deleted its texture");
        // shown again: captured anew in its own slot
        capture.switch(&s0, Transition::Cut).unwrap();
        let canvas = canvas_after(&capture, &out, capture.frames.load(Ordering::Relaxed));
        assert_eq!(capture.slots.len(), 2, "no new slot");
        assert_eq!((canvas[(16 * 64 + 32) * 4], canvas[(16 * 64 + 32) * 4 + 2]), (0, 255), "red again");
        capture.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a compositor drew and said it missed, from its first canvas (at `first`) to its last (at `last`).
    #[derive(Clone, Copy, Debug, Default)]
    struct Counted {
        first: u64,
        last: u64,
        canvases: u64,
        missed: u64,
        /// The times it said so, and what it said first after the stall.
        late: u64,
        after_stall: Option<u64>,
    }

    /// A sink that stalls once (a slow encoder, the driver busy) and counts what the compositor says it missed.
    struct Stalls {
        gl: GlContext,
        stall_at: u64,
        told: (u64, u64),
        drawn: Arc<Mutex<Counted>>,
    }

    impl VideoSink for Stalls {
        fn format(&mut self, _f: &StreamFormat) {}
        fn frame(&mut self, _frame: &VideoFrame, _received_ns: u64) -> Option<u64> {
            None
        }
    }

    impl SceneSink for Stalls {
        fn gl(&mut self) -> Option<&mut GlContext> {
            Some(&mut self.gl)
        }

        fn missed(&mut self, ticks: u64, _now_ns: u64) {
            self.told = (self.told.0 + ticks, self.told.1 + 1);
            let mut d = lock(&self.drawn);
            if d.canvases >= self.stall_at && d.after_stall.is_none() {
                d.after_stall = Some(ticks);
            }
        }

        fn canvases(&mut self, _canvases: &[TextureFrame], now_ns: u64) {
            let stall = {
                let mut d = lock(&self.drawn);
                if d.canvases == 0 {
                    // (what it missed before its first is not between the two)
                    (d.first, self.told) = (now_ns, (0, 0));
                }
                d.last = now_ns;
                d.canvases += 1;
                (d.missed, d.late) = self.told;
                d.canvases == self.stall_at
            };
            if stall {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    /// On the GPU (skipped where there is none): canvases the compositor could not draw on time (a stall of 200 ms at
    /// 50 a second: at least 8) are told as missed, so the recording counts them as lost instead of a silent jump in
    /// its timestamps. On a busy machine it misses others too: every moment it ran was drawn or told, once.
    #[test]
    fn canvases_missed_in_a_stall_are_told() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scene-{}-stall", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("red.kci");
        std::fs::write(&p, cast_core::picture::encode(4, 4, &[255, 0, 0, 255].repeat(16))).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let scene = Scene { width: 64, height: 32, layers: vec![layer_of(&p)] };
        let drawn: Arc<Mutex<Counted>> = Arc::default();
        let d2 = drawn.clone();
        let mut capture = match SceneCapture::start(scene, None, Approved::default(), 0, 50, LostSources::default(), move |gl| {
            Ok(Box::new(Stalls { gl, stall_at: 20, told: (0, 0), drawn: d2 }) as Box<dyn SceneSink>)
        }) {
            Ok(c) => c,
            Err(e) if e.starts_with(tr("The scene needs the GPU's OpenGL context")) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let t = std::time::Instant::now();
        while lock(&drawn).canvases < 60 && t.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(10));
        }
        capture.stop();
        let d = *lock(&drawn);
        assert!(d.canvases >= 60, "{d:?}");
        assert!(d.after_stall.is_some_and(|m| m >= 8), "a 200 ms stall at 50 a second misses at least 8 canvases: {d:?}");
        // what was drawn or told is the time that passed, within a tick, however busy the machine
        assert!(d.late >= 1, "{d:?}");
        let ticks = (d.last - d.first) / 20_000_000;
        let said = d.canvases - 1 + d.missed;
        assert!(ticks <= said && said <= ticks + 1, "{ticks} canvases were due, {said} were drawn or told: {d:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The intermittent 3,5–16 s before a recording started (the critic's caption runs): starting a recording stops
    /// the preview, and stopping it waited for each segmentation worker, one still loading its model included. A worker
    /// just started (its model loading) is now let go at once: the stop does not wait for the load.
    #[test]
    fn stopping_never_waits_for_a_model_still_loading() {
        let running = Arc::new(AtomicUsize::new(0));
        let mut ws = vec![Worker::start(running.clone()).unwrap()];
        let t = std::time::Instant::now();
        end_workers(&mut ws);
        let handed = t.elapsed();
        assert!(ws.is_empty());
        assert!(handed < Duration::from_millis(50), "the stop waited {handed:?}");
        assert_eq!(running.load(Ordering::Acquire), 0, "out of the pace at once");
        // what the stop used to wait for: a fresh worker's model loading, then its end
        let w = Worker::start(running.clone()).unwrap();
        let t = std::time::Instant::now();
        w.join();
        eprintln!("a fresh worker joined after {:?} (the time a stop used to wait); the hand-off took {handed:?}", t.elapsed());
    }

    #[test]
    fn a_lost_source_is_listed_once_told_and_drawn_no_more() {
        let told: Arc<Mutex<Vec<LostSource>>> = Arc::default();
        let t2 = told.clone();
        let lost = LostSources::new(Some(LostNotify(Arc::new(move |l: &LostSource| lock(&t2).push(l.clone())))));
        let window = Source::Window { id: 7 };
        let monitor = Source::Monitor { connector: "DP-1".into() };
        let sh = Mutex::new(LayerShared { bufs: [Some(Buf { tex: 3, width: 4, height: 4 }), None, None], front: Some(0), ..LayerShared::default() });
        assert!(take_frame(&sh).0.is_some(), "drawn while it lives");
        lose_layer(&sh, &lost, &window, "the stream was disconnected");
        assert!(take_frame(&sh).0.is_none(), "never its last picture, frozen");
        lose_layer(&Mutex::new(LayerShared::default()), &lost, &monitor, "gone");
        // the same source lost again (captured anew, lost anew): listed once, with the newest reason
        lose_layer(&Mutex::new(LayerShared::default()), &lost, &window, "closed");
        assert_eq!(
            lost.now(),
            vec![
                LostSource { source: monitor.clone(), error: "gone".into(), needs_approval: false },
                LostSource { source: window.clone(), error: "closed".into(), needs_approval: false }
            ]
        );
        assert_eq!(lock(&told).len(), 3, "each loss told at once");
        lost.found(&window);
        assert_eq!(lost.now(), vec![LostSource { source: monitor.clone(), error: "gone".into(), needs_approval: false }]);
        // why it cannot come back by itself: noted, nobody told again
        lost.note(&monitor, "a new device".into(), true);
        assert_eq!(lost.now()[0].error, "a new device");
        assert!(lost.now()[0].needs_approval);
        assert_eq!(lock(&told).len(), 3);
        assert_eq!(
            serde_json::to_value(&lost.now()[0]).unwrap(),
            json!({"source": {"kind": "monitor", "connector": "DP-1"}, "error": "a new device", "needs_approval": true})
        );
        // what the status and the event say of it
        assert_eq!(
            serde_json::to_value(&lock(&told)[0]).unwrap(),
            json!({"source": {"kind": "window", "id": 7}, "error": "the stream was disconnected"})
        );
        assert_eq!(format!("{:?}", LostNotify(Arc::new(|_: &LostSource| {}))), "LostNotify", "no part of a request's fingerprint");
    }

    #[test]
    fn transitions_ease_and_draw_where_they_should() {
        let fade = Transition::Fade { ms: 400 };
        assert_eq!(transition_progress(Transition::Cut, 0), 1.0);
        assert_eq!(transition_progress(fade, 0), 0.0);
        assert!((transition_progress(fade, 200_000_000) - 0.5).abs() < 1e-9, "halfway is half");
        assert!(transition_progress(fade, 100_000_000) < 0.25, "slow at the start");
        assert_eq!(transition_progress(fade, 900_000_000), 1.0);
        let whole = Rect { x: 0, y: 0, width: 1280, height: 720 };
        // a fade: the old scene, then the new one over it at the progress
        assert_eq!(transition_draws(fade, 0.25, 1280, 720), [Some((false, whole, whole, 1.0)), Some((true, whole, whole, 0.25))]);
        // a slide at a quarter: the old one's right three quarters on the left, the new one's left quarter on the right
        let d = transition_draws(Transition::Slide { ms: 300 }, 0.25, 1280, 720);
        assert_eq!(
            d,
            [
                Some((false, Rect { x: 320, y: 0, width: 960, height: 720 }, Rect { x: 0, y: 0, width: 960, height: 720 }, 1.0)),
                Some((true, Rect { x: 0, y: 0, width: 320, height: 720 }, Rect { x: 960, y: 0, width: 320, height: 720 }, 1.0)),
            ]
        );
        let end = transition_draws(Transition::Slide { ms: 300 }, 1.0, 1280, 720);
        assert_eq!(end.iter().flatten().count(), 1, "at the end, only the new one");
        assert!(end[1].is_some_and(|(new, ..)| new));
        assert_eq!(transition_draws(Transition::Cut, 0.0, 1280, 720), [Some((true, whole, whole, 1.0)), None]);
        assert!(Transition::Fade { ms: MAX_TRANSITION_MS + 1 }.check().is_err());
        assert!(Transition::Slide { ms: 320 }.check().is_ok());
        // as the app sends them
        assert_eq!(serde_json::from_value::<Transition>(serde_json::json!({"kind": "slide", "ms": 320})).unwrap(), Transition::Slide { ms: 320 });
        assert_eq!(serde_json::from_value::<Transition>(serde_json::json!({"kind": "cut"})).unwrap(), Transition::Cut);
    }
}
