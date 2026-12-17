//! The scenes the person builds: per profile, a collection of scenes, each a stack of layers (a monitor or an app's
//! window, where it goes on a 1920 × 1080 canvas, what of it shows, how opaque), the scene that starts on the air and
//! the transition used to switch. Kept in a private file of the person's. A window is kept by its app (and title):
//! the compositor's window ids change from one session to the next, so a scene is resolved against the sources on
//! offer when a recording starts.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cast_core::i18n::n_;
use cast_core::{tr, trf, Format, FormatPlaces, Place, Rect};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::model::{Profile, SourceList};

/// The canvas every scene is drawn on (the recording's size when it records a scene).
pub const CANVAS: (u32, u32) = (1920, 1080);
/// The engine's limits: layers in a scene, scenes in a recording.
pub const MAX_LAYERS: usize = 8;
pub const MAX_SCENES: usize = 16;

/// What a layer shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SceneSource {
    Monitor {
        connector: String,
    },
    /// A window of this app; the title, when kept, picks among the app's windows.
    Window {
        app_id: String,
        #[serde(default)]
        title: String,
    },
    /// A camera PipeWire offers, by its node name (its name kept for showing it).
    Camera {
        node: String,
        #[serde(default)]
        name: String,
    },
    /// A picture the person picked (its file; turned into the engine's raw picture when the scene starts).
    Picture {
        file: String,
    },
    /// A name tag the app draws: a name and, under it, a subtitle.
    #[serde(rename = "name_tag")]
    NameTag {
        title: String,
        #[serde(default)]
        subtitle: String,
    },
    /// The live captions (what the Captions page hears), drawn by the app into the layer's place in each format: at
    /// most two lines, `size` px on the canvas, as its style says (a dark band or outlined at the bottom, word by word,
    /// or at the top).
    Captions {
        #[serde(default)]
        style: CaptionStyle,
        #[serde(default = "caption_size")]
        size: u32,
    },
    /// A solid colour (a background, a frame, a band): red, green, blue and alpha (straight). Its shape is the layer's
    /// own mask (a rectangle, rounded or not, or an ellipse); the engine draws it from a tiny picture of that colour,
    /// stretched to its place.
    Colour {
        rgba: [u8; 4],
    },
    /// A video or sound file the person picked, played while the scene runs (from its start again at its end when
    /// `looped`); its sound goes on a track of its own.
    Media {
        file: String,
        #[serde(default = "yes")]
        looped: bool,
    },
}

/// How the captions are drawn (the Captions page's four styles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptionStyle {
    /// White on the design's dark band, at the bottom of the layer's place.
    #[default]
    Band,
    /// White with a dark outline, nothing behind.
    Outline,
    /// On the dark band, each word appearing at its share of the speech's time, the newest one marked (the voice model
    /// gives no word times: [`crate::caption_layer`] spreads them by syllables).
    #[serde(rename = "words")]
    WordByWord,
    /// On the dark band, at the top of the layer's place.
    Top,
}

impl CaptionStyle {
    pub const ALL: [CaptionStyle; 4] = [CaptionStyle::Band, CaptionStyle::Outline, CaptionStyle::WordByWord, CaptionStyle::Top];

    /// The English name (translate with `tr` when shown), as the Captions page names its styles.
    pub fn title(self) -> &'static str {
        match self {
            CaptionStyle::Band => n_("Dark band"),
            CaptionStyle::Outline => n_("Outline"),
            CaptionStyle::WordByWord => n_("Word by word"),
            CaptionStyle::Top => n_("At the top"),
        }
    }
}

/// The captions' text size, canvas px (the design's 16 px on its 836 px stage).
pub const CAPTION_SIZE: u32 = 36;
/// The sizes the captions may take, canvas px.
pub const CAPTION_SIZES: std::ops::RangeInclusive<u32> = 16..=96;

fn caption_size() -> u32 {
    CAPTION_SIZE
}

impl SceneSource {
    /// Whether it is a screen or a window (what a recording of one source can be).
    pub fn is_screen(&self) -> bool {
        matches!(self, SceneSource::Monitor { .. } | SceneSource::Window { .. })
    }

    /// Whether it is video (a camera, a screen or a window): what a background blur is for (a picture or a name tag
    /// has no person to find).
    pub fn is_video(&self) -> bool {
        matches!(self, SceneSource::Monitor { .. } | SceneSource::Window { .. } | SceneSource::Camera { .. })
    }
}

/// One layer of a scene. What the engine does with it (the effects) is sent as the engine takes it; the name and
/// whether it shows are the app's (a hidden layer is not sent at all).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneLayer {
    pub source: SceneSource,
    /// The person's name for it (the source's name when none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "yes")]
    pub visible: bool,
    /// Where it goes on the 16:9 canvas: it may stick out of any side alike (its corner may be negative).
    pub place: Place,
    #[serde(default)]
    pub crop: Option<Rect>,
    /// Pixels cut from each side of the source.
    #[serde(default, skip_serializing_if = "Edges::is_zero")]
    pub trim: Edges,
    #[serde(default = "opaque")]
    pub opacity: f32,
    /// Degrees, clockwise, around the layer's centre.
    #[serde(default)]
    pub rotation: f32,
    #[serde(default, skip_serializing_if = "Mask::is_none")]
    pub mask: Mask,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_key: Option<ChromaKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<ColorFix>,
    /// The background blurred around the person (a camera's, a screen's or a window's layer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_blur: Option<BackgroundBlur>,
    /// Where it goes in the 9:16 and 1:1 formats (their canvases' pixels); a format without one shows the 16:9
    /// canvas fitted and centred there (`cast_core::formats::fitted_place`), until the person lays it out there.
    #[serde(default, skip_serializing_if = "FormatPlaces::is_empty")]
    pub places: FormatPlaces,
    /// The group it is in ([`SceneDef::groups`]; the app's own: the engine gets every layer's place as it is).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
    /// A window's layer shown only while the window has the focus (the compositor must say which window has it:
    /// [`focus_known`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub only_focused: bool,
}

fn opaque() -> f32 {
    1.0
}

fn yes() -> bool {
    true
}

/// Pixels cut from each side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edges {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

impl Edges {
    pub fn is_zero(&self) -> bool {
        *self == Edges::default()
    }
}

/// The shape a layer is cut to: a rectangle (its corners rounded by `radius` px), an ellipse, or a fade to
/// transparent (`angle` degrees: 90 fades toward the bottom); `feather` px softens the edge.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "lowercase")]
pub enum Mask {
    Rect {
        #[serde(default)]
        radius: u32,
        #[serde(default)]
        feather: u32,
    },
    Ellipse {
        #[serde(default)]
        feather: u32,
    },
    Gradient {
        #[serde(default = "down")]
        angle: f32,
        #[serde(default)]
        feather: u32,
    },
}

fn down() -> f32 {
    90.0
}

impl Default for Mask {
    fn default() -> Mask {
        Mask::Rect { radius: 0, feather: 0 }
    }
}

impl Mask {
    /// No cut at all (a square rectangle with a hard edge).
    pub fn is_none(&self) -> bool {
        *self == Mask::default()
    }

    pub fn feather(&self) -> u32 {
        match *self {
            Mask::Rect { feather, .. } | Mask::Ellipse { feather } | Mask::Gradient { feather, .. } => feather,
        }
    }

    pub fn with_feather(self, f: u32) -> Mask {
        match self {
            Mask::Rect { radius, .. } => Mask::Rect { radius, feather: f },
            Mask::Ellipse { .. } => Mask::Ellipse { feather: f },
            Mask::Gradient { angle, .. } => Mask::Gradient { angle, feather: f },
        }
    }
}

/// Makes the pixels near `color` transparent (`tolerance` 0–1). Kept while off, so turning it on again keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromaKey {
    #[serde(default = "yes")]
    pub on: bool,
    pub color: [u8; 3],
    pub tolerance: f32,
}

/// Temperature and contrast, each −100 to 100. Kept while off.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColorFix {
    #[serde(default = "yes")]
    pub on: bool,
    pub temperature: f32,
    pub contrast: f32,
}

/// Blurs the background around the person (found by a model that runs on this computer), `strength` 0–1. Kept while
/// off.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackgroundBlur {
    #[serde(default = "yes")]
    pub on: bool,
    #[serde(default = "blur_strength")]
    pub strength: f32,
}

/// How strong a background blur is when it is added.
pub const BLUR_STRENGTH: f32 = 0.6;

fn blur_strength() -> f32 {
    BLUR_STRENGTH
}

impl SceneLayer {
    /// What the person reads for it: its name, or its source's.
    pub fn title(&self) -> String {
        self.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| source_name(&self.source))
    }

    /// Where it goes in format `f`: its place there, or where the 16:9 canvas fitted there puts it.
    pub fn place_in(&self, f: Format) -> Place {
        cast_core::formats::place_in(self.place, &self.places, CANVAS, f)
    }

    /// Its place in format `f`, to change: in 9:16 or 1:1 the fitted one becomes its own the first time (moving it
    /// there never moves it in another format).
    pub fn place_mut(&mut self, f: Format) -> &mut Place {
        let fitted = self.place_in(f);
        match self.places.slot(f) {
            Some(slot) => slot.get_or_insert(fitted),
            None => &mut self.place,
        }
    }
}

/// The canvas of format `f` (16:9 is the scene's).
pub fn canvas_of(f: Format) -> (u32, u32) {
    f.canvas(CANVAS)
}

/// A scene: its name and its layers, bottom to top, and its groups of layers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SceneDef {
    pub name: String,
    pub layers: Vec<SceneLayer>,
    /// Layers kept together (moved, scaled, hidden, reordered as one): each a run of layers next to each other in the
    /// stack, marked by [`SceneLayer::group`]. The engine never hears of them: the app sends each layer's own place.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<LayerGroup>,
}

/// A group of layers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerGroup {
    pub id: u32,
    pub name: String,
    /// Hidden, it hides every layer in it (each keeps its own eye).
    #[serde(default = "yes")]
    pub visible: bool,
    /// Its layers are not listed under it.
    #[serde(default)]
    pub collapsed: bool,
}

impl SceneDef {
    pub fn new(name: impl Into<String>, layers: Vec<SceneLayer>) -> SceneDef {
        SceneDef { name: name.into(), layers, groups: Vec::new() }
    }

    /// The group `id`.
    pub fn group(&self, id: u32) -> Option<&LayerGroup> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// Whether layer `i` shows: its own eye, and its group's.
    pub fn shows(&self, i: usize) -> bool {
        self.layers.get(i).is_some_and(|l| l.visible && l.group.and_then(|g| self.group(g)).is_none_or(|g| g.visible))
    }

    /// The layers as they are drawn: a layer of a hidden group hidden.
    pub fn drawn_layers(&self) -> Vec<SceneLayer> {
        (0..self.layers.len()).map(|i| SceneLayer { visible: self.shows(i), ..self.layers[i].clone() }).collect()
    }
    /// The source the Studio picked becomes the scene's bottom screen or window (a background picture, a camera or
    /// a name tag stay as they are); a scene without one gets it whole, above its background pictures.
    pub fn set_base(&mut self, source: SceneSource) {
        match self.layers.iter_mut().find(|l| l.source.is_screen()) {
            Some(l) => l.source = source,
            None => {
                let at = self.layers.iter().take_while(|l| matches!(l.source, SceneSource::Picture { .. })).count();
                self.layers.insert(at, full(source));
                crate::groups::normalize(self);
            }
        }
    }
}

/// How the Studio switches scenes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    Cut,
    Fade,
    Slide,
}

impl TransitionKind {
    pub const ALL: [TransitionKind; 3] = [TransitionKind::Cut, TransitionKind::Fade, TransitionKind::Slide];

    /// The English name (translate with `tr` when shown).
    pub fn title(self) -> &'static str {
        match self {
            TransitionKind::Cut => n_("Cut"),
            TransitionKind::Fade => n_("Fade"),
            TransitionKind::Slide => n_("Slide"),
        }
    }

    /// What the Studio's choice of it says, lasting `ms` ("Fundir · 800 ms"; a cut has no length).
    pub fn label(self, ms: u32) -> String {
        match self {
            TransitionKind::Cut => tr(self.title()).to_string(),
            _ => trf("{name} · {ms} ms", &[("name", tr(self.title()).to_string()), ("ms", ms.to_string())]),
        }
    }

    /// How it moves, lasting `ms`, as the line under the Studio's transitions says it ("800 ms · mola suave").
    pub fn motion(self, ms: u32) -> String {
        match self {
            TransitionKind::Cut => tr("Instant · no motion").to_string(),
            _ => trf("{ms} ms · soft spring", &[("ms", ms.to_string())]),
        }
    }

    /// As the engine takes it, lasting `ms` (a cut has no length).
    pub fn to_json(self, ms: u32) -> Value {
        match self {
            TransitionKind::Cut => json!({"kind": "cut"}),
            TransitionKind::Fade => json!({"kind": "fade", "ms": ms}),
            TransitionKind::Slide => json!({"kind": "slide", "ms": ms}),
        }
    }
}

/// A profile's scenes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Collection {
    pub scenes: Vec<SceneDef>,
    /// The scene that starts on the air.
    #[serde(default)]
    pub selected: usize,
    #[serde(default = "default_transition")]
    pub transition: TransitionKind,
    #[serde(default = "default_ms")]
    pub transition_ms: u32,
    /// The formats a recording of it makes besides 16:9 (9:16, 1:1), each to a file of its own, from the same captures.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<Format>,
    /// The programs whose sound its recordings take, each on a track of its own (at most [`MAX_APP_SOUNDS`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub app_sounds: Vec<cast_capture::AppSound>,
}

/// At most this many programs' sounds in a recording (the engine's limit).
pub const MAX_APP_SOUNDS: usize = 4;

fn default_transition() -> TransitionKind {
    TransitionKind::Slide
}

fn default_ms() -> u32 {
    320
}

/// A layer that fills the canvas with `source`.
pub fn full(source: SceneSource) -> SceneLayer {
    SceneLayer {
        source,
        name: None,
        visible: true,
        place: Place { x: 0, y: 0, width: CANVAS.0, height: CANVAS.1 },
        crop: None,
        trim: Edges::default(),
        opacity: 1.0,
        rotation: 0.0,
        mask: Mask::default(),
        chroma_key: None,
        color: None,
        background_blur: None,
        places: FormatPlaces::default(),
        group: None,
        only_focused: false,
    }
}

/// Whether this session's compositor says which window has the focus (niri, on its socket): what a window's layer shown
/// only while it has the focus needs. Elsewhere the option is not offered, and said why.
pub fn focus_known() -> bool {
    std::env::var_os("NIRI_SOCKET").filter(|p| !p.is_empty()).is_some_and(|p| std::os::unix::net::UnixStream::connect(p).is_ok())
}

/// The shapes a colour layer starts as (then it is a layer like any other: its mask and its place can change): the whole
/// canvas under everything (a background), or a rectangle, a rounded one or a circle in the middle, over the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Background,
    Rectangle,
    Rounded,
    Ellipse,
}

impl Shape {
    pub const ALL: [Shape; 4] = [Shape::Background, Shape::Rectangle, Shape::Rounded, Shape::Ellipse];

    /// The English name (translate with `tr` when shown).
    pub fn title(self) -> &'static str {
        match self {
            Shape::Background => n_("Background (the whole canvas)"),
            Shape::Rectangle => n_("Rectangle"),
            Shape::Rounded => n_("Rounded rectangle"),
            Shape::Ellipse => n_("Circle"),
        }
    }

    /// The icon of its row.
    pub fn icon(self) -> &'static str {
        match self {
            Shape::Background => "image",
            _ => "shape",
        }
    }

    /// A layer of colour `rgba` in this shape, and whether it goes under everything (a background) rather than on top.
    pub fn layer(self, rgba: [u8; 4]) -> (bool, SceneLayer) {
        let (cw, ch) = CANVAS;
        let middle = |w: u32, h: u32| Place { x: ((cw - w) / 2) as i32, y: ((ch - h) / 2) as i32, width: w, height: h };
        let layer = |place: Place, mask: Mask| SceneLayer { place, mask, ..full(SceneSource::Colour { rgba }) };
        match self {
            Shape::Background => (true, full(SceneSource::Colour { rgba })),
            Shape::Rectangle => (false, layer(middle(640, 360), Mask::default())),
            Shape::Rounded => (false, layer(middle(640, 360), Mask::Rect { radius: 32, feather: 0 })),
            Shape::Ellipse => (false, layer(middle(360, 360), Mask::Ellipse { feather: 0 })),
        }
    }
}

impl Collection {
    /// A collection with one scene showing `source` whole (a profile's start, before the person builds scenes).
    pub fn starting_with(source: Option<SceneSource>) -> Collection {
        Collection {
            scenes: vec![SceneDef::new(tr("Screen"), source.map(full).into_iter().collect())],
            selected: 0,
            transition: default_transition(),
            transition_ms: default_ms(),
            formats: Vec::new(),
            app_sounds: Vec::new(),
        }
    }

    /// Whether a recording of it makes format `f` (16:9 always).
    pub fn records(&self, f: Format) -> bool {
        f == Format::Landscape || self.formats.contains(&f)
    }

    /// Turns format `f` on or off for its recordings (16:9 stays on), kept in their order.
    pub fn set_records(&mut self, f: Format, on: bool) {
        if f == Format::Landscape {
            return;
        }
        self.formats.retain(|g| *g != f && *g != Format::Landscape);
        if on {
            self.formats.push(f);
        }
        self.formats.sort();
    }

    /// Every format its recordings make, as `record.start` and `preview.start` take them.
    pub fn format_names(&self) -> Vec<&'static str> {
        self.formats_made().into_iter().map(Format::name).collect()
    }

    /// Every format its recordings make (16:9 first).
    pub fn formats_made(&self) -> Vec<Format> {
        Format::ALL.into_iter().filter(|f| self.records(*f)).collect()
    }

    /// The scene on the air, kept in range.
    pub fn current(&self) -> Option<&SceneDef> {
        self.scenes.get(self.selected.min(self.scenes.len().saturating_sub(1)))
    }

    /// Whether this collection records as a plain single source (one scene, one opaque layer filling the canvas,
    /// nothing cropped, no other format): then the recording keeps the source's own size, as before scenes.
    pub fn is_single_source(&self) -> bool {
        if !self.formats.is_empty() {
            return false;
        }
        // (its name is the app's: a renamed screen still records as itself)
        match self.scenes.as_slice() {
            [one] => match one.layers.as_slice() {
                [l] => l.source.is_screen() && SceneLayer { name: None, ..l.clone() } == full(l.source.clone()),
                _ => false,
            },
            _ => false,
        }
    }

    /// Takes the sound of `app` in its recordings (once; at most [`MAX_APP_SOUNDS`]): whether it was added.
    pub fn add_app_sound(&mut self, app: cast_capture::AppSound) -> bool {
        if self.app_sounds.contains(&app) || self.app_sounds.len() >= MAX_APP_SOUNDS {
            return false;
        }
        self.app_sounds.push(app);
        true
    }

    /// A name not used yet ("Cena 2", "Cena 3"…).
    pub fn new_name(&self) -> String {
        (2..).map(|n| trf("Scene {n}", &[("n", n.to_string())])).find(|name| !self.scenes.iter().any(|s| &s.name == name)).unwrap_or_default()
    }
}

/// Every profile's collection.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Scenes {
    #[serde(default)]
    pub collections: std::collections::BTreeMap<String, Collection>,
}

/// The key a profile's collection is kept under.
pub fn profile_key(p: Profile) -> &'static str {
    match p {
        Profile::Gamer => "gamer",
        Profile::Work => "work",
        Profile::Podcast => "podcast",
        Profile::Custom => "custom",
    }
}

impl Scenes {
    /// The profile's collection, made with `source` filling its one scene the first time.
    pub fn collection(&mut self, p: Profile, source: impl FnOnce() -> Option<SceneSource>) -> &mut Collection {
        self.collections.entry(profile_key(p).to_string()).or_insert_with(|| Collection::starting_with(source()))
    }
}

/// Where the scenes are kept.
pub fn store_path() -> PathBuf {
    gtk::glib::user_config_dir().join("kalango").join("cast").join("cenas.json")
}

/// What reading the scenes' file gave.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Loaded {
    pub scenes: Scenes,
    /// The file is there and nothing of it could be read (not JSON, not a plain file of a sane size).
    pub unreadable: bool,
    /// Parts that could not be read even leniently and were left out (a collection, a scene or a layer each).
    pub left_out: usize,
    /// Where the file as it was is kept when something of it was lost (or why it could not be kept).
    pub kept: Option<Result<PathBuf, String>>,
}

impl Loaded {
    /// What to tell the person (None: everything was read).
    pub fn message(&self) -> Option<String> {
        let kept = match self.kept.as_ref()? {
            Ok(p) => crate::app::tilde(p),
            Err(why) => return Some(trf("The scenes file could not be read, nor kept aside: {why}", &[("why", why.clone())])),
        };
        Some(if self.unreadable {
            trf("The scenes file could not be read: the scenes start over, and the file as it was is kept as {file}", &[("file", kept)])
        } else {
            trf(
                "Part of the scenes file could not be read and was left out ({n}); the file as it was is kept as {file}",
                &[("n", self.left_out.to_string()), ("file", kept)],
            )
        })
    }
}

/// The largest scenes file read (a larger one is not ours: it is kept aside, unread). Every profile's collection full
/// (16 scenes of 8 layers, every effect, long names) writes about 0.7 MiB pretty-printed: 4 MiB is room.
const MAX_FILE_BYTES: u64 = 4 << 20;

/// The scenes kept in `path`. Read leniently: a number out of range (a hand-edited file) is brought into it, and what
/// still cannot be read is left out alone (a layer, a scene, a collection), never the whole file. When anything is
/// lost, the file as it was is kept aside first (`cenas.json.invalido`, owner-only, never over an earlier one), and
/// [`Loaded::message`] says so.
pub fn load(path: &Path) -> Loaded {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Loaded::default() };
    let text = (meta.is_file() && meta.len() <= MAX_FILE_BYTES).then(|| std::fs::read_to_string(path).ok()).flatten();
    let mut out = match text.as_deref().map(serde_json::from_str::<Value>) {
        Some(Ok(v)) => lenient(v),
        _ => Loaded { unreadable: true, ..Loaded::default() },
    };
    // what the engine would refuse is trimmed here (a hand-edited file): numbers brought into range, and what is
    // beyond its limits left out
    for c in out.scenes.collections.values_mut() {
        out.left_out += c.scenes.len().saturating_sub(MAX_SCENES);
        c.scenes.truncate(MAX_SCENES);
        for (i, sc) in c.scenes.iter_mut().enumerate() {
            // a name as the rename field keeps it; a blank one is the scene's place in the list
            sc.name = short_name(&sc.name);
            if sc.name.is_empty() {
                sc.name = trf("Scene {n}", &[("n", (i + 1).to_string())]);
            }
            out.left_out += sc.layers.len().saturating_sub(MAX_LAYERS);
            sc.layers.truncate(MAX_LAYERS);
            for l in &mut sc.layers {
                sanitize(l);
            }
            out.left_out += crate::groups::normalize(sc);
        }
        c.transition_ms = c.transition_ms.min(5000);
    }
    if out.unreadable || out.left_out > 0 {
        out.kept = Some(keep_aside(path).map_err(|e| e.to_string()));
    }
    out
}

/// The scenes in `v`, each part read on its own: what cannot be read is counted and left out.
fn lenient(mut v: Value) -> Loaded {
    let mut out = Loaded::default();
    let Some(collections) = v.get_mut("collections") else {
        // a file without collections has nothing to lose (an object), or is not ours at all
        out.unreadable = !v.is_object();
        return out;
    };
    let Some(collections) = collections.as_object_mut() else {
        out.unreadable = true;
        return out;
    };
    for (key, c) in collections.iter_mut() {
        unsigned(c, &["selected", "transition_ms"], u64::from(u32::MAX));
        if c.get("transition").is_some_and(|t| serde_json::from_value::<TransitionKind>(t.clone()).is_err()) {
            c.as_object_mut().map(|o| o.remove("transition"));
        }
        // only the formats there are (a hand-edited name is dropped alone)
        match c.get_mut("formats") {
            Some(Value::Array(f)) => f.retain(|v| v.as_str().and_then(Format::parse).is_some_and(|f| f != Format::Landscape)),
            Some(_) => {
                c.as_object_mut().map(|o| o.remove("formats"));
            }
            None => {}
        }
        let mut scenes = Vec::new();
        for mut s in c.get_mut("scenes").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default() {
            let mut layers = Vec::new();
            for mut l in s.get_mut("layers").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default() {
                // a place's corner may be past the left or the top (negative); its size, a crop, a trim may not
                if let Some(p) = l.get_mut("place") {
                    signed(p, &["x", "y"]);
                    unsigned(p, &["width", "height"], u64::from(u32::MAX));
                }
                for (part, keys) in
                    [("crop", &["x", "y", "width", "height"][..]), ("trim", &["top", "right", "bottom", "left"]), ("mask", &["radius", "feather"])]
                {
                    if let Some(p) = l.get_mut(part) {
                        unsigned(p, keys, u64::from(u32::MAX));
                    }
                }
                // the places in the other formats, each read like the 16:9 one
                if let Some(places) = l.get_mut("places").and_then(Value::as_object_mut) {
                    for p in places.values_mut() {
                        signed(p, &["x", "y"]);
                        unsigned(p, &["width", "height"], u64::from(u32::MAX));
                    }
                }
                if let Some(color) = l.get_mut("chroma_key").and_then(|k| k.get_mut("color")).and_then(Value::as_array_mut) {
                    for c in color.iter_mut() {
                        clamp_unsigned(c, 255);
                    }
                }
                // a group that is not a group's number: the layer stays, out of any group
                if l.get("group").is_some_and(|g| !g.is_null() && serde_json::from_value::<u32>(g.clone()).is_err()) {
                    l.as_object_mut().map(|o| o.remove("group"));
                    out.left_out += 1;
                }
                match serde_json::from_value::<SceneLayer>(l) {
                    Ok(l) => layers.push(l),
                    Err(_) => out.left_out += 1,
                }
            }
            // each group read on its own (one that cannot be read is left out: its layers stay, out of any group)
            let mut groups = Vec::new();
            match s.get_mut("groups").map(std::mem::take) {
                Some(Value::Array(gs)) => {
                    for g in gs {
                        match serde_json::from_value::<LayerGroup>(g) {
                            Ok(g) => groups.push(g),
                            Err(_) => out.left_out += 1,
                        }
                    }
                }
                Some(Value::Null) | None => {}
                Some(_) => out.left_out += 1,
            }
            if let Some(o) = s.as_object_mut() {
                o.insert("layers".into(), json!([]));
                o.insert("groups".into(), json!([]));
            }
            match serde_json::from_value::<SceneDef>(s) {
                Ok(s) => scenes.push(SceneDef { layers, groups, ..s }),
                Err(_) => out.left_out += 1 + layers.len(),
            }
        }
        if let Some(o) = c.as_object_mut() {
            o.insert("scenes".into(), json!([]));
        }
        match serde_json::from_value::<Collection>(c.clone()) {
            Ok(mut c) => {
                c.scenes = scenes;
                out.scenes.collections.insert(key.clone(), c);
            }
            Err(_) => out.left_out += 1 + scenes.len(),
        }
    }
    out
}

/// The numbers under `keys` of object `v` made whole numbers from 0 to `max` (−20 → 0, 12.6 → 13).
fn unsigned(v: &mut Value, keys: &[&str], max: u64) {
    if let Some(o) = v.as_object_mut() {
        for k in keys {
            if let Some(n) = o.get_mut(*k) {
                clamp_unsigned(n, max);
            }
        }
    }
}

/// The numbers under `keys` of object `v` made whole numbers a place's corner takes (12.6 → 13, −20.4 → −20).
fn signed(v: &mut Value, keys: &[&str]) {
    if let Some(o) = v.as_object_mut() {
        for k in keys {
            if let Some(n) = o.get_mut(*k) {
                if let Some(f) = n.as_f64() {
                    let f = if f.is_finite() { f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) } else { 0.0 };
                    *n = json!(f as i64);
                }
            }
        }
    }
}

fn clamp_unsigned(n: &mut Value, max: u64) {
    if let Some(f) = n.as_f64() {
        let f = if f.is_finite() { f.round().clamp(0.0, max as f64) } else { 0.0 };
        *n = json!(f as u64);
    }
}

/// Keeps the file at `path` as it is, aside (`<name>.invalido`, then `.invalido.2`…; never over an earlier one),
/// owner-only. A hard link: nothing is copied, and the next save puts a new file in place without touching it.
fn keep_aside(path: &Path) -> std::io::Result<PathBuf> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for i in 1..=50 {
        let aside = path.with_file_name(if i == 1 { format!("{name}.invalido") } else { format!("{name}.invalido.{i}") });
        match std::fs::hard_link(path, &aside) {
            Ok(()) => {
                if std::fs::symlink_metadata(&aside).is_ok_and(|m| m.is_file()) {
                    std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o600))?;
                }
                return Ok(aside);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other(tr("too many earlier copies kept aside")))
}

/// The longest name of a scene, a layer or a group, in characters (as the rename field cuts it).
pub const MAX_NAME_CHARS: usize = 60;

/// `name` as it is kept: on one line (control characters, newlines among them, become spaces), trimmed, and at most
/// [`MAX_NAME_CHARS`] long. A hand-edited file's 6,000-character name would push the Studio's lists and the editor's
/// tabs off the window.
pub fn short_name(name: &str) -> String {
    let one_line: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    one_line.trim().chars().take(MAX_NAME_CHARS).collect::<String>().trim_end().to_string()
}

/// A layer kept in what the engine takes (a hand-edited file, or a value typed out of range).
pub fn sanitize(l: &mut SceneLayer) {
    let finite = |v: f32, lo: f32, hi: f32, or: f32| if v.is_finite() { v.clamp(lo, hi) } else { or };
    l.opacity = finite(l.opacity, 0.0, 1.0, 1.0);
    l.rotation = finite(l.rotation, -360.0, 360.0, 0.0);
    // each format's place on its canvas, as moving it keeps it
    on_canvas(&mut l.place, CANVAS);
    for f in [Format::Vertical, Format::Square] {
        if let Some(Some(p)) = l.places.slot(f) {
            on_canvas(p, canvas_of(f));
        }
    }
    // a crop of nothing shows nothing: the whole source instead
    if l.crop.is_some_and(|c| c.width == 0 || c.height == 0) {
        l.crop = None;
    }
    let max = 2000;
    l.mask = match l.mask {
        Mask::Rect { radius, feather } => Mask::Rect { radius: radius.min(max), feather: feather.min(max) },
        Mask::Ellipse { feather } => Mask::Ellipse { feather: feather.min(max) },
        Mask::Gradient { angle, feather } => Mask::Gradient { angle: finite(angle, -360.0, 360.0, 90.0), feather: feather.min(max) },
    };
    if let Some(k) = &mut l.chroma_key {
        k.tolerance = finite(k.tolerance, 0.0, 1.0, 0.3);
    }
    if let Some(c) = &mut l.color {
        c.temperature = finite(c.temperature, -100.0, 100.0, 0.0);
        c.contrast = finite(c.contrast, -100.0, 100.0, 0.0);
    }
    // a picture or a name tag has no person to find: the engine would refuse it
    if !l.source.is_video() {
        l.background_blur = None;
    }
    if let Some(b) = &mut l.background_blur {
        b.strength = finite(b.strength, 0.0, 1.0, BLUR_STRENGTH);
    }
    // a trim never leaves less than a pixel of a 4K source
    for e in [&mut l.trim.top, &mut l.trim.right, &mut l.trim.bottom, &mut l.trim.left] {
        *e = (*e).min(4000);
    }
    if let Some(n) = &mut l.name {
        *n = short_name(n);
    }
    if let SceneSource::Captions { size, .. } = &mut l.source {
        *size = (*size).clamp(*CAPTION_SIZES.start(), *CAPTION_SIZES.end());
    }
}

/// A place kept on a `canvas`, as moving it keeps it: not empty, at most four canvases big, and at least a quarter of
/// it (and a pixel) on the canvas, on every side alike (past the left and the top as past the right and the bottom).
pub fn on_canvas(p: &mut Place, canvas: (u32, u32)) {
    let (w, h) = canvas;
    p.width = p.width.clamp(1, w * 4);
    p.height = p.height.clamp(1, h * 4);
    let (kw, kh) = ((p.width / 4).clamp(1, w) as i32, (p.height / 4).clamp(1, h) as i32);
    p.x = p.x.clamp(kw - p.width as i32, w as i32 - kw);
    p.y = p.y.clamp(kh - p.height as i32, h as i32 - kh);
}

/// Keeps the scenes in a private file (written aside, then put in place).
#[cfg(test)]
pub fn save_to(path: &Path, scenes: &Scenes) -> std::io::Result<()> {
    write_private(path, &serde_json::to_vec_pretty(scenes).map_err(std::io::Error::other)?)
}

/// Keeps the scenes in `path` only when what would be written differs from `last` (what was last written there, or
/// read from it); true when it wrote.
pub fn save_if_changed(path: &Path, scenes: &Scenes, last: &mut Option<Vec<u8>>) -> std::io::Result<bool> {
    let body = serde_json::to_vec_pretty(scenes).map_err(std::io::Error::other)?;
    if last.as_deref() == Some(body.as_slice()) {
        return Ok(false);
    }
    write_private(path, &body)?;
    *last = Some(body);
    Ok(true)
}

/// How long after the last change the scenes are written (a slider dragged, a layer nudged: one write when it rests).
const SAVE_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

/// Writes the shared scenes when they changed, a moment after the last change (and at once when asked: the window
/// closing). Nothing is written while nothing changes, a recording's every second included.
pub struct Saver {
    scenes: std::rc::Rc<std::cell::RefCell<Scenes>>,
    path: PathBuf,
    last: std::cell::RefCell<Option<Vec<u8>>>,
    timer: std::cell::RefCell<Option<gtk::glib::SourceId>>,
}

impl Saver {
    /// `loaded` is what was read: written again only once it changes (unless something of the file was lost: then
    /// the repaired scenes are written at the first chance, so the next start does not set the file aside again).
    pub fn new(scenes: std::rc::Rc<std::cell::RefCell<Scenes>>, path: PathBuf, lossless: bool) -> std::rc::Rc<Saver> {
        let last = lossless.then(|| serde_json::to_vec_pretty(&*scenes.borrow()).ok()).flatten();
        std::rc::Rc::new(Saver { scenes, path, last: std::cell::RefCell::new(last), timer: std::cell::RefCell::new(None) })
    }

    /// The scenes changed: written [`SAVE_AFTER`] after the last of a run of changes.
    pub fn soon(self: &std::rc::Rc<Self>) {
        if let Some(t) = self.timer.borrow_mut().take() {
            t.remove();
        }
        let me = std::rc::Rc::downgrade(self);
        let id = gtk::glib::timeout_add_local_once(SAVE_AFTER, move || {
            if let Some(me) = me.upgrade() {
                // (this timer is done: forgotten, not removed)
                me.timer.borrow_mut().take();
                me.write();
            }
        });
        *self.timer.borrow_mut() = Some(id);
    }

    /// Written now if they changed (the window closing).
    pub fn now(&self) {
        if let Some(t) = self.timer.borrow_mut().take() {
            t.remove();
        }
        self.write();
    }

    fn write(&self) {
        let scenes = self.scenes.borrow();
        if let Err(e) = save_if_changed(&self.path, &scenes, &mut self.last.borrow_mut()) {
            eprintln!("{}: {e}", tr("The scenes could not be saved"));
        }
    }
}

fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// The engine's source for `s` among the sources on offer now (a window: the app's window with this title, or its
/// first one). None when it is not there.
pub fn resolve_source(s: &SceneSource, list: &SourceList) -> Option<Value> {
    match s {
        SceneSource::Monitor { connector } => {
            list.monitors.iter().any(|m| &m.connector == connector).then(|| json!({"kind": "monitor", "connector": connector}))
        }
        SceneSource::Window { app_id, title } => {
            let of_app = || list.windows.iter().filter(|w| &w.app_id == app_id);
            of_app().find(|w| !title.is_empty() && &w.title == title).or_else(|| of_app().next()).map(|w| json!({"kind": "window", "id": w.id}))
        }
        SceneSource::Camera { node, .. } => list.cameras.iter().any(|c| &c.node == node).then(|| json!({"kind": "camera", "node": node})),
        // decoded off the window's thread: one not read yet is read now, in the background (it is there next time)
        SceneSource::Picture { file } => match crate::layer_images::picture_ready(Path::new(file)) {
            Ok(Some(p)) => Some(json!({"kind": "image", "path": p})),
            Ok(None) => {
                crate::layer_images::prepare_in_background(Path::new(file));
                None
            }
            Err(e) => {
                eprintln!("{e}");
                None
            }
        },
        SceneSource::NameTag { title, subtitle } => match crate::layer_images::name_tag(title, subtitle) {
            Ok(p) => Some(json!({"kind": "image", "path": p})),
            Err(e) => {
                eprintln!("{e}");
                None
            }
        },
        // a file that is there (it is decoded by the engine when the scene shows it)
        SceneSource::Media { file, looped } => Path::new(file).is_file().then(|| json!({"kind": "media", "path": file, "looped": looped})),
        SceneSource::Colour { rgba } => match crate::layer_images::colour(*rgba) {
            Ok(p) => Some(json!({"kind": "image", "path": p})),
            Err(e) => {
                eprintln!("{e}");
                None
            }
        },
        // a picture per format, drawn as the scene is resolved ([`resolve`]): no source of its own
        SceneSource::Captions { .. } => None,
    }
}

/// What a scene is resolved for: a recording (its captions show only what is said), or a preview (a sample line
/// while nobody speaks, so the person sees where they go). Each has its own pictures: a sample is never in a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Purpose {
    Record,
    Preview,
}

/// The captions layer `l` as the engine takes it in `formats`: a picture of the captions drawn for its place in each
/// format (wrapped to that place's width), each drawn in its format only; one picture, for every format, when only
/// 16:9 is made.
fn caption_layers(l: &SceneLayer, style: CaptionStyle, size: u32, formats: &[Format], purpose: Purpose) -> Result<Vec<Value>, String> {
    let alone = formats.len() <= 1;
    let formats = if formats.is_empty() { &[Format::Landscape][..] } else { formats };
    let mut out = Vec::with_capacity(formats.len());
    for &f in formats {
        let place = l.place_in(f);
        let spec = crate::caption_layer::Spec { purpose, format: f, width: place.width, height: place.height, size, style };
        let path = crate::caption_layer::picture(spec)?;
        let mut v = layer_json(l, json!({"kind": "image", "path": path}));
        if !alone {
            v["formats"] = json!([f.name()]);
        }
        out.push(v);
    }
    Ok(out)
}

/// What the engine would refuse in a layer (as it checks a scene), in English (translate with `tr`), None when it
/// takes it.
pub fn layer_problem(l: &SceneLayer) -> Option<&'static str> {
    if !cast_core::formats::place_fits(l.place, CANVAS) {
        return Some(n_("its place must be on the canvas and not empty"));
    }
    if l.places.vertical.is_some_and(|p| !cast_core::formats::place_fits(p, canvas_of(Format::Vertical))) {
        return Some(n_("its place in 9:16 must be on that canvas and not empty"));
    }
    if l.places.square.is_some_and(|p| !cast_core::formats::place_fits(p, canvas_of(Format::Square))) {
        return Some(n_("its place in 1:1 must be on that canvas and not empty"));
    }
    if l.crop.is_some_and(|c| c.width == 0 || c.height == 0) {
        return Some(n_("its crop must not be empty"));
    }
    if !(0.0..=1.0).contains(&l.opacity) {
        return Some(n_("its opacity goes from 0 to 1"));
    }
    None
}

/// A scene as the engine takes it, made in `formats` (16:9 and the ones a recording or a preview makes) for `purpose`,
/// or why it cannot be recorded now (a source that is not on offer, a layer the engine would refuse: named, so the
/// person knows which one to fix). A layer hidden, or in a hidden group, is not sent; a group is not either (each
/// layer goes with its own places).
pub fn resolve(scene: &SceneDef, list: &SourceList, formats: &[Format], purpose: Purpose) -> Result<Value, String> {
    // each format as it is drawn: its own arrangement where nobody laid it out
    let scene = &scene.arranged();
    let mut layers = Vec::new();
    for (_, l) in scene.layers.iter().enumerate().filter(|(i, _)| scene.shows(*i)) {
        if let Some(why) = layer_problem(l) {
            return Err(trf(
                "Scene \"{scene}\", layer \"{layer}\": {why}",
                &[("scene", scene.name.clone()), ("layer", l.title()), ("why", tr(why).to_string())],
            ));
        }
        if let SceneSource::Captions { style, size } = l.source {
            layers.extend(caption_layers(l, style, size, formats, purpose)?);
            continue;
        }
        // a picture says why it cannot be shown (too large: its size), or that it is being read (never on this thread)
        if let SceneSource::Picture { file } = &l.source {
            match crate::layer_images::picture_ready(Path::new(file)) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    crate::layer_images::prepare_in_background(Path::new(file));
                    return Err(trf("The picture \"{layer}\" is being read: it shows as soon as it is ready", &[("layer", l.title())]));
                }
                Err(why) => {
                    return Err(trf(
                        "Scene \"{scene}\", layer \"{layer}\": {why}",
                        &[("scene", scene.name.clone()), ("layer", l.title()), ("why", why)],
                    ))
                }
            }
        }
        let source = resolve_source(&l.source, list).ok_or_else(|| not_on_offer(l, &scene.name))?;
        layers.push(layer_json(l, source));
    }
    if layers.is_empty() {
        return Err(trf("The scene \"{name}\" has nothing in it", &[("name", scene.name.clone())]));
    }
    Ok(json!({"width": CANVAS.0, "height": CANVAS.1, "layers": layers}))
}

/// A layer as the engine takes it (its effects only when they change something).
pub fn layer_json(l: &SceneLayer, source: Value) -> Value {
    let mut v = json!({"source": source, "place": l.place, "opacity": l.opacity});
    if !l.places.is_empty() {
        v["places"] = json!(l.places);
    }
    if let Some(c) = l.crop {
        v["crop"] = json!(c);
    }
    if !l.trim.is_zero() {
        v["trim"] = json!(l.trim);
    }
    if l.rotation != 0.0 {
        v["rotation"] = json!(l.rotation);
    }
    if !l.mask.is_none() {
        v["mask"] = json!(l.mask);
    }
    if let Some(k) = l.chroma_key.filter(|k| k.on) {
        v["chroma_key"] = json!({"color": k.color, "tolerance": k.tolerance});
    }
    if let Some(c) = l.color.filter(|c| c.on && (c.temperature != 0.0 || c.contrast != 0.0)) {
        v["color"] = json!({"temperature": c.temperature, "contrast": c.contrast});
    }
    if let Some(b) = l.background_blur.filter(|b| b.on && b.strength > 0.0 && l.source.is_video()) {
        v["background_blur"] = json!({"strength": b.strength});
    }
    if l.only_focused && matches!(l.source, SceneSource::Window { .. }) {
        v["only_focused"] = json!(true);
    }
    v
}

/// What the person reads for a source.
pub fn source_name(s: &SceneSource) -> String {
    match s {
        SceneSource::Monitor { connector } => trf("Screen {name}", &[("name", connector.clone())]),
        SceneSource::Window { app_id, title } if title.is_empty() => app_id.clone(),
        SceneSource::Camera { node, name } => trf("Camera {name}", &[("name", if name.is_empty() { node.clone() } else { name.clone() })]),
        SceneSource::Picture { file } => crate::layer_images::file_name(file),
        SceneSource::NameTag { title, .. } => trf("Name tag · {name}", &[("name", title.clone())]),
        SceneSource::Captions { .. } => tr("Live captions").to_string(),
        SceneSource::Colour { rgba } => trf("Colour {colour}", &[("colour", colour_hex(*rgba))]),
        SceneSource::Media { file, .. } => crate::layer_images::file_name(file),
        SceneSource::Window { app_id, title } => format!("{app_id} · {title}"),
    }
}

/// A colour as the person reads and types it: `#RRGGBB`, and `#RRGGBBAA` when it is not opaque.
pub fn colour_hex(rgba: [u8; 4]) -> String {
    let [r, g, b, a] = rgba;
    if a == 255 {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    }
}

/// Where a captions layer goes when it is added, in each format: a band across the bottom (two lines of the design's
/// size), inside the safe margin.
pub fn caption_places() -> (Place, FormatPlaces) {
    let band = |canvas: (u32, u32), side: u32, h: u32| Place { x: side as i32, y: (canvas.1 - 64 - h) as i32, width: canvas.0 - 2 * side, height: h };
    let places = FormatPlaces { vertical: Some(band(canvas_of(Format::Vertical), 60, 260)), square: Some(band(canvas_of(Format::Square), 60, 180)) };
    (band(CANVAS, 160, 180), places)
}

/// How much of the 16:9 canvas a layer covers to count as whole (a screen or a background filling it).
const WHOLE_SHARE: f64 = 0.9;

/// The margin of the automatic arrangement's corners and edges, px of the format's canvas.
const ARRANGE_MARGIN: i32 = 40;

/// `w` × `h` scaled to fit in `bw` × `bh`, keeping its proportions.
fn fit_in(w: u32, h: u32, bw: u32, bh: u32) -> (u32, u32) {
    let s = (f64::from(bw) / f64::from(w.max(1))).min(f64::from(bh) / f64::from(h.max(1)));
    (((f64::from(w) * s).round() as u32).max(1), ((f64::from(h) * s).round() as u32).max(1))
}

impl SceneDef {
    /// Whether the person laid the scene out in format `f` (9:16 or 1:1): a layer other than the captions (which get
    /// their band in every format when added) has its own place there.
    pub fn laid_out_in(&self, f: Format) -> bool {
        self.layers.iter().any(|l| !matches!(l.source, SceneSource::Captions { .. }) && l.places.get(f).is_some())
    }

    /// The automatic arrangement of the scene in format `f` (9:16 or 1:1), one place per layer, when nobody laid it
    /// out there: rather than the 16:9 canvas letterboxed, each format its own, as the design shows them.
    /// - a layer covering the 16:9 canvas (90 % or more): a picture (a background) covers the whole canvas; the first
    ///   such screen, window or camera is the main one, as wide as the canvas at the top, in its own proportions (any
    ///   other one goes where the main one is);
    /// - every other screen, window or camera (an inset): in 9:16, under the main one, stacked, each as large as its
    ///   share of the room allows in its proportions, centred; in 1:1, in the bottom-right corner, 40 % of the width,
    ///   side by side to the left, 40 px from the edges;
    /// - a name tag: bottom-left, above the captions' band, at its 16:9 size (smaller if the canvas is narrower);
    /// - the captions: their own band (they always have it); any other picture: the 16:9 canvas fitted, as before.
    pub fn auto_places(&self, f: Format) -> Vec<Place> {
        let (cw, ch) = canvas_of(f);
        let (sw, sh) = CANVAS;
        let whole = |p: &Place| {
            let x0 = p.x.max(0) as f64;
            let y0 = p.y.max(0) as f64;
            let x1 = (f64::from(p.x) + f64::from(p.width)).min(f64::from(sw));
            let y1 = (f64::from(p.y) + f64::from(p.height)).min(f64::from(sh));
            (x1 - x0).max(0.0) * (y1 - y0).max(0.0) >= WHOLE_SHARE * f64::from(sw) * f64::from(sh)
        };
        let main = self.layers.iter().position(|l| l.source.is_video() && whole(&l.place));
        let main_place = main.map(|i| {
            let p = self.layers[i].place;
            let (w, h) = fit_in(p.width, p.height, cw, ch);
            Place { x: ((cw - w) / 2) as i32, y: 0, width: w, height: h }
        });
        let insets: Vec<usize> =
            (0..self.layers.len()).filter(|i| Some(*i) != main && self.layers[*i].source.is_video() && !whole(&self.layers[*i].place)).collect();
        let band = |l: &SceneLayer| l.places.get(f).unwrap_or_else(|| caption_places().1.get(f).unwrap_or(l.place_in(f)));
        let band_top = self.layers.iter().find(|l| matches!(l.source, SceneSource::Captions { .. })).map(|l| band(l).y);
        let m = ARRANGE_MARGIN;
        self.layers
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let p = l.place;
                match &l.source {
                    SceneSource::Captions { .. } => band(l),
                    SceneSource::NameTag { .. } => {
                        let (w, h) = fit_in(p.width, p.height, p.width.min(cw - 2 * m as u32), p.height);
                        let bottom = band_top.unwrap_or(ch as i32 - 64);
                        Place { x: m, y: (bottom - 24 - h as i32).max(0), width: w, height: h }
                    }
                    SceneSource::Picture { .. } | SceneSource::Colour { .. } | SceneSource::Media { .. } if whole(&p) => {
                        Place { x: 0, y: 0, width: cw, height: ch }
                    }
                    s if s.is_video() && whole(&p) => main_place.unwrap_or(Place { x: 0, y: 0, width: cw, height: ch }),
                    s if s.is_video() => {
                        let k = insets.iter().position(|j| *j == i).unwrap_or(0);
                        let n = insets.len().max(1) as u32;
                        if f == Format::Vertical {
                            let top = main_place.map_or(0, |mp| mp.y + mp.height as i32);
                            let room = (ch as i32 - top).max(1) as u32;
                            let slot = room / n;
                            let (w, h) = fit_in(p.width, p.height, cw, slot);
                            Place { x: ((cw - w) / 2) as i32, y: top + (slot * k as u32) as i32 + ((slot - h) / 2) as i32, width: w, height: h }
                        } else {
                            let (w, h) = fit_in(p.width, p.height, cw * 2 / 5, ch * 2 / 5);
                            let x = cw as i32 - m - (k as i32 + 1) * w as i32 - k as i32 * (m / 2);
                            Place { x: x.max(1 - w as i32), y: ch as i32 - m - h as i32, width: w, height: h }
                        }
                    }
                    _ => l.place_in(f),
                }
            })
            .collect()
    }

    /// The scene as it is drawn and recorded: in each of 9:16 and 1:1 where nobody laid it out, every layer without a
    /// place of its own there takes the automatic arrangement's ([`SceneDef::auto_places`]); laid out, as it is (a
    /// layer without a place there gets the 16:9 canvas fitted, as before).
    pub fn arranged(&self) -> SceneDef {
        let mut s = self.clone();
        for f in [Format::Vertical, Format::Square] {
            s.arrange(f, false);
        }
        s
    }

    /// Writes the automatic arrangement in format `f` into the layers: `all`, every layer's place there (the person
    /// asked for it); otherwise only when nobody laid the scene out there, and only the layers without a place there
    /// (the first edit in that format keeps what was shown).
    pub fn arrange(&mut self, f: Format, all: bool) {
        if f == Format::Landscape || (!all && self.laid_out_in(f)) {
            return;
        }
        let auto = self.auto_places(f);
        for (l, mut p) in self.layers.iter_mut().zip(auto) {
            if let Some(slot) = l.places.slot(f) {
                if all || slot.is_none() {
                    on_canvas(&mut p, canvas_of(f));
                    *slot = Some(p);
                }
            }
        }
    }
}

/// What `record.start` takes for a scene recording, and for each scene of the collection its index in it, or why it
/// was left out (a source not on offer when the recording started: the person approves the sources at the start, so
/// such a scene cannot go on the air in this recording).
pub type SceneStart = (Value, Vec<Result<usize, String>>);

/// The scene part of `record.start` for collection `c` (the scene on the air and every scene it may switch to; a
/// scene whose sources are not on offer is left out, with its reason). Nothing (None) when the collection records as
/// a single source.
pub fn start_params(c: &Collection, list: &SourceList) -> Result<Option<SceneStart>, String> {
    if c.is_single_source() {
        return Ok(None);
    }
    let on_air = c.current().ok_or_else(|| tr("There is no scene to record").to_string())?;
    let formats = c.formats_made();
    let first = resolve(on_air, list, &formats, Purpose::Record)?;
    let mut sent = Vec::new();
    let mut index = Vec::new();
    for s in &c.scenes {
        match resolve(s, list, &formats, Purpose::Record) {
            Ok(v) => {
                index.push(Ok(sent.len()));
                sent.push(v);
            }
            Err(why) => index.push(Err(why)),
        }
    }
    Ok(Some((json!({"scene": first, "collection": sent, "formats": c.format_names()}), index)))
}

/// Why layer `l` of scene `scene` cannot be recorded now (its source is not on offer), and where to set it right: a
/// media file gone is chosen again in the Scene editor (or its layer removed); another source is brought back.
fn not_on_offer(l: &SceneLayer, scene: &str) -> String {
    let args = [("source", l.title()), ("name", scene.to_string())];
    if matches!(l.source, SceneSource::Media { .. }) {
        trf("The file \"{source}\" of the scene \"{name}\" is not there any more: choose it again in the Scene editor, or remove the layer", &args)
    } else {
        trf("\"{source}\" of the scene \"{name}\" is not on offer now: bring it back, or change the layer in the Scene editor", &args)
    }
}

/// Why scene `s` would be left out of a recording started now (a layer the engine would refuse, a source not on
/// offer, nothing in it), or None: cheap enough for the Studio's column every second (no picture read, no caption
/// drawn). The same reasons [`resolve`] gives.
pub fn left_out_now(s: &SceneDef, list: &SourceList) -> Option<String> {
    let mut any = false;
    for (_, l) in s.layers.iter().enumerate().filter(|(i, _)| s.shows(*i)) {
        if let Some(why) = layer_problem(l) {
            return Some(trf(
                "Scene \"{scene}\", layer \"{layer}\": {why}",
                &[("scene", s.name.clone()), ("layer", l.title()), ("why", tr(why).to_string())],
            ));
        }
        any = true;
        let external = !matches!(
            l.source,
            SceneSource::Captions { .. } | SceneSource::Picture { .. } | SceneSource::NameTag { .. } | SceneSource::Colour { .. }
        );
        if external && resolve_source(&l.source, list).is_none() {
            return Some(not_on_offer(l, &s.name));
        }
    }
    (!any).then(|| trf("The scene \"{name}\" has nothing in it", &[("name", s.name.clone())]))
}

/// Where a layer goes for the design's quick placements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    Full,
    Left,
    Right,
    CornerBottomRight,
    CornerBottomLeft,
    CornerTopRight,
}

impl Placement {
    pub const ALL: [Placement; 6] =
        [Placement::Full, Placement::Left, Placement::Right, Placement::CornerBottomRight, Placement::CornerBottomLeft, Placement::CornerTopRight];

    /// The English name (translate with `tr` when shown).
    pub fn title(self) -> &'static str {
        match self {
            Placement::Full => n_("Whole canvas"),
            Placement::Left => n_("Left half"),
            Placement::Right => n_("Right half"),
            Placement::CornerBottomRight => n_("Bottom-right corner"),
            Placement::CornerBottomLeft => n_("Bottom-left corner"),
            Placement::CornerTopRight => n_("Top-right corner"),
        }
    }

    /// The place on the 16:9 canvas (a corner is a quarter of it, 32 px from the edges).
    pub fn rect(self) -> Place {
        self.rect_in(CANVAS)
    }

    /// The place on a `canvas` (a format's): a corner is a quarter of it, 32 px from the edges.
    pub fn rect_in(self, canvas: (u32, u32)) -> Place {
        Place::from(self.unsigned_in(canvas))
    }

    fn unsigned_in(self, canvas: (u32, u32)) -> Rect {
        let (w, h) = canvas;
        let (cw, ch, m) = (w / 4, h / 4, 32);
        match self {
            Placement::Full => Rect { x: 0, y: 0, width: w, height: h },
            Placement::Left => Rect { x: 0, y: 0, width: w / 2, height: h },
            Placement::Right => Rect { x: w / 2, y: 0, width: w / 2, height: h },
            Placement::CornerBottomRight => Rect { x: w - cw - m, y: h - ch - m, width: cw, height: ch },
            Placement::CornerBottomLeft => Rect { x: m, y: h - ch - m, width: cw, height: ch },
            Placement::CornerTopRight => Rect { x: w - cw - m, y: m, width: cw, height: ch },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MonitorInfo, WindowInfo};

    /// A scenes file written before (unsigned places) reads as it was, and a place past the left or the top (negative)
    /// is kept and written back as it is.
    #[test]
    fn places_written_before_read_the_same_and_negative_ones_are_kept() {
        let old = json!({"collections": {"work": {"scenes": [{"name": "A", "layers": [
            {"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 1408, "y": 778, "width": 480, "height": 270},
             "places": {"9:16": {"x": 0, "y": 656, "width": 1080, "height": 608}}},
            {"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": -300, "y": -100, "width": 480, "height": 270}}
        ]}]}}});
        let dir = std::env::temp_dir().join(format!("kalango-cast-scenes-signed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cenas.json");
        std::fs::write(&path, old.to_string()).unwrap();
        let loaded = load(&path);
        assert!(!loaded.unreadable && loaded.left_out == 0 && loaded.kept.is_none());
        let layers = &loaded.scenes.collections["work"].scenes[0].layers;
        assert_eq!(layers[0].place, Place { x: 1408, y: 778, width: 480, height: 270 });
        assert_eq!(layers[0].places.vertical, Some(Place { x: 0, y: 656, width: 1080, height: 608 }));
        assert_eq!(layers[1].place, Place { x: -300, y: -100, width: 480, height: 270 });
        save_to(&path, &loaded.scenes).unwrap();
        assert_eq!(load(&path).scenes, loaded.scenes);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The critic: a scenes file over 256 KiB was treated as unreadable (kept aside, the scenes started over), though a
    /// legitimate full one goes past that. Every collection full (16 scenes of 8 layers each, every effect, names as
    /// long as they may be) is read back whole.
    #[test]
    fn a_full_scenes_file_of_every_collection_is_read_back_whole() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-scenes-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cenas.json");
        let mut scenes = Scenes::default();
        for p in Profile::ALL {
            let mut c = Collection {
                scenes: Vec::new(),
                selected: 3,
                transition: TransitionKind::Fade,
                transition_ms: 400,
                formats: vec![],
                app_sounds: vec![],
            };
            for k in 0..MAX_SCENES {
                let mut sc =
                    SceneDef { name: format!("Cena {k} · abertura do episódio com a convidada e a tela"), layers: Vec::new(), groups: Vec::new() };
                for i in 0..MAX_LAYERS {
                    let mut l = full(SceneSource::Window {
                        app_id: "org.kalangoos.EditorDeTextoComUmNomeBemComprido".into(),
                        title: format!("Documento {i} — notas do episódio 42 sobre o borrow checker.md"),
                    });
                    l.name = Some("Camada com um nome tão longo quanto o app deixa escrever".into());
                    l.place = Place { x: 100 + i as i32, y: 50, width: 640, height: 360 };
                    l.crop = Some(Rect { x: 10, y: 10, width: 600, height: 300 });
                    l.trim = Edges { top: 1, right: 2, bottom: 3, left: 4 };
                    l.opacity = 0.75;
                    l.rotation = 12.5;
                    l.mask = Mask::Rect { radius: 24, feather: 6 };
                    l.chroma_key = Some(ChromaKey { on: true, color: [0, 255, 0], tolerance: 0.35 });
                    l.color = Some(ColorFix { on: true, temperature: -20.0, contrast: 15.0 });
                    l.background_blur = Some(BackgroundBlur { on: true, strength: 0.6 });
                    l.places = FormatPlaces {
                        vertical: Some(Place { x: 0, y: 200, width: 1080, height: 608 }),
                        square: Some(Place { x: 0, y: 236, width: 1080, height: 608 }),
                    };
                    sc.layers.push(l);
                }
                c.scenes.push(sc);
            }
            scenes.collections.insert(profile_key(p).to_string(), c);
        }
        save_to(&path, &scenes).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        eprintln!("every collection full: {size} bytes");
        assert!(size > 256 << 10, "a full file goes past the old limit: {size} bytes");
        assert!(size < MAX_FILE_BYTES / 2, "and well within the new one: {size} bytes");
        let loaded = load(&path);
        assert!(!loaded.unreadable && loaded.left_out == 0 && loaded.kept.is_none(), "read whole, nothing kept aside");
        assert_eq!(loaded.scenes, scenes);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_layer_with_effects_is_what_the_engine_takes_and_a_hidden_one_is_not_sent() {
        let mut l = full(SceneSource::Monitor { connector: "DP-1".into() });
        l.name = Some("Câmera · Marina".into());
        l.place = Placement::CornerBottomRight.rect();
        l.trim = Edges { top: 24, ..Edges::default() };
        l.rotation = 12.0;
        l.mask = Mask::Rect { radius: 6, feather: 2 };
        l.chroma_key = Some(ChromaKey { on: true, color: [0, 255, 0], tolerance: 0.32 });
        l.color = Some(ColorFix { on: false, temperature: -4.0, contrast: 6.0 });
        l.background_blur = Some(BackgroundBlur { on: true, strength: 0.45 });
        let mut hidden = full(SceneSource::Window { app_id: "org.gnome.TextEditor".into(), title: String::new() });
        hidden.visible = false;
        let scene = SceneDef::new("Câmera + tela", vec![hidden, l]);
        let v = resolve(&scene, &list(), &[Format::Landscape], Purpose::Record).expect("on offer");
        let layers = v["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 1, "the hidden window is not sent (nor captured)");
        assert!(layers[0].get("color").is_none(), "a filter turned off is not sent");
        assert!(layers[0].get("name").is_none() && layers[0].get("visible").is_none(), "the app's own fields stay in the app");
        assert_eq!(layers[0]["mask"], json!({"shape": "rect", "radius": 6, "feather": 2}));
        assert_eq!(layers[0]["background_blur"], json!({"strength": 0.45f32}), "only its strength: it is on");
        // the engine reads it as it is, and takes it
        let engine: cast_engine::scene::Scene = serde_json::from_value(v.clone()).expect("the engine reads the app's scene");
        engine.check().expect("the engine takes it");
        assert_eq!(serde_json::to_value(engine.layers[0].trim).unwrap()["top"], 24);
        assert_eq!(engine.layers[0].blur_strength(), Some(0.45), "the blur reaches the engine with its strength");
        // a blur turned off, or of no strength, is not sent (nothing is segmented)
        for b in [BackgroundBlur { on: false, strength: 0.45 }, BackgroundBlur { on: true, strength: 0.0 }] {
            let off = SceneLayer { background_blur: Some(b), ..scene.layers[1].clone() };
            assert!(layer_json(&off, json!({"kind": "monitor", "connector": "DP-1"})).get("background_blur").is_none(), "{b:?}");
        }
        // a camera's blur goes too; a picture's never (the engine refuses one), and loading drops it
        let mut cam = full(SceneSource::Camera { node: "kalango-test-cam".into(), name: "Câmera de teste".into() });
        cam.background_blur = Some(BackgroundBlur { on: true, strength: 1.0 });
        let v = resolve(&SceneDef::new("c", vec![cam]), &list(), &[Format::Landscape], Purpose::Record).unwrap();
        let engine: cast_engine::scene::Scene = serde_json::from_value(v.clone()).unwrap();
        engine.check().expect("the engine takes a camera's blur");
        assert_eq!(engine.layers[0].blur_strength(), Some(1.0));
        let mut pic = full(SceneSource::Picture { file: "/home/me/fundo.png".into() });
        pic.background_blur = Some(BackgroundBlur { on: true, strength: 0.5 });
        assert!(layer_json(&pic, json!({"kind": "image", "path": "/x.kci"})).get("background_blur").is_none());
        sanitize(&mut pic);
        assert_eq!(pic.background_blur, None);
        // the file keeps it whole (on, strength), and reads it back
        let kept: SceneLayer = serde_json::from_value(serde_json::to_value(&scene.layers[1]).unwrap()).unwrap();
        assert_eq!(kept.background_blur, Some(BackgroundBlur { on: true, strength: 0.45 }));
        // only hidden layers: nothing to record
        let mut none = scene.clone();
        none.layers.retain(|l| !l.visible);
        assert!(resolve(&none, &list(), &[Format::Landscape], Purpose::Record).is_err());
        // what the person typed out of range is brought back in
        let mut wild = full(SceneSource::Monitor { connector: "DP-1".into() });
        wild.rotation = f32::NAN;
        wild.color = Some(ColorFix { on: true, temperature: 500.0, contrast: -500.0 });
        wild.background_blur = Some(BackgroundBlur { on: true, strength: 7.0 });
        sanitize(&mut wild);
        assert_eq!((wild.rotation, wild.color.unwrap().temperature, wild.color.unwrap().contrast), (0.0, 100.0, -100.0));
        assert_eq!(wild.background_blur.map(|b| b.strength), Some(1.0));
        wild.background_blur = Some(BackgroundBlur { on: true, strength: f32::NAN });
        sanitize(&mut wild);
        assert_eq!(wild.background_blur.map(|b| b.strength), Some(BLUR_STRENGTH));
    }

    #[test]
    fn a_layers_places_in_the_other_formats_are_kept_brought_onto_their_canvases_and_reach_the_engine() {
        let mut l = SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(SceneSource::Monitor { connector: "DP-1".into() }) };
        // none of its own: the 16:9 canvas fitted, and nothing is sent for them (the engine fits it the same way)
        assert_eq!(l.place_in(Format::Square), Place { x: 792, y: 674, width: 270, height: 152 });
        assert!(layer_json(&l, json!({"kind": "monitor", "connector": "DP-1"})).get("places").is_none());
        // changed in 9:16: the fitted place becomes its own there, the 16:9 and the 1:1 ones stay as they were
        l.place_mut(Format::Vertical).y = 1500;
        assert_eq!(l.places.vertical, Some(Place { x: 792, y: 1500, width: 270, height: 152 }));
        assert_eq!(l.place_in(Format::Vertical), Place { x: 792, y: 1500, width: 270, height: 152 });
        assert_eq!((l.place, l.places.square), (Placement::CornerBottomRight.rect(), None));
        assert_eq!(l.place_in(Format::Square), Place { x: 792, y: 674, width: 270, height: 152 });
        l.place_mut(Format::Landscape).x = 1400;
        assert_eq!((l.place.x, l.places.vertical.unwrap().x), (1400, 792), "16:9 moved, 9:16 not");
        l.place_mut(Format::Landscape).x = 1408;
        // a quick placement in a format's canvas
        assert_eq!(Placement::CornerBottomRight.rect_in(canvas_of(Format::Vertical)), Place { x: 778, y: 1408, width: 270, height: 480 });
        // out of its canvas (a hand-edited file): brought onto it as the 16:9 one is
        l.places.square = Some(Place { x: 5000, y: 0, width: 400, height: 0 });
        assert_eq!(layer_problem(&l), Some("its place in 1:1 must be on that canvas and not empty"));
        sanitize(&mut l);
        assert_eq!(l.places.square, Some(Place { x: 1080 - 100, y: 0, width: 400, height: 1 }));
        assert_eq!(layer_problem(&l), None);
        // the engine reads them as the app sends them, and takes them
        let v = resolve(
            &SceneDef::new("Formatos", vec![full(SceneSource::Monitor { connector: "DP-1".into() }), l.clone()]),
            &list(),
            &[Format::Landscape],
            Purpose::Record,
        )
        .unwrap();
        assert_eq!(v["layers"][1]["places"]["9:16"], json!({"x": 792, "y": 1500, "width": 270, "height": 152}));
        let engine: cast_engine::scene::Scene = serde_json::from_value(v).expect("the engine reads the app's places");
        engine.check().expect("and takes them");
        assert_eq!(engine.layers[1].place_in(Format::Vertical, CANVAS), Place { x: 792, y: 1500, width: 270, height: 152 });
        // one without places: the engine fits it where the app's stage shows it
        let whole = full(SceneSource::Monitor { connector: "DP-1".into() });
        assert_eq!(engine.layers[0].place_in(Format::Vertical, CANVAS), whole.place_in(Format::Vertical));
        assert_eq!(whole.place_in(Format::Vertical), Place { x: 0, y: 656, width: 1080, height: 608 });
        // kept in the file and read back: a corner past the left kept (signed, as the 16:9 place's), a fraction rounded
        let text = json!({"collections": {"work": {"scenes": [{"name": "F", "layers": [{
            "source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1920, "height": 1080},
            "places": {"9:16": {"x": -30, "y": 400.4, "width": 1080, "height": 608}}
        }]}]}}});
        let path = scratch("cenas-formatos");
        std::fs::write(&path, text.to_string()).unwrap();
        let got = load(&path);
        assert_eq!(got.left_out, 0);
        assert_eq!(got.scenes.collections["work"].scenes[0].layers[0].places.vertical, Some(Place { x: -30, y: 400, width: 1080, height: 608 }));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The formats a collection records are kept with it, sent with the scene, and the engine takes the request; one
    /// screen whole with another format is recorded as a scene (its picture fitted there).
    #[test]
    fn a_collections_formats_are_kept_sent_and_taken_by_the_engine() {
        let mut c = Collection::starting_with(Some(mon("DP-1")));
        assert!(c.records(Format::Landscape) && !c.records(Format::Vertical));
        assert_eq!(start_params(&c, &list()).unwrap(), None, "16:9 alone: the single source as before");
        c.set_records(Format::Square, true);
        c.set_records(Format::Vertical, true);
        c.set_records(Format::Landscape, false);
        assert_eq!(c.formats, [Format::Vertical, Format::Square]);
        assert_eq!(c.format_names(), ["16:9", "9:16", "1:1"]);
        let (v, _) = start_params(&c, &list()).unwrap().expect("one screen in two more formats: a scene");
        assert_eq!(v["formats"], json!(["16:9", "9:16", "1:1"]));
        // what record.start gets, as the app sends it, is what the engine takes
        let cfg = crate::model::StartConfig {
            source: cast_core::Source::Monitor { connector: "DP-1".into() },
            path: "/home/me/Vídeos/Cast.mp4".into(),
            preset: Profile::Work.preset(),
            scene: Some(v),
            muted: false,
            app_audio: vec![cast_capture::AppSound { binary: "firefox".into(), name: "Firefox".into() }],
        };
        let o = cast_engine::rpc::parse_start(&cfg.to_params()).expect("the engine takes the app's request");
        assert_eq!(o.formats, [Format::Landscape, Format::Vertical, Format::Square]);
        assert_eq!(o.format_paths().len(), 2);
        assert_eq!(o.app_audio, cfg.app_audio, "the programs' sounds as the app sends them");
        c.set_records(Format::Square, false);
        assert_eq!(c.formats, [Format::Vertical]);
        // kept, and a hand-edited format that is not there is dropped alone
        let path = scratch("cenas-formatos-colecao");
        let mut s = Scenes::default();
        s.collections.insert("work".into(), c.clone());
        save_to(&path, &s).unwrap();
        assert_eq!(load(&path).scenes, s);
        let text = std::fs::read_to_string(&path).unwrap().replace("\"9:16\"", "\"9:16\", \"4:5\", \"16:9\"");
        std::fs::write(&path, text).unwrap();
        let got = load(&path);
        assert_eq!((got.left_out, got.scenes.collections["work"].formats.clone()), (0, vec![Format::Vertical]));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn list() -> SourceList {
        SourceList {
            monitors: vec![MonitorInfo { connector: "DP-1".into(), name: "Dell".into(), width: 1920, height: 1080, refresh_hz: 60.0 }],
            windows: vec![
                WindowInfo { id: 7, title: "notes".into(), app_id: "org.gnome.TextEditor".into() },
                WindowInfo { id: 9, title: "main.rs".into(), app_id: "org.gnome.TextEditor".into() },
            ],
            cameras: vec![crate::model::CameraInfo {
                node: "kalango-test-cam".into(),
                name: "Câmera de teste".into(),
                width: 640,
                height: 480,
                program: true,
            }],
        }
    }

    #[test]
    fn a_camera_a_picture_and_a_name_tag_go_to_the_engine_as_its_sources() {
        let cam = full(SceneSource::Camera { node: "kalango-test-cam".into(), name: "Câmera de teste".into() });
        assert_eq!(resolve_source(&cam.source, &list()), Some(json!({"kind": "camera", "node": "kalango-test-cam"})));
        assert_eq!(resolve_source(&SceneSource::Camera { node: "gone".into(), name: String::new() }, &list()), None, "a camera not there");
        let tag = SceneSource::NameTag { title: "Marina Duarte".into(), subtitle: "Oficina de Rust".into() };
        let v = resolve_source(&tag, &list()).expect("drawn");
        assert_eq!(v["kind"], "image");
        let path = std::path::PathBuf::from(v["path"].as_str().unwrap());
        let b = std::fs::read(&path).unwrap();
        assert_eq!((&b[..4], u32::from_le_bytes(b[4..8].try_into().unwrap())), (&b"KCI1"[..], crate::layer_images::TAG.0));
        assert_eq!(resolve_source(&tag, &list()), Some(v), "drawn once, the same file next time");
        assert_eq!(resolve_source(&SceneSource::Picture { file: "/no/such/picture.png".into() }, &list()), None);
        // one camera filling the canvas is a scene, not a single-source recording
        let c = Collection { scenes: vec![SceneDef::new("Cam", vec![cam])], ..Collection::starting_with(None) };
        assert!(!c.is_single_source());
        // kept and read back as written
        let s: SceneSource = serde_json::from_value(json!({"kind": "name_tag", "title": "A"})).unwrap();
        assert_eq!(s, SceneSource::NameTag { title: "A".into(), subtitle: String::new() });
    }

    fn mon(c: &str) -> SceneSource {
        SceneSource::Monitor { connector: c.into() }
    }

    #[test]
    fn a_plain_screen_records_as_before_and_a_real_scene_as_a_scene() {
        let c = Collection::starting_with(Some(mon("DP-1")));
        assert!(c.is_single_source());
        assert_eq!(start_params(&c, &list()).unwrap(), None, "one screen whole: the single source, at its own size");
        let mut pip = c.clone();
        pip.scenes[0].layers.push(SceneLayer {
            place: Placement::CornerBottomRight.rect(),
            ..full(SceneSource::Window { app_id: "org.gnome.TextEditor".into(), title: "main.rs".into() })
        });
        let (v, index) = start_params(&pip, &list()).unwrap().expect("a scene");
        assert_eq!(v["scene"]["width"], 1920);
        assert_eq!(v["scene"]["layers"][1]["source"], json!({"kind": "window", "id": 9}), "the window with that title");
        assert_eq!(v["scene"]["layers"][1]["place"], json!({"x": 1408, "y": 778, "width": 480, "height": 270}));
        assert_eq!(index, vec![Ok(0)]);
    }

    #[test]
    fn scenes_resolve_against_what_is_on_offer() {
        let mut c = Collection::starting_with(Some(mon("DP-1")));
        c.scenes.push(SceneDef {
            name: "Editor".into(),
            groups: Vec::new(),
            layers: vec![full(SceneSource::Window { app_id: "org.gnome.TextEditor".into(), title: "gone".into() })],
        });
        c.scenes.push(SceneDef::new("Outra tela", vec![full(mon("HDMI-1"))]));
        c.selected = 1;
        let (v, index) = start_params(&c, &list()).unwrap().expect("a scene");
        // a window whose title changed: the app's first window
        assert_eq!(v["scene"]["layers"][0]["source"], json!({"kind": "window", "id": 7}));
        // the monitor that is not plugged in is left out of what can be switched to
        assert_eq!(index[..2], [Ok(0), Ok(1)]);
        assert!(index[2].as_ref().unwrap_err().contains("HDMI-1"), "left out, and why: {index:?}");
        // the Studio says so before recording, with the same reason
        assert_eq!(c.scenes.iter().map(|s| left_out_now(s, &list())).collect::<Vec<_>>(), [None, None, index[2].clone().err()]);
        assert_eq!(v["collection"].as_array().unwrap().len(), 2);
        // and the scene on the air cannot be one that is not there
        c.selected = 2;
        assert!(start_params(&c, &list()).unwrap_err().contains("HDMI-1"));
        // nor an empty one
        c.scenes[2].layers.clear();
        assert!(start_params(&c, &list()).is_err());
    }

    #[test]
    fn scenes_are_kept_privately_and_what_is_odd_is_trimmed() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-cenas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cast").join("cenas.json");
        assert_eq!(load(&path).scenes, Scenes::default(), "nothing kept yet");
        let mut s = Scenes::default();
        let c = s.collection(Profile::Work, || Some(mon("DP-1")));
        c.scenes.push(SceneDef::new(c.new_name(), vec![]));
        c.transition = TransitionKind::Fade;
        save_to(&path, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load(&path).scenes, s);
        assert_eq!(s.collections["work"].scenes[1].name, trf("Scene {n}", &[("n", "2".into())]));
        // a hand-edited file: too many layers, a bad opacity, a long transition
        let mut odd = s.clone();
        let c = odd.collections.get_mut("work").unwrap();
        c.scenes[0].layers = vec![SceneLayer { opacity: 7.0, ..full(mon("DP-1")) }; MAX_LAYERS + 3];
        c.transition_ms = 99_999;
        save_to(&path, &odd).unwrap();
        let back = load(&path).scenes;
        let c = &back.collections["work"];
        assert_eq!(c.scenes[0].layers.len(), MAX_LAYERS);
        assert_eq!(c.scenes[0].layers[0].opacity, 1.0);
        assert_eq!(c.transition_ms, 5000);
        // not a plain file: ignored
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert_eq!(load(&path).scenes, Scenes::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kalango-cast-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("cenas.json")
    }

    #[test]
    fn a_value_out_of_range_is_brought_in_and_never_costs_the_other_scenes() {
        let path = scratch("cenas-leniente");
        // the critic's file: one layer at x −20 (made every scene the default "Tela" before)
        let text = json!({"collections": {"work": {"selected": 1, "transition": "fade", "transition_ms": 800, "scenes": [
            {"name": "Tela", "layers": [{"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": -20, "y": 0.6, "width": 1920, "height": 1080}}]},
            {"name": "Azul", "layers": [{"source": {"kind": "monitor", "connector": "HDMI-1"}, "place": {"x": 0, "y": 0, "width": 960, "height": 540}, "mask": {"shape": "rect", "radius": -3}}]},
        ]}}});
        std::fs::write(&path, text.to_string()).unwrap();
        let got = load(&path);
        let c = &got.scenes.collections["work"];
        assert_eq!(c.scenes.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Tela", "Azul"]);
        assert_eq!((c.selected, c.transition, c.transition_ms), (1, TransitionKind::Fade, 800));
        // (a corner past the left is a place now, kept as it is; a fraction is rounded)
        assert_eq!(c.scenes[0].layers[0].place, Place { x: -20, y: 1, width: 1920, height: 1080 });
        assert_eq!(c.scenes[1].layers[0].mask, Mask::Rect { radius: 0, feather: 0 });
        assert_eq!((got.unreadable, got.left_out, got.kept.clone(), got.message()), (false, 0, None, None), "nothing lost, nothing to say");
        // a layer that cannot be read at all: it alone is left out, the file as it was is kept aside, and said
        let text = text.to_string().replace("\"connector\":\"HDMI-1\"", "\"connector\":7");
        std::fs::write(&path, &text).unwrap();
        let got = load(&path);
        let c = &got.scenes.collections["work"];
        assert_eq!((c.scenes.len(), c.scenes[0].layers.len(), c.scenes[1].layers.len()), (2, 1, 0));
        assert_eq!(got.left_out, 1);
        let aside = path.with_file_name("cenas.json.invalido");
        assert_eq!(got.kept, Some(Ok(aside.clone())));
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), text, "kept as it was");
        assert_eq!(std::fs::metadata(&aside).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(got.message().unwrap().contains("cenas.json.invalido"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The critic's hostile file: a 6,000-character scene name was taken whole (a layer's was cut at 60). Every name
    /// (a scene's, a layer's, a group's) is kept as the rename field keeps it: one line, trimmed, at most
    /// [`MAX_NAME_CHARS`] characters; a blank scene name becomes its place in the list.
    #[test]
    fn names_from_a_hand_edited_file_are_kept_short_and_on_one_line() {
        let path = scratch("cenas-nomes");
        let long = "Á".repeat(6000);
        let layer =
            json!({"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1920, "height": 1080}, "name": long});
        let mut grouped = layer.clone();
        grouped["group"] = json!(1);
        let text = json!({"collections": {"work": {"scenes": [
            {"name": long, "layers": [grouped], "groups": [{"id": 1, "name": long}]},
            {"name": "  Linha 1\nLinha 2\t\u{7}  ", "layers": [layer]},
            {"name": " \n ", "layers": [layer]},
        ]}}});
        std::fs::write(&path, text.to_string()).unwrap();
        let got = load(&path);
        let c = &got.scenes.collections["work"];
        assert_eq!(c.scenes[0].name, "Á".repeat(MAX_NAME_CHARS), "cut at 60 characters (not bytes)");
        assert_eq!(c.scenes[0].layers[0].name.as_deref(), Some("Á".repeat(MAX_NAME_CHARS).as_str()));
        assert_eq!(c.scenes[0].groups[0].name, "Á".repeat(MAX_NAME_CHARS));
        assert_eq!(c.scenes[1].name, "Linha 1 Linha 2", "one line, trimmed");
        assert_eq!(c.scenes[2].name, trf("Scene {n}", &[("n", "3".into())]), "blank: its place in the list");
        assert_eq!((got.unreadable, got.left_out), (false, 0), "nothing left out: only names cut");
        // what the rename field keeps is the same
        assert_eq!(short_name(&format!("  {}  ", "x".repeat(70))), "x".repeat(60));
        assert_eq!(short_name("a\u{0}b"), "a b");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The critic: in 9:16 and 1:1 a scene nobody laid out there showed the 16:9 canvas letterboxed, while the design
    /// shows each format its own arrangement. The design's "Câmera + tela": the screen whole, the camera in a corner,
    /// a name tag and the captions.
    #[test]
    fn a_scene_nobody_laid_out_in_a_format_gets_its_own_arrangement_there() {
        let camera =
            SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(SceneSource::Camera { node: "cam".into(), name: String::new() }) };
        let tag = SceneLayer {
            place: Place { x: 48, y: 860, width: 480, height: 96 },
            ..full(SceneSource::NameTag { title: "Marina".into(), subtitle: String::new() })
        };
        let (place, places) = caption_places();
        let captions = SceneLayer { place, places, ..full(SceneSource::Captions { style: CaptionStyle::Band, size: CAPTION_SIZE }) };
        let scene = SceneDef::new("Câmera + tela", vec![full(mon("DP-1")), camera, tag, captions.clone()]);
        assert!(!scene.laid_out_in(Format::Vertical) && !scene.laid_out_in(Format::Square), "the captions' band is not a layout");
        // 9:16: the screen as wide as the canvas at the top, the camera under it, the tag above the captions' band
        let v = scene.auto_places(Format::Vertical);
        assert_eq!(v[0], Place { x: 0, y: 0, width: 1080, height: 608 });
        assert_eq!(v[1], Place { x: 0, y: 960, width: 1080, height: 608 }, "under the screen, as large as it fits");
        assert_eq!(v[2], Place { x: 40, y: 1596 - 24 - 96, width: 480, height: 96 });
        assert_eq!(v[3], captions.places.vertical.unwrap());
        // 1:1: the screen at the top, the camera in the bottom-right corner, 40 % wide
        let q = scene.auto_places(Format::Square);
        assert_eq!(q[0], Place { x: 0, y: 0, width: 1080, height: 608 });
        assert_eq!(q[1], Place { x: 1080 - 40 - 432, y: 1080 - 40 - 243, width: 432, height: 243 });
        // what is drawn and recorded: those places, every one on its canvas; 16:9 untouched
        let a = scene.arranged();
        for (l, (pv, pq)) in a.layers.iter().zip(v.iter().zip(&q)) {
            assert_eq!((l.places.vertical, l.places.square), (Some(*pv), Some(*pq)));
            assert!(layer_problem(l).is_none());
        }
        assert!(a.layers.iter().zip(&scene.layers).all(|(x, y)| x.place == y.place));
        let mut two_layers = SceneDef::new("Câmera + tela", scene.layers[..2].to_vec());
        two_layers.layers[1].source = SceneSource::Camera { node: "kalango-test-cam".into(), name: String::new() };
        let sent = resolve(&two_layers, &list(), &Format::ALL, Purpose::Preview).unwrap();
        assert_eq!(sent["layers"][1]["places"]["9:16"], json!({"x": 0, "y": 960, "width": 1080, "height": 608}), "sent as drawn");
        // laid out in 9:16 (a layer moved there): kept as it is, a layer without a place there fitted as before; 1:1
        // still its arrangement
        let mut laid = scene.clone();
        laid.layers[0].places.vertical = Some(Place { x: 0, y: 200, width: 1080, height: 608 });
        let a = laid.arranged();
        assert_eq!(a.layers[0].places.vertical, Some(Place { x: 0, y: 200, width: 1080, height: 608 }));
        assert_eq!(a.layers[1].places.vertical, None, "fitted, as before");
        assert_eq!(a.layers[1].places.square, Some(q[1]));
        // the first edit there writes what was shown (arrange); "Arrange automatically" writes it over a layout
        let mut first = scene.clone();
        first.arrange(Format::Vertical, false);
        assert_eq!(first.layers[1].places.vertical, Some(v[1]));
        assert_eq!(first.layers[1].places.square, None, "only the format edited");
        laid.arrange(Format::Vertical, true);
        assert_eq!(laid.layers[0].places.vertical, Some(v[0]), "the person's layout replaced when asked");
        // two cameras: stacked under the screen in 9:16, side by side in 1:1
        let mut two = scene.clone();
        two.layers.insert(
            2,
            SceneLayer { place: Placement::CornerBottomLeft.rect(), ..full(SceneSource::Camera { node: "cam2".into(), name: String::new() }) },
        );
        let v = two.auto_places(Format::Vertical);
        assert!(v[1].y >= 608 && v[2].y >= v[1].y + v[1].height as i32, "stacked: {:?} {:?}", v[1], v[2]);
        let q = two.auto_places(Format::Square);
        assert!(q[2].x + (q[2].width as i32) <= q[1].x, "side by side: {:?} {:?}", q[1], q[2]);
    }

    /// A captions layer goes to the engine as a picture of the captions per format made, drawn for its place there and
    /// drawn in that format alone (one picture for all when only 16:9 is made); the engine takes it, even in a scene of
    /// eight layers; a recording's pictures are not a preview's.
    #[test]
    fn the_captions_go_as_a_picture_per_format_drawn_for_its_place_there() {
        let (place, places) = caption_places();
        let captions = SceneLayer { place, places, ..full(SceneSource::Captions { style: CaptionStyle::Band, size: CAPTION_SIZE }) };
        let mut layers = vec![full(mon("DP-1")); MAX_LAYERS - 1];
        layers.push(captions.clone());
        let scene = SceneDef::new("Aula", layers);
        let all = Format::ALL.to_vec();
        let v = resolve(&scene, &list(), &all, Purpose::Record).unwrap();
        let sent = v["layers"].as_array().unwrap();
        assert_eq!(sent.len(), MAX_LAYERS - 1 + 3, "one picture per format");
        for (k, f) in Format::ALL.into_iter().enumerate() {
            let l = &sent[MAX_LAYERS - 1 + k];
            assert_eq!(l["formats"], json!([f.name()]));
            assert_eq!(l["source"]["kind"], "image");
            // drawn the size of its place there
            let path = PathBuf::from(l["source"]["path"].as_str().unwrap());
            let (w, h) = cast_core::picture::check(&path).unwrap();
            let p = captions.place_in(f);
            assert_eq!((w, h), (p.width, p.height), "{f:?}");
        }
        let engine: cast_engine::scene::Scene = serde_json::from_value(v.clone()).expect("the engine reads it");
        engine.check().expect("eight layers in each format: taken");
        // only 16:9: one picture, drawn in every format
        let one = resolve(&scene, &list(), &[Format::Landscape], Purpose::Record).unwrap();
        let last = one["layers"].as_array().unwrap().last().unwrap().clone();
        assert!(last.get("formats").is_none());
        // a preview's pictures are others (they show a sample while nobody speaks)
        let preview = resolve(&scene, &list(), &[Format::Landscape], Purpose::Preview).unwrap();
        assert_ne!(preview["layers"].as_array().unwrap().last().unwrap()["source"], last["source"]);
        assert_eq!(source_name(&captions.source), tr("Live captions"));
        // as kept in the file, and an odd size brought into range
        let back: SceneLayer = serde_json::from_value(json!({"source": {"kind": "captions"}, "place": place})).unwrap();
        assert_eq!(back.source, SceneSource::Captions { style: CaptionStyle::Band, size: CAPTION_SIZE });
        let mut big = SceneLayer { source: SceneSource::Captions { style: CaptionStyle::Outline, size: 900 }, ..back };
        sanitize(&mut big);
        assert_eq!(big.source, SceneSource::Captions { style: CaptionStyle::Outline, size: *CAPTION_SIZES.end() });
    }

    /// Groups are kept with their scene (an older file without them still reads, an odd group is left out alone and the
    /// file kept aside), never reach the engine, and a hidden group's layers are not sent nor drawn.
    #[test]
    fn groups_are_kept_and_a_hidden_groups_layers_are_not_sent() {
        let path = scratch("cenas-grupos");
        let mut s = Scenes::default();
        let c = s.collection(Profile::Work, || Some(mon("DP-1")));
        let scene = &mut c.scenes[0];
        scene.layers.push(SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(mon("DP-1")) });
        scene.layers.push(full(SceneSource::Window { app_id: "org.gnome.TextEditor".into(), title: "notes".into() }));
        let g = crate::groups::group(scene, &[1, 2], "Grupo · Tela".into()).unwrap();
        save_to(&path, &s).unwrap();
        let got = load(&path);
        assert_eq!(got.scenes, s, "kept as they were");
        assert_eq!(got.left_out, 0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"groups\"") && text.contains("\"group\": 1"), "{text}");
        let mut scene = got.scenes.collections["work"].scenes[0].clone();
        let sent = |sc: &SceneDef| resolve(sc, &list(), &[Format::Landscape], Purpose::Record).unwrap()["layers"].as_array().unwrap().len();
        assert_eq!(sent(&scene), 3);
        let v = resolve(&scene, &list(), &[Format::Landscape], Purpose::Record).unwrap();
        assert!(v["layers"].as_array().unwrap().iter().all(|l| l.get("group").is_none()), "the engine never hears of groups");
        scene.groups[0].visible = false;
        assert_eq!(sent(&scene), 1, "the hidden group's two layers are not sent");
        assert!(!scene.drawn_layers()[1].visible && scene.layers[1].visible, "drawn hidden, its own eye kept");
        // an older file (no groups), and a hand-edited one: an odd group, an odd membership
        let old = json!({"collections": {"work": {"scenes": [{"name": "Tela", "layers": [{"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1920, "height": 1080}}]}]}}});
        std::fs::write(&path, old.to_string()).unwrap();
        let got = load(&path);
        assert_eq!((got.left_out, got.scenes.collections["work"].scenes[0].groups.len()), (0, 0));
        let odd = json!({"collections": {"work": {"scenes": [{"name": "Tela", "groups": [{"id": g, "name": "G"}, {"id": "x"}], "layers": [
            {"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 1920, "height": 1080}, "group": g},
            {"source": {"kind": "monitor", "connector": "DP-1"}, "place": {"x": 0, "y": 0, "width": 960, "height": 540}, "group": "um"},
        ]}]}}});
        std::fs::write(&path, odd.to_string()).unwrap();
        let got = load(&path);
        let sc = &got.scenes.collections["work"].scenes[0];
        assert_eq!(sc.layers.len(), 2, "both layers kept");
        assert_eq!((sc.layers[0].group, sc.layers[1].group), (Some(g), None));
        assert_eq!(sc.groups.len(), 1);
        assert_eq!(got.left_out, 2, "the odd group and the odd membership");
        assert!(got.kept.is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_unreadable_scenes_file_is_kept_aside_and_never_over_an_earlier_copy() {
        let path = scratch("cenas-ilegivel");
        std::fs::write(&path, "{\"collections\": {\"work\": ").unwrap();
        let got = load(&path);
        assert!(got.unreadable);
        assert_eq!(got.scenes, Scenes::default());
        let first = path.with_file_name("cenas.json.invalido");
        assert_eq!(got.kept, Some(Ok(first.clone())));
        assert!(got.message().unwrap().contains("cenas.json.invalido"));
        // the app then saves its scenes in place: the copy aside stays as it was
        let mut s = Scenes::default();
        s.collection(Profile::Work, || Some(mon("DP-1")));
        save_to(&path, &s).unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{\"collections\": {\"work\": ");
        assert_eq!(load(&path).scenes, s);
        // another unreadable file later: a second copy, the first one untouched
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path).kept, Some(Ok(path.with_file_name("cenas.json.invalido.2"))));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "{\"collections\": {\"work\": ");
        assert_eq!(std::fs::read_to_string(path.with_file_name("cenas.json.invalido.2")).unwrap(), "not json");
        // nothing there yet: nothing to say
        assert_eq!(load(&path.with_file_name("nada.json")), Loaded::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn scenes_are_written_only_when_they_changed() {
        let path = scratch("cenas-escritas");
        let mut s = Scenes::default();
        s.collection(Profile::Work, || Some(mon("DP-1")));
        let mut last = None;
        assert!(save_if_changed(&path, &s, &mut last).unwrap(), "the first time");
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        for _ in 0..5 {
            assert!(!save_if_changed(&path, &s, &mut last).unwrap(), "the same scenes: not written again");
        }
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);
        s.collections.get_mut("work").unwrap().transition = TransitionKind::Cut;
        assert!(save_if_changed(&path, &s, &mut last).unwrap(), "changed: written");
        assert_eq!(load(&path).scenes, s);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_layer_the_engine_would_refuse_is_named_and_a_kept_one_is_brought_onto_the_canvas() {
        // the critic's file: a resize left a layer at x 2026, off the canvas
        let mut bad = SceneLayer { place: Place { x: 2026, y: 100, width: 480, height: 270 }, ..full(mon("DP-1")) };
        bad.name = Some("Canto".into());
        let scene = SceneDef::new("Câmera + tela", vec![full(mon("DP-1")), bad.clone()]);
        let why = resolve(&scene, &list(), &[Format::Landscape], Purpose::Record).unwrap_err();
        assert!(why.contains("Câmera + tela") && why.contains("Canto"), "which scene and which layer: {why}");
        assert_eq!(layer_problem(&bad), Some("its place must be on the canvas and not empty"));
        // kept (a file, an edit): on the canvas, a quarter of it at least, and then the engine takes it
        sanitize(&mut bad);
        assert_eq!(bad.place, Place { x: 1920 - 120, y: 100, width: 480, height: 270 });
        assert_eq!(layer_problem(&bad), None);
        let mut low = SceneLayer {
            place: Place { x: 0, y: 5000, width: 16, height: 16 },
            crop: Some(Rect { x: 0, y: 0, width: 0, height: 9 }),
            ..full(mon("DP-1"))
        };
        assert_eq!(layer_problem(&low), Some("its place must be on the canvas and not empty"));
        sanitize(&mut low);
        assert_eq!((low.place.y, low.crop), (1080 - 4, None));
        let v = resolve(&SceneDef::new("S", vec![bad, low]), &list(), &[Format::Landscape], Purpose::Record).expect("taken");
        let engine: cast_engine::scene::Scene = serde_json::from_value(v).expect("the engine reads it");
        engine.check().expect("and takes it");
    }

    #[test]
    fn the_source_picked_replaces_the_scenes_screen_never_its_background_or_camera() {
        let pic = || full(SceneSource::Picture { file: "/x/fundo.png".into() });
        let cam = SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(SceneSource::Camera { node: "cam".into(), name: String::new() }) };
        let mut s = SceneDef::new("Camadas", vec![pic(), full(mon("DP-1")), cam.clone()]);
        s.set_base(mon("HDMI-1"));
        assert_eq!(s.layers.iter().map(|l| l.source.clone()).collect::<Vec<_>>(), [pic().source, mon("HDMI-1"), cam.source.clone()]);
        // no screen yet: whole, above the background, under the camera
        let mut s = SceneDef::new("Fundo", vec![pic(), cam.clone()]);
        s.set_base(mon("DP-1"));
        assert_eq!(s.layers.iter().map(|l| l.source.clone()).collect::<Vec<_>>(), [pic().source, mon("DP-1"), cam.source]);
        assert_eq!(s.layers[1].place, Placement::Full.rect());
        let mut empty = SceneDef::new("Nada", vec![]);
        empty.set_base(mon("DP-1"));
        assert_eq!(empty.layers, vec![full(mon("DP-1"))]);
    }

    #[test]
    fn placements_and_transitions_are_what_the_engine_takes() {
        assert_eq!(Placement::Full.rect(), Place { x: 0, y: 0, width: 1920, height: 1080 });
        assert_eq!(Placement::Right.rect(), Place { x: 960, y: 0, width: 960, height: 1080 });
        assert_eq!(Placement::CornerTopRight.rect(), Place { x: 1408, y: 32, width: 480, height: 270 });
        assert_eq!(TransitionKind::Cut.to_json(320), json!({"kind": "cut"}));
        // what the Studio says of it is its real length
        assert!(TransitionKind::Fade.label(800).ends_with("800 ms") && TransitionKind::Fade.motion(800).starts_with("800 ms"));
        assert!(!TransitionKind::Cut.label(800).contains("ms") && !TransitionKind::Cut.motion(800).contains("800"));
        assert_eq!(TransitionKind::Slide.to_json(320), json!({"kind": "slide", "ms": 320}));
    }

    /// A media file gone, or a window closed: the scene says so before Record (the Studio's column) and at Record in the
    /// same words, saying where to set it right.
    #[test]
    fn a_source_gone_says_where_to_set_it_right() {
        let gone =
            SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(SceneSource::Media { file: "/no/such/sumiu.mp4".into(), looped: true }) };
        let scene = SceneDef::new("Cena 2", vec![gone]);
        let before = left_out_now(&scene, &SourceList::default()).expect("said before Record");
        let said = trf(
            "The file \"{source}\" of the scene \"{name}\" is not there any more: choose it again in the Scene editor, or remove the layer",
            &[("source", "sumiu.mp4".to_string()), ("name", "Cena 2".to_string())],
        );
        assert_eq!(before, said);
        assert_eq!(resolve(&scene, &SourceList::default(), &[Format::Landscape], Purpose::Record).unwrap_err(), before, "the same at Record");
        let window = SceneSource::Window { app_id: "org.lab.Gone".into(), title: "Gone".into() };
        let scene = SceneDef::new("Aula", vec![full(window)]);
        let why = left_out_now(&scene, &SourceList::default()).expect("a window closed");
        let said = trf(
            "\"{source}\" of the scene \"{name}\" is not on offer now: bring it back, or change the layer in the Scene editor",
            &[("source", scene.layers[0].title()), ("name", "Aula".to_string())],
        );
        assert_eq!(why, said);
    }

    /// A media file's layer: kept as its file (playing in a loop unless said otherwise), sent to the engine as the file
    /// to play, only while it is there; the engine takes it, with its sound on a track of its own named after it.
    #[test]
    fn a_media_layer_is_its_file_played() {
        let dir = cast_core::testing::path("kalango-cast-app-media-layer");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("vinheta.mkv");
        std::fs::write(&file, b"not decoded here").unwrap();
        let s = SceneSource::Media { file: file.to_string_lossy().into_owned(), looped: true };
        assert_eq!(
            serde_json::from_value::<SceneSource>(json!({"kind": "media", "file": "/x/a.mp4"})).unwrap(),
            SceneSource::Media { file: "/x/a.mp4".into(), looped: true }
        );
        assert!(!s.is_video() && !s.is_screen());
        assert_eq!(source_name(&s), "vinheta.mkv");
        assert_eq!(resolve_source(&s, &SourceList::default()), Some(json!({"kind": "media", "path": file, "looped": true})));
        assert_eq!(resolve_source(&SceneSource::Media { file: "/no/such/file.mkv".into(), looped: false }, &SourceList::default()), None);
        // the engine takes the app's scene with it, and records its sound on a track of its own
        let layer = SceneLayer { place: Placement::CornerBottomRight.rect(), ..full(s.clone()) };
        let scene = SceneDef::new("Vinheta", vec![full(SceneSource::Colour { rgba: [0, 0, 0, 255] }), layer]);
        let v = resolve(&scene, &SourceList::default(), &[Format::Landscape], Purpose::Record).unwrap();
        let cfg = crate::model::StartConfig {
            source: cast_core::Source::Monitor { connector: "DP-1".into() },
            path: "/home/me/Vídeos/Cast.mp4".into(),
            preset: Profile::Work.preset(),
            scene: Some(json!({"scene": v, "collection": [v]})),
            muted: false,
            app_audio: Vec::new(),
        };
        let o = cast_engine::rpc::parse_start(&cfg.to_params()).expect("the engine takes a media layer");
        let scene = o.scene.as_ref().unwrap();
        assert_eq!(scene.layers[1].source, cast_core::Source::Media { path: file.clone(), looped: true });
        assert_eq!(left_out_now(&SceneDef::new("x", vec![full(s)]), &SourceList::default()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A colour layer: kept as its colour, sent to the engine as a tiny picture of that colour (every pixel, its
    /// transparency too) with the layer's own mask for its shape; a background goes under everything and fills each
    /// format's canvas, the other shapes go on top in the middle; nothing of it waits for the compositor.
    #[test]
    fn a_colour_layer_is_a_tiny_picture_shaped_by_its_mask() {
        let rgba = [0x12, 0x9a, 0xff, 0x80];
        let s = SceneSource::Colour { rgba };
        assert_eq!(serde_json::to_value(&s).unwrap(), json!({"kind": "colour", "rgba": [0x12, 0x9a, 0xff, 0x80]}));
        assert_eq!(
            serde_json::from_value::<SceneSource>(json!({"kind": "colour", "rgba": [1, 2, 3, 4]})).unwrap(),
            SceneSource::Colour { rgba: [1, 2, 3, 4] }
        );
        assert!(!s.is_video() && !s.is_screen());
        assert_eq!(source_name(&s), trf("Colour {colour}", &[("colour", "#129AFF80".to_string())]));
        assert_eq!(colour_hex([0x12, 0x9a, 0xff, 0xff]), "#129AFF");
        // the picture: KCI, tiny, every pixel the colour
        let v = resolve_source(&s, &SourceList::default()).expect("a colour needs nothing on offer");
        assert_eq!(v["kind"], "image");
        let path = PathBuf::from(v["path"].as_str().unwrap());
        let bytes = std::fs::read(&path).unwrap();
        let side = crate::layer_images::COLOUR_SIDE;
        assert_eq!(&bytes[..4], b"KCI1");
        assert_eq!((u32::from_le_bytes(bytes[4..8].try_into().unwrap()), u32::from_le_bytes(bytes[8..12].try_into().unwrap())), (side, side));
        assert_eq!(bytes.len(), 12 + (side * side * 4) as usize);
        assert!(bytes[12..].chunks(4).all(|p| p == rgba), "every pixel the colour, with its transparency");
        assert_eq!(cast_core::picture::check(&path), Ok((side, side)), "the engine takes it");
        // the shapes it starts as
        let (bottom, bg) = Shape::Background.layer(rgba);
        assert!(bottom && bg.place == Placement::Full.rect() && bg.mask.is_none());
        let (bottom, round) = Shape::Rounded.layer(rgba);
        assert!(!bottom && round.mask == Mask::Rect { radius: 32, feather: 0 });
        let (_, circle) = Shape::Ellipse.layer(rgba);
        assert_eq!(circle.mask, Mask::Ellipse { feather: 0 });
        assert_eq!((circle.place.width, circle.place.height), (360, 360));
        assert_eq!(circle.place.x + circle.place.width as i32 / 2, CANVAS.0 as i32 / 2, "in the middle");
        for shape in Shape::ALL {
            assert_eq!(layer_problem(&shape.layer(rgba).1), None, "{shape:?}");
        }
        // in a scene: resolved with nothing on offer, its shape as the engine's mask; a background fills 9:16 too
        let scene = SceneDef::new("Cor", vec![bg.clone(), round.clone()]);
        let sent = resolve(&scene, &SourceList::default(), &[Format::Landscape, Format::Vertical], Purpose::Record).unwrap();
        let layers = sent["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 2);
        assert!(layers.iter().all(|l| l["source"]["kind"] == "image"));
        assert_eq!(layers[1]["mask"], json!({"shape": "rect", "radius": 32, "feather": 0}));
        assert_eq!(
            layers[0]["places"]["9:16"],
            json!({"x": 0, "y": 0, "width": canvas_of(Format::Vertical).0, "height": canvas_of(Format::Vertical).1})
        );
        assert_eq!(left_out_now(&scene, &SourceList::default()), None, "nothing to wait for");
    }
}
