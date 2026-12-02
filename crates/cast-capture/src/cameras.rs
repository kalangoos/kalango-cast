//! Cameras: the video sources PipeWire offers (`media.class` "Video/Source") that are cameras, found in PipeWire's
//! registry: a device's, or a program's that says it is one (`media.role` "Camera": a virtual camera). Any other video
//! source (a screencast, a portal's stream of another program) is no camera: it is never listed nor captured as one.
//!
//! A node is a device's only on what its program cannot forge: the `client.id` the PipeWire server gives every object
//! (the client that made it) is the one of the V4L2 or libcamera video device the node names (`device.id`): the
//! session manager that found the device made both. A program that names a real device in its own node is still a
//! program's camera, and the person is told so.
//!
//! **A camera is one node, by its serial.** Several nodes may share a `node.name`: the one the person approves is
//! resolved once, when they are asked (refused when the name is not one camera's), and its capture is linked to that
//! node's serial (never reused) or to nothing; it is never looked up by name again.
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
    /// A program's camera (a virtual one), not a device's: the person is told so.
    pub program: bool,
    /// Its node's serial (never reused): what an approval holds the capture to.
    #[serde(skip)]
    pub serial: u64,
}

/// A camera's node as it is now, for its capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraNode {
    pub id: u32,
    /// Never reused (ids are): the capture is linked to this very node, or to nothing.
    pub serial: u64,
    pub name: String,
}

/// One video source of the registry, as its properties say.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Found {
    id: u32,
    serial: Option<u64>,
    node: String,
    name: String,
    /// The device it says is behind it (checked against the registry's video devices).
    device_id: Option<u32>,
    /// The client that made it, as the PipeWire server says (no program can set it).
    client_id: Option<u32>,
    /// It says it is a camera.
    camera_role: bool,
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
        device_id: get("device.id").and_then(|d| d.parse().ok()),
        client_id: get("client.id").and_then(|c| c.parse().ok()),
        camera_role: get("media.role") == Some("Camera"),
        node,
        name,
    })
}

/// A video device of the registry: its id and the client that made it (the session manager).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoDevice {
    id: u32,
    client_id: u32,
}

/// What a video source is: a device's camera (the video device it names, one of `devices`, was made by the same client
/// as the node: the server's `client.id`, which no program sets), a program's camera (it says it is one), or no camera
/// at all (a screencast, another program's stream): None.
fn origin(f: &Found, devices: &[VideoDevice]) -> Option<Origin> {
    let made_with_its_device = match (f.device_id, f.client_id) {
        (Some(d), Some(c)) => devices.iter().any(|v| v.id == d && v.client_id == c),
        _ => false,
    };
    if made_with_its_device {
        Some(Origin::Device)
    } else if f.camera_role {
        Some(Origin::Program)
    } else {
        None
    }
}

/// Where a camera comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Device,
    Program,
}

/// A registry device as a video device (a camera's, made by the session manager's V4L2 or libcamera monitor), with the
/// client that made it; None for any other device.
fn video_device<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> Option<VideoDevice> {
    let camera_api = matches!(get("device.api"), Some("v4l2" | "libcamera"))
        || get("object.path").is_some_and(|p| p.starts_with("v4l2:") || p.starts_with("libcamera:"));
    if get("media.class") != Some("Video/Device") || !camera_api {
        return None;
    }
    Some(VideoDevice { id, client_id: get("client.id")?.parse().ok()? })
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

/// The cameras of the registry, with the size of those that are programs' streams when `sizes` (by node id).
fn look(sizes: bool) -> Result<(Vec<(Found, Origin)>, Sizes), CaptureError> {
    pw::init();
    let deadline = Instant::now() + LOOK_TIMEOUT;
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let found: Rc<RefCell<Vec<Found>>> = Rc::default();
    let devices: Rc<RefCell<Vec<VideoDevice>>> = Rc::default();
    let done: Rc<Answered> = Rc::default();
    let _globals = {
        let (found, devices) = (found.clone(), devices.clone());
        registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                if g.type_ == ObjectType::Device {
                    if let Some(d) = video_device(g.id, |k| props.get(k)) {
                        devices.borrow_mut().push(d);
                    }
                } else if g.type_ == ObjectType::Node {
                    if let Some(f) = found_from(g.id, |k| props.get(k)) {
                        found.borrow_mut().push(f);
                    }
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
    // only cameras: a device's, or a program's that says it is one
    let devices = devices.borrow().clone();
    let found: Vec<(Found, Origin)> = found.borrow().iter().filter_map(|f| origin(f, &devices).map(|o| (f.clone(), o))).collect();
    let sizes_by_id: Rc<RefCell<Sizes>> = Rc::default();
    if sizes {
        // only programs' streams: the server answers from what the program said (no device is behind it)
        let mut asked = Vec::new();
        for (f, _) in found.iter().filter(|(_, o)| *o == Origin::Program) {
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

/// A camera as it is listed (none without a serial: it could not be held to its node).
fn camera(f: Found, origin: Origin, (width, height): (u32, u32)) -> Option<Camera> {
    Some(Camera { serial: f.serial?, node: f.node, name: f.name, width, height, program: origin == Origin::Program })
}

/// The cameras PipeWire offers now, one per name, for people to choose from (see the module's notes: none is opened).
pub fn list() -> Result<Vec<Camera>, CaptureError> {
    let (found, sizes) = look(true)?;
    let mut out: Vec<Camera> = found
        .into_iter()
        .filter_map(|(f, o)| {
            let size = sizes.get(&f.id).copied().unwrap_or((0, 0));
            camera(f, o, size)
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.node.cmp(&b.node)));
    out.dedup_by(|a, b| a.node == b.node);
    Ok(out)
}

/// Every camera PipeWire offers now, each node apart (several may share a name), for an approval to resolve one.
pub fn all() -> Result<Vec<Camera>, CaptureError> {
    let (found, _) = look(false)?;
    Ok(found.into_iter().filter_map(|(f, o)| camera(f, o, (0, 0))).collect())
}

/// The one camera called `node` among `cameras` (what the person is asked about, and what is captured), or why none
/// is taken: none of that name, or several (which one would be recorded could not be told). `shown`: the name as the
/// person reads it.
pub fn the_one<'c>(cameras: &'c [Camera], node: &str, shown: &str) -> Result<&'c Camera, CaptureError> {
    let mut named = cameras.iter().filter(|c| c.node == node);
    match (named.next(), named.next()) {
        (Some(c), None) => Ok(c),
        (None, _) => Err(CaptureError(trf("The camera {name} is not connected", &[("name", shown.to_string())]))),
        (Some(_), Some(_)) => Err(CaptureError(trf(
            "Several cameras are called {name}: none is taken (which one would be recorded could not be told)",
            &[("name", shown.to_string())],
        ))),
    }
}

/// The camera node of serial `serial` (resolved when the person approved camera `node`), still a camera now, or why
/// not: gone, it is never another of the same name.
pub fn by_serial(serial: u64, node: &str) -> Result<CameraNode, CaptureError> {
    let (found, _) = look(false)?;
    found
        .into_iter()
        .find(|(f, _)| f.serial == Some(serial))
        .map(|(f, _)| CameraNode { id: f.id, serial, name: f.name })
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
    fn only_cameras_are_cameras_and_devices_are_told_apart() {
        // a camera of the system, as WirePlumber's V4L2 monitor makes it (its device 43 is a video device, both made by
        // client 35, the session manager)
        let device = [("object.serial", "43"), ("client.id", "35"), ("device.api", "v4l2"), ("media.class", "Video/Device")];
        let devices = [video_device(43, props(&device)).unwrap()];
        assert_eq!(devices[0], VideoDevice { id: 43, client_id: 35 });
        let v4l2 = [
            ("object.serial", "53"),
            ("object.path", "v4l2:/dev/video0"),
            ("client.id", "35"),
            ("device.id", "43"),
            ("node.description", "EMEET SmartCam S600 (V4L2)"),
            ("node.name", "v4l2_input.pci-0000_30_00.4-usb-0_2.3.1_1.0"),
            ("node.nick", "EMEET SmartCam S600"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        let f = found_from(53, props(&v4l2)).unwrap();
        assert_eq!(f.name, "EMEET SmartCam S600 (V4L2)");
        assert_eq!(f.serial, Some(53));
        assert_eq!(origin(&f, &devices), Some(Origin::Device), "never asked anything");
        // no other device is a camera's: a sound card, a video device of another kind, one without a client
        assert_eq!(video_device(48, props(&[("client.id", "35"), ("device.api", "alsa"), ("media.class", "Audio/Device")])), None);
        assert_eq!(video_device(49, props(&[("client.id", "35"), ("device.api", "other"), ("media.class", "Video/Device")])), None);
        assert_eq!(video_device(50, props(&[("device.api", "v4l2"), ("media.class", "Video/Device")])), None);
        let libcamera = [("client.id", "35"), ("object.path", "libcamera:/base/soc/i2c0/imx219"), ("media.class", "Video/Device")];
        assert_eq!(video_device(51, props(&libcamera)), Some(VideoDevice { id: 51, client_id: 35 }));
        // a program that copies the real device's id (and its path, its name, its role) into its own node: the server
        // says another client made it, so it is a program's camera, and the person is told so
        let forged = [
            ("object.serial", "900"),
            ("object.path", "v4l2:/dev/video0"),
            ("client.id", "120"),
            ("device.id", "43"),
            ("node.description", "EMEET SmartCam S600 (V4L2)"),
            ("node.name", "v4l2_input.forged"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        assert_eq!(origin(&found_from(90, props(&forged)).unwrap(), &devices), Some(Origin::Program));
        let no_client =
            [("object.serial", "901"), ("device.id", "43"), ("node.name", "x"), ("media.class", "Video/Source"), ("media.role", "Camera")];
        assert_eq!(origin(&found_from(91, props(&no_client)).unwrap(), &devices), Some(Origin::Program));
        let copies = [("object.serial", "902"), ("client.id", "120"), ("node.name", "y"), ("device.id", "43"), ("media.class", "Video/Source")];
        assert_eq!(origin(&found_from(92, props(&copies)).unwrap(), &devices), None, "not made with the device, and no camera by role");
        // a program's camera (a test camera, a virtual camera): it says it is one, no device behind it
        let program = [
            ("object.serial", "721"),
            ("node.name", "kalango-test-cam"),
            ("node.description", "Câmera de teste"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        let f = found_from(92, props(&program)).unwrap();
        assert_eq!((f.node.as_str(), f.name.as_str()), ("kalango-test-cam", "Câmera de teste"));
        assert_eq!(origin(&f, &devices), Some(Origin::Program));
        // another program's video stream (a screencast, a portal's): no camera, whatever device it names that is no
        // video device of the registry
        let screencast = [("object.serial", "800"), ("node.name", "gnome-shell-screencast"), ("media.class", "Video/Source")];
        assert_eq!(origin(&found_from(80, props(&screencast)).unwrap(), &devices), None);
        let claims = [
            ("object.serial", "801"),
            ("node.name", "fake"),
            ("device.id", "99"),
            ("object.path", "v4l2:/dev/video9"),
            ("media.class", "Video/Source"),
        ];
        assert_eq!(origin(&found_from(81, props(&claims)).unwrap(), &devices), None, "device 99 is no video device");
        // the name falls back to the nick, then to the node's name
        assert_eq!(found_from(1, props(&[("node.name", "cam"), ("node.nick", "Nick"), ("media.class", "Video/Source")])).unwrap().name, "Nick");
        assert_eq!(found_from(1, props(&[("node.name", "cam"), ("node.description", " "), ("media.class", "Video/Source")])).unwrap().name, "cam");
        // not a video source, or nameless: not a camera
        assert_eq!(found_from(1, props(&[("node.name", "mic"), ("media.class", "Audio/Source")])), None);
        assert_eq!(found_from(1, props(&[("node.name", "screen"), ("media.class", "Stream/Output/Video")])), None);
        assert_eq!(found_from(1, props(&[("node.name", ""), ("media.class", "Video/Source")])), None);
        assert_eq!(found_from(1, props(&[("media.class", "Video/Source")])), None);
        // a camera without a serial could not be held to its node: not listed
        let f = found_from(5, props(&[("node.name", "cam"), ("media.class", "Video/Source"), ("media.role", "Camera")])).unwrap();
        assert_eq!(camera(f, Origin::Program, (0, 0)), None);
    }

    #[test]
    fn a_camera_is_one_node_or_none() {
        let cam = |node: &str, serial: u64| Camera { node: node.into(), name: node.into(), width: 0, height: 0, program: true, serial };
        let cams = [cam("a", 1), cam("b", 2), cam("b", 3)];
        assert_eq!(the_one(&cams, "a", "a").unwrap().serial, 1);
        assert_eq!(the_one(&cams, "c", "c").unwrap_err().0, trf("The camera {name} is not connected", &[("name", "c".into())]));
        // two nodes of one name: which one would be recorded could not be told, so neither is taken
        assert_eq!(
            the_one(&cams, "b", "b").unwrap_err().0,
            trf("Several cameras are called {name}: none is taken (which one would be recorded could not be told)", &[("name", "b".into())])
        );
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
