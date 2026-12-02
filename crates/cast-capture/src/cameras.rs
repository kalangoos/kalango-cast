//! Cameras: the video sources PipeWire offers (`media.class` "Video/Source": the cameras PipeWire, libcamera or V4L2
//! expose, and programs' virtual cameras), found in PipeWire's registry.
//!
//! **Looking never opens a camera.** A node with a device behind it is only read from the registry (asking a V4L2 node
//! for its formats or its controls opens the device). Only a program's own stream (a node with no device behind it) is
//! asked for the size it offers, which the PipeWire server answers from its own copy of what that program said. A
//! camera's size is 0 × 0 when it cannot be known without opening it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cast_core::{tr, trf};
use pipewire as pw;
use pw::spa;
use pw::types::ObjectType;
use serde::Serialize;
use spa::param::format::FormatProperties;
use spa::param::ParamType;
use spa::pod::{ChoiceValue, Value};
use spa::utils::result::AsyncSeq;
use spa::utils::{Choice, ChoiceEnum};

use crate::CaptureError;

/// How long a look at PipeWire may take.
const LOOK_TIMEOUT: Duration = Duration::from_secs(3);

/// A camera, as `sources.list` tells it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Camera {
    /// PipeWire's `node.name`: what a camera source names.
    pub node: String,
    /// What people call it (`node.description`, else `node.nick`, else its node's name).
    pub name: String,
    /// The size it gives, when known without opening it (0 × 0 otherwise).
    pub width: u32,
    pub height: u32,
}

/// A camera's node as it is now, for its capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraNode {
    pub id: u32,
    /// Never reused (ids are): the capture is linked to this very node, or to nothing.
    pub serial: u64,
    pub name: String,
}

/// One video source of the registry.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    id: u32,
    serial: Option<u64>,
    node: String,
    name: String,
    /// A device is behind it (a camera of the system): never asked anything.
    device: bool,
}

/// A registry node as a video source, from its properties (`get`); None when it is not one.
fn found_from<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> Option<Found> {
    if get("media.class") != Some("Video/Source") {
        return None;
    }
    let node = get("node.name").filter(|n| !n.is_empty())?.to_string();
    let name = ["node.description", "node.nick"].iter().find_map(|k| get(k).filter(|v| !v.trim().is_empty())).unwrap_or(&node).to_string();
    Some(Found {
        id,
        serial: get("object.serial").and_then(|s| s.parse().ok()),
        device: get("device.id").is_some() || get("object.path").is_some(),
        node,
        name,
    })
}

/// The size a format (an `EnumFormat` or a `Format` param) says: fixed, or the default of a choice.
fn pod_size(pod: &spa::pod::Pod) -> Option<(u32, u32)> {
    let (_, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(pod.as_bytes()).ok()?;
    let Value::Object(obj) = value else { return None };
    let prop = obj.properties.iter().find(|p| p.key == FormatProperties::VideoSize.as_raw())?;
    let r = match &prop.value {
        Value::Rectangle(r) => *r,
        Value::Choice(ChoiceValue::Rectangle(Choice(_, choice))) => match choice {
            ChoiceEnum::None(r) => *r,
            ChoiceEnum::Range { default, .. }
            | ChoiceEnum::Step { default, .. }
            | ChoiceEnum::Enum { default, .. }
            | ChoiceEnum::Flags { default, .. } => *default,
        },
        _ => return None,
    };
    (r.width > 0 && r.height > 0).then_some((r.width, r.height))
}

/// The last sequence number the core answered.
type Answered = Cell<Option<AsyncSeq>>;

/// Runs the loop until the core answers `seq` (everything asked before it was answered) or the time is up.
fn wait_for(mainloop: &pw::main_loop::MainLoopRc, done: &Answered, seq: AsyncSeq, deadline: Instant) -> Result<(), CaptureError> {
    while done.get() != Some(seq) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(CaptureError(tr("PipeWire did not answer in time").into()));
        }
        mainloop.loop_().iterate(left.min(Duration::from_millis(100)));
    }
    Ok(())
}

/// Sizes by node id.
type Sizes = HashMap<u32, (u32, u32)>;

/// The video sources of the registry, with the size of those that are programs' streams when `sizes` (by node id).
fn look(sizes: bool) -> Result<(Vec<Found>, Sizes), CaptureError> {
    pw::init();
    let deadline = Instant::now() + LOOK_TIMEOUT;
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let found: Rc<RefCell<Vec<Found>>> = Rc::default();
    let done: Rc<Answered> = Rc::default();
    let _globals = {
        let found = found.clone();
        registry
            .add_listener_local()
            .global(move |g| {
                if g.type_ != ObjectType::Node {
                    return;
                }
                let Some(props) = g.props else { return };
                if let Some(f) = found_from(g.id, |k| props.get(k)) {
                    found.borrow_mut().push(f);
                }
            })
            .register()
    };
    let _core = {
        let done = done.clone();
        core.add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE {
                    done.set(Some(seq));
                }
            })
            .register()
    };
    // every global is announced before the core answers this
    let seq = core.sync(0)?;
    wait_for(&mainloop, &done, seq, deadline)?;
    let found = found.borrow().clone();
    let sizes_by_id: Rc<RefCell<Sizes>> = Rc::default();
    if sizes {
        // only programs' streams: the server answers from what the program said (no device is behind it)
        let mut asked = Vec::new();
        for f in found.iter().filter(|f| !f.device) {
            let global = pw::registry::GlobalObject::<&spa::utils::dict::DictRef> {
                id: f.id,
                permissions: pw::permissions::PermissionFlags::R,
                type_: ObjectType::Node,
                version: 3,
                props: None,
            };
            let Ok(node) = registry.bind::<pw::node::Node, _>(&global) else { continue };
            let (id, sizes_by_id) = (f.id, sizes_by_id.clone());
            let listener = node
                .add_listener_local()
                .param(move |_, kind, _, _, param| {
                    if kind == ParamType::EnumFormat {
                        if let Some(size) = param.and_then(pod_size) {
                            sizes_by_id.borrow_mut().entry(id).or_insert(size);
                        }
                    }
                })
                .register();
            node.enum_params(0, Some(ParamType::EnumFormat), 0, u32::MAX);
            asked.push((node, listener));
        }
        if !asked.is_empty() {
            let seq = core.sync(0)?;
            wait_for(&mainloop, &done, seq, deadline)?;
        }
    }
    let sizes = sizes_by_id.borrow().clone();
    Ok((found, sizes))
}

/// The cameras PipeWire offers now (see the module's notes: none is opened).
pub fn list() -> Result<Vec<Camera>, CaptureError> {
    let (found, sizes) = look(true)?;
    let mut out: Vec<Camera> = found
        .into_iter()
        .map(|f| {
            let (width, height) = sizes.get(&f.id).copied().unwrap_or((0, 0));
            Camera { node: f.node, name: f.name, width, height }
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
    out.dedup_by(|a, b| a.node == b.node);
    Ok(out)
}

/// The camera whose `node.name` is `node`, as it is now (read from the registry only), or why there is none.
pub fn find(node: &str) -> Result<CameraNode, CaptureError> {
    let (found, _) = look(false)?;
    found
        .into_iter()
        .find(|f| f.node == node)
        .and_then(|f| Some(CameraNode { id: f.id, serial: f.serial?, name: f.name }))
        .ok_or_else(|| CaptureError(trf("The camera {name} is not connected", &[("name", node.to_string())])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spa::pod::serialize::PodSerializer;
    use spa::pod::{Object, Property, PropertyFlags};
    use spa::utils::{ChoiceFlags, Rectangle, SpaTypes};

    fn props<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
        move |k| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| *v)
    }

    #[test]
    fn only_video_sources_are_cameras_and_devices_are_told_apart() {
        // a camera of the system, as WirePlumber's V4L2 monitor makes it
        let v4l2 = [
            ("object.serial", "53"),
            ("object.path", "v4l2:/dev/video0"),
            ("device.id", "43"),
            ("node.description", "EMEET SmartCam S600 (V4L2)"),
            ("node.name", "v4l2_input.pci-0000_30_00.4-usb-0_2.3.1_1.0"),
            ("node.nick", "EMEET SmartCam S600"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        let f = found_from(53, props(&v4l2)).unwrap();
        assert_eq!(f.name, "EMEET SmartCam S600 (V4L2)");
        assert_eq!((f.serial, f.device), (Some(53), true), "never asked anything");
        // a program's stream (a test camera, a virtual camera): no device behind it
        let program =
            [("object.serial", "721"), ("node.name", "kalango-test-cam"), ("node.description", "Câmera de teste"), ("media.class", "Video/Source")];
        let f = found_from(92, props(&program)).unwrap();
        assert_eq!((f.node.as_str(), f.name.as_str(), f.device), ("kalango-test-cam", "Câmera de teste", false));
        // the name falls back to the nick, then to the node's name
        assert_eq!(found_from(1, props(&[("node.name", "cam"), ("node.nick", "Nick"), ("media.class", "Video/Source")])).unwrap().name, "Nick");
        assert_eq!(found_from(1, props(&[("node.name", "cam"), ("node.description", " "), ("media.class", "Video/Source")])).unwrap().name, "cam");
        // not a video source, or nameless: not a camera
        assert_eq!(found_from(1, props(&[("node.name", "mic"), ("media.class", "Audio/Source")])), None);
        assert_eq!(found_from(1, props(&[("node.name", "screen"), ("media.class", "Stream/Output/Video")])), None);
        assert_eq!(found_from(1, props(&[("node.name", ""), ("media.class", "Video/Source")])), None);
        assert_eq!(found_from(1, props(&[("media.class", "Video/Source")])), None);
    }

    fn size_pod(value: Value) -> Vec<u8> {
        let obj = Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties: vec![Property { key: FormatProperties::VideoSize.as_raw(), flags: PropertyFlags::empty(), value }],
        };
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)).unwrap().0.into_inner()
    }

    #[test]
    fn a_formats_size_is_read_fixed_or_as_its_default() {
        let rect = |width, height| Rectangle { width, height };
        let fixed = size_pod(Value::Rectangle(rect(640, 480)));
        assert_eq!(pod_size(spa::pod::Pod::from_bytes(&fixed).unwrap()), Some((640, 480)));
        let range = size_pod(Value::Choice(ChoiceValue::Rectangle(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range { default: rect(1280, 720), min: rect(1, 1), max: rect(4096, 4096) },
        ))));
        assert_eq!(pod_size(spa::pod::Pod::from_bytes(&range).unwrap()), Some((1280, 720)));
        // the capture's own offer reads the same way
        let ours = crate::video::video_format_pod(spa::param::video::VideoFormat::YUY2, None);
        assert_eq!(pod_size(spa::pod::Pod::from_bytes(&ours).unwrap()), Some((1920, 1080)));
        let empty = size_pod(Value::Rectangle(rect(0, 480)));
        assert_eq!(pod_size(spa::pod::Pod::from_bytes(&empty).unwrap()), None);
        let other = size_pod(Value::Int(3));
        assert_eq!(pod_size(spa::pod::Pod::from_bytes(&other).unwrap()), None);
    }
}
