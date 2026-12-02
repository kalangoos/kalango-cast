//! The scenes the person builds: per profile, a collection of scenes, each a stack of layers (a monitor or an app's
//! window, where it goes on a 1920 × 1080 canvas, what of it shows, how opaque), the scene that starts on the air and
//! the transition used to switch. Kept in a private file of the person's. A window is kept by its app (and title):
//! the compositor's window ids change from one session to the next, so a scene is resolved against the sources on
//! offer when a recording starts.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cast_core::i18n::n_;
use cast_core::{tr, trf, Rect};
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
}

/// One layer of a scene.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneLayer {
    pub source: SceneSource,
    pub place: Rect,
    #[serde(default)]
    pub crop: Option<Rect>,
    #[serde(default = "opaque")]
    pub opacity: f32,
}

fn opaque() -> f32 {
    1.0
}

/// A scene: its name and its layers, bottom to top.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneDef {
    pub name: String,
    pub layers: Vec<SceneLayer>,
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
}

fn default_transition() -> TransitionKind {
    TransitionKind::Slide
}

fn default_ms() -> u32 {
    320
}

/// A layer that fills the canvas with `source`.
pub fn full(source: SceneSource) -> SceneLayer {
    SceneLayer { source, place: Rect { x: 0, y: 0, width: CANVAS.0, height: CANVAS.1 }, crop: None, opacity: 1.0 }
}

impl Collection {
    /// A collection with one scene showing `source` whole (a profile's start, before the person builds scenes).
    pub fn starting_with(source: Option<SceneSource>) -> Collection {
        Collection {
            scenes: vec![SceneDef { name: tr("Screen").to_string(), layers: source.map(full).into_iter().collect() }],
            selected: 0,
            transition: default_transition(),
            transition_ms: default_ms(),
        }
    }

    /// The scene on the air, kept in range.
    pub fn current(&self) -> Option<&SceneDef> {
        self.scenes.get(self.selected.min(self.scenes.len().saturating_sub(1)))
    }

    /// Whether this collection records as a plain single source (one scene, one opaque layer filling the canvas,
    /// nothing cropped): then the recording keeps the source's own size, as before scenes.
    pub fn is_single_source(&self) -> bool {
        self.scenes.len() == 1 && self.scenes[0].layers.len() == 1 && self.scenes[0].layers[0] == full(self.scenes[0].layers[0].source.clone())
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

/// The scenes kept (none when the file is missing, not a plain file of a sane size, or not ours).
pub fn load_from(path: &Path) -> Scenes {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Scenes::default() };
    if !meta.is_file() || meta.len() > 256 << 10 {
        return Scenes::default();
    }
    let mut s: Scenes = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    // what the engine would refuse is trimmed here (a hand-edited file)
    for c in s.collections.values_mut() {
        c.scenes.truncate(MAX_SCENES);
        for sc in &mut c.scenes {
            sc.layers.truncate(MAX_LAYERS);
            for l in &mut sc.layers {
                l.opacity = if l.opacity.is_finite() { l.opacity.clamp(0.0, 1.0) } else { 1.0 };
            }
        }
        c.transition_ms = c.transition_ms.min(5000);
    }
    s
}

/// Keeps the scenes in a private file (written aside, then put in place).
pub fn save_to(path: &Path, scenes: &Scenes) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let body = serde_json::to_vec_pretty(scenes).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(&body)?;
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
    }
}

/// A scene as the engine takes it, or why it cannot be recorded now (a source that is not on offer).
pub fn resolve(scene: &SceneDef, list: &SourceList) -> Result<Value, String> {
    if scene.layers.is_empty() {
        return Err(trf("The scene \"{name}\" has nothing in it", &[("name", scene.name.clone())]));
    }
    let mut layers = Vec::new();
    for l in &scene.layers {
        let source = resolve_source(&l.source, list).ok_or_else(|| {
            trf("\"{source}\" of the scene \"{name}\" is not on offer now", &[("source", source_name(&l.source)), ("name", scene.name.clone())])
        })?;
        let mut v = json!({"source": source, "place": l.place, "opacity": l.opacity});
        if let Some(c) = l.crop {
            v["crop"] = json!(c);
        }
        layers.push(v);
    }
    Ok(json!({"width": CANVAS.0, "height": CANVAS.1, "layers": layers}))
}

/// What the person reads for a source.
pub fn source_name(s: &SceneSource) -> String {
    match s {
        SceneSource::Monitor { connector } => trf("Screen {name}", &[("name", connector.clone())]),
        SceneSource::Window { app_id, title } if title.is_empty() => app_id.clone(),
        SceneSource::Window { app_id, title } => format!("{app_id} · {title}"),
    }
}

/// The scene part of `record.start` for collection `c` (the scene on the air and every scene it may switch to; a
/// scene whose sources are not on offer is left out) and, for each scene of the collection, its index in what is
/// sent (None: left out). Nothing (None) when the collection records as a single source.
/// What `record.start` takes for a scene recording, and each scene's index in it.
pub type SceneStart = (Value, Vec<Option<usize>>);

pub fn start_params(c: &Collection, list: &SourceList) -> Result<Option<SceneStart>, String> {
    if c.is_single_source() {
        return Ok(None);
    }
    let on_air = c.current().ok_or_else(|| tr("There is no scene to record").to_string())?;
    let first = resolve(on_air, list)?;
    let mut sent = Vec::new();
    let mut index = Vec::new();
    for s in &c.scenes {
        match resolve(s, list) {
            Ok(v) => {
                index.push(Some(sent.len()));
                sent.push(v);
            }
            Err(_) => index.push(None),
        }
    }
    Ok(Some((json!({"scene": first, "collection": sent}), index)))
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

    /// The place on the canvas (a corner is a quarter of it, 32 px from the edges).
    pub fn rect(self) -> Rect {
        let (w, h) = CANVAS;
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

    fn list() -> SourceList {
        SourceList {
            monitors: vec![MonitorInfo { connector: "DP-1".into(), name: "Dell".into(), width: 1920, height: 1080, refresh_hz: 60.0 }],
            windows: vec![
                WindowInfo { id: 7, title: "notes".into(), app_id: "org.gnome.TextEditor".into() },
                WindowInfo { id: 9, title: "main.rs".into(), app_id: "org.gnome.TextEditor".into() },
            ],
        }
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
        assert_eq!(index, vec![Some(0)]);
    }

    #[test]
    fn scenes_resolve_against_what_is_on_offer() {
        let mut c = Collection::starting_with(Some(mon("DP-1")));
        c.scenes.push(SceneDef {
            name: "Editor".into(),
            layers: vec![full(SceneSource::Window { app_id: "org.gnome.TextEditor".into(), title: "gone".into() })],
        });
        c.scenes.push(SceneDef { name: "Outra tela".into(), layers: vec![full(mon("HDMI-1"))] });
        c.selected = 1;
        let (v, index) = start_params(&c, &list()).unwrap().expect("a scene");
        // a window whose title changed: the app's first window
        assert_eq!(v["scene"]["layers"][0]["source"], json!({"kind": "window", "id": 7}));
        // the monitor that is not plugged in is left out of what can be switched to
        assert_eq!(index, vec![Some(0), Some(1), None]);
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
        assert_eq!(load_from(&path), Scenes::default(), "nothing kept yet");
        let mut s = Scenes::default();
        let c = s.collection(Profile::Work, || Some(mon("DP-1")));
        c.scenes.push(SceneDef { name: c.new_name(), layers: vec![] });
        c.transition = TransitionKind::Fade;
        save_to(&path, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_from(&path), s);
        assert_eq!(s.collections["work"].scenes[1].name, trf("Scene {n}", &[("n", "2".into())]));
        // a hand-edited file: too many layers, a bad opacity, a long transition
        let mut odd = s.clone();
        let c = odd.collections.get_mut("work").unwrap();
        c.scenes[0].layers = vec![SceneLayer { opacity: 7.0, ..full(mon("DP-1")) }; MAX_LAYERS + 3];
        c.transition_ms = 99_999;
        save_to(&path, &odd).unwrap();
        let back = load_from(&path);
        let c = &back.collections["work"];
        assert_eq!(c.scenes[0].layers.len(), MAX_LAYERS);
        assert_eq!(c.scenes[0].layers[0].opacity, 1.0);
        assert_eq!(c.transition_ms, 5000);
        // not a plain file: ignored
        let _ = std::fs::remove_file(&path);
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert_eq!(load_from(&path), Scenes::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn placements_and_transitions_are_what_the_engine_takes() {
        assert_eq!(Placement::Full.rect(), Rect { x: 0, y: 0, width: 1920, height: 1080 });
        assert_eq!(Placement::Right.rect(), Rect { x: 960, y: 0, width: 960, height: 1080 });
        assert_eq!(Placement::CornerTopRight.rect(), Rect { x: 1408, y: 32, width: 480, height: 270 });
        assert_eq!(TransitionKind::Cut.to_json(320), json!({"kind": "cut"}));
        assert_eq!(TransitionKind::Slide.to_json(320), json!({"kind": "slide", "ms": 320}));
    }
}
