//! Cameras: the video sources PipeWire offers (`media.class` "Video/Source") that are cameras, found in PipeWire's
//! registry: a device's, or a program's that says it is one (`media.role` "Camera": a virtual camera). Any other video
//! source (a screencast, a portal's stream of another program) is no camera: it is never listed nor captured as one.
//!
//! A node is a device's only on what its program cannot forge, all set by the PipeWire server: the node and the V4L2
//! or libcamera video device it names (`device.id`) were made by the same client (`client.id`), and that client is
//! the session manager: its process (`pipewire.sec.pid`) runs the system's `/usr/bin/wireplumber` or
//! `/usr/bin/pipewire-media-session` (the whole resolved path of `/proc/<pid>/exe`, " (deleted)" after an upgrade
//! allowed; the file root's and writable by root alone; the process the person's own), it is not sandboxed
//! (`pipewire.access` "unrestricted") and, when it has several clients (WirePlumber has more than one), it is the one
//! that also made the other devices (the sound cards). A copy of the binary named `wireplumber` somewhere else is no
//! session manager. When more than one process claims to be one (a binary of that name), or another unsandboxed client
//! made a camera's video device, none is trusted: every camera is labelled a program's. A program that names a real
//! device in its own node, or exports a video device of its own and a node on it, is a program's camera, and the person
//! is told so.
//!
//! What this cannot tell apart: a program of the same user that starts the system's own session manager binary with a
//! script of its own, while no other session manager runs, is trusted like the real one. The label is the person's
//! information, never a permission: every camera, a device's or a program's, is asked about.
//!
//! **A camera is one node, by its serial.** Several nodes may share a `node.name`: the one the person approves is
//! resolved once, when they are asked (refused when the name is not one camera's), and its capture is linked to that
//! node's serial (never reused) or to nothing; it is never looked up by name again.
//!
//! **Looking never opens a camera.** A node that names a device or a device's path is only read from the registry
//! (asking a V4L2 node for its formats or its controls opens the device), whatever it is labelled. Only a stream that
//! names no device is asked for the size it offers, which the PipeWire server answers from its own copy of what that
//! program said. A camera's size is 0 × 0 when it cannot be known without opening it.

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
    /// It names a device or a device's path: never asked anything (it may be a real device's).
    names_device: bool,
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
        names_device: get("device.id").is_some() || get("object.path").is_some(),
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

/// A device of the registry: the client that made it, and whether it is a camera's (a V4L2 or libcamera video device).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeviceInfo {
    id: u32,
    client_id: Option<u32>,
    camera: bool,
}

fn device_info<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> DeviceInfo {
    let camera_api = matches!(get("device.api"), Some("v4l2" | "libcamera"))
        || get("object.path").is_some_and(|p| p.starts_with("v4l2:") || p.starts_with("libcamera:"));
    DeviceInfo { id, client_id: get("client.id").and_then(|c| c.parse().ok()), camera: get("media.class") == Some("Video/Device") && camera_api }
}

/// A client of the registry, from what the PipeWire server says of it (no program sets these).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClientInfo {
    id: u32,
    pid: Option<u32>,
    unrestricted: bool,
}

fn client_info<'a>(id: u32, get: impl Fn(&str) -> Option<&'a str>) -> ClientInfo {
    ClientInfo { id, pid: get("pipewire.sec.pid").and_then(|p| p.parse().ok()), unrestricted: get("pipewire.access") == Some("unrestricted") }
}

/// The session managers' binaries, by name (what a process claims to be) and where the system keeps them.
const SESSION_MANAGERS: [&str; 2] = ["wireplumber", "pipewire-media-session"];
const SESSION_MANAGER_PATHS: [&str; 2] = ["/usr/bin/wireplumber", "/usr/bin/pipewire-media-session"];

/// What the binary a process runs is, as the kernel tells it (`/proc/<pid>/exe`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Exe {
    /// Its whole resolved path (" (deleted)" after it when the file was replaced since).
    pub path: String,
    /// The file is root's and nobody else may write it.
    pub root_only: bool,
    /// The process's user.
    pub uid: u32,
}

impl Exe {
    /// Its path without the kernel's " (deleted)".
    fn file(&self) -> &str {
        self.path.strip_suffix(" (deleted)").unwrap_or(&self.path)
    }

    /// Whether it says it is a session manager (its file's name).
    fn claims(&self) -> bool {
        std::path::Path::new(self.file()).file_name().and_then(|n| n.to_str()).is_some_and(|n| SESSION_MANAGERS.contains(&n))
    }

    /// Whether it is the system's session manager, run by `uid`.
    fn trusted(&self, uid: u32) -> bool {
        SESSION_MANAGER_PATHS.contains(&self.file()) && self.root_only && self.uid == uid
    }
}

/// The binary process `pid` runs (its file read through `/proc/<pid>/exe`: the very one it runs, replaced or not).
pub(crate) fn exe_of(pid: u32) -> Option<Exe> {
    use std::os::unix::fs::MetadataExt;
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?.to_string_lossy().into_owned();
    let file = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    let uid = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    Some(Exe { path, root_only: file.uid() == 0 && file.mode() & 0o022 == 0, uid })
}

/// The person's user (the owner of this process).
fn my_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(u32::MAX)
}

/// The client trusted as the session manager (see the module's notes), if one can be told: the unsandboxed clients
/// whose process claims to be a session manager (`exe_of`) must all be one process, the system's binary run by `uid`;
/// of its clients, the only one, or else the only one that made a device that is no camera's (the sound cards); and no
/// other unsandboxed client made a camera's video device. None when it cannot be told: then no camera is a device's.
fn session_manager(clients: &[ClientInfo], devices: &[DeviceInfo], exe_of: impl Fn(u32) -> Option<Exe>, uid: u32) -> Option<u32> {
    let claims: Vec<(u32, u32, bool)> = clients
        .iter()
        .filter(|c| c.unrestricted)
        .filter_map(|c| {
            let pid = c.pid?;
            let e = exe_of(pid)?;
            e.claims().then(|| (c.id, pid, e.trusted(uid)))
        })
        .collect();
    let pid = claims.first()?.1;
    // two processes claiming it, or one that is not the system's binary: nobody is trusted
    if claims.iter().any(|(_, p, trusted)| *p != pid || !trusted) {
        return None;
    }
    let managers: Vec<u32> = claims.iter().map(|(id, _, _)| *id).collect();
    let manager = match managers.as_slice() {
        [one] => *one,
        _ => match managers.iter().filter(|m| devices.iter().any(|d| d.client_id == Some(**m) && !d.camera)).collect::<Vec<_>>().as_slice() {
            [one] => **one,
            _ => return None,
        },
    };
    // a camera's device made by another unsandboxed client (not the session manager's process): nobody is trusted
    let unrestricted = |id: u32| clients.iter().any(|c| c.id == id && c.unrestricted);
    if devices.iter().any(|d| d.camera && d.client_id.is_some_and(|c| unrestricted(c) && !managers.contains(&c))) {
        return None;
    }
    Some(manager)
}

/// The cameras' video devices the session manager made (`trusted`).
fn video_devices(devices: &[DeviceInfo], trusted: Option<u32>) -> Vec<VideoDevice> {
    devices
        .iter()
        .filter_map(|d| match (d.camera, d.client_id) {
            (true, Some(c)) if Some(c) == trusted => Some(VideoDevice { id: d.id, client_id: c }),
            _ => None,
        })
        .collect()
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
    let devices: Rc<RefCell<Vec<DeviceInfo>>> = Rc::default();
    let clients: Rc<RefCell<Vec<ClientInfo>>> = Rc::default();
    let done: Rc<Answered> = Rc::default();
    let _globals = {
        let (found, devices, clients) = (found.clone(), devices.clone(), clients.clone());
        registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                if g.type_ == ObjectType::Device {
                    devices.borrow_mut().push(device_info(g.id, |k| props.get(k)));
                } else if g.type_ == ObjectType::Client {
                    clients.borrow_mut().push(client_info(g.id, |k| props.get(k)));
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
    // only cameras: a device's (the session manager's), or a program's that says it is one
    let all_devices = devices.borrow().clone();
    let devices = video_devices(&all_devices, session_manager(&clients.borrow(), &all_devices, exe_of, my_uid()));
    let found: Vec<(Found, Origin)> = found.borrow().iter().filter_map(|f| origin(f, &devices).map(|o| (f.clone(), o))).collect();
    let sizes_by_id: Rc<RefCell<Sizes>> = Rc::default();
    if sizes {
        // only programs' streams: the server answers from what the program said (no device is behind it)
        let mut asked = Vec::new();
        // (never one that names a device, whatever it is labelled: asking a real device's node opens the device)
        for (f, _) in found.iter().filter(|(f, o)| *o == Origin::Program && !f.names_device) {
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

/// Whether a camera node called `node` is offered now, by the registry's properties only (no device is opened, no
/// format asked for): a camera lost during a recording that is plugged again is a new node of the same name.
pub fn offered(node: &str) -> Result<bool, CaptureError> {
    let (found, _) = look(false)?;
    Ok(found.iter().any(|(f, _)| f.name == node))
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
        let devices = video_devices(&[device_info(43, props(&device))], Some(35));
        assert_eq!(devices, vec![VideoDevice { id: 43, client_id: 35 }]);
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
        let none = |id, p: &[(&str, &str)]| video_devices(&[device_info(id, props(p))], Some(35)).is_empty();
        assert!(none(48, &[("client.id", "35"), ("device.api", "alsa"), ("media.class", "Audio/Device")]));
        assert!(none(49, &[("client.id", "35"), ("device.api", "other"), ("media.class", "Video/Device")]));
        assert!(none(50, &[("device.api", "v4l2"), ("media.class", "Video/Device")]));
        let libcamera = [("client.id", "35"), ("object.path", "libcamera:/base/soc/i2c0/imx219"), ("media.class", "Video/Device")];
        assert!(!none(51, &libcamera));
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

    /// The system's binary, root's and writable by root alone, run by the person (uid 1000 here).
    fn sys(name: &str) -> Exe {
        Exe { path: format!("/usr/bin/{name}"), root_only: true, uid: 1000 }
    }

    #[test]
    fn only_the_session_managers_devices_are_devices() {
        let client = |id, pid: &'static str, access: &'static str| client_info(id, props(&[("pipewire.sec.pid", pid), ("pipewire.access", access)]));
        // pids: 5887 runs WirePlumber, 9999 a program (gst-launch-1.0)
        let exe = |pid: u32| match pid {
            5887 => Some(sys("wireplumber")),
            9999 => Some(Exe { path: "/usr/bin/gst-launch-1.0".into(), root_only: true, uid: 1000 }),
            _ => None,
        };
        let clients = vec![client(34, "5887", "unrestricted"), client(35, "5887", "unrestricted"), client(120, "9999", "unrestricted")];
        let dev = |id, c: &'static str, class: &'static str, api: &'static str| {
            device_info(id, props(&[("client.id", c), ("media.class", class), ("device.api", api)]))
        };
        let devices = vec![dev(43, "35", "Video/Device", "v4l2"), dev(48, "35", "Audio/Device", "alsa")];
        // WirePlumber has two clients: the session manager is the one that made the sound card too
        assert_eq!(session_manager(&clients, &devices, exe, 1000), Some(35));
        let trusted = video_devices(&devices, Some(35));
        assert_eq!(trusted, vec![VideoDevice { id: 43, client_id: 35 }]);
        let real = [
            ("object.serial", "53"),
            ("client.id", "35"),
            ("device.id", "43"),
            ("object.path", "v4l2:/dev/video0"),
            ("node.name", "v4l2_input.real"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        assert_eq!(origin(&found_from(53, props(&real)).unwrap(), &trusted), Some(Origin::Device));
        // a program exports a video device of its own (V4L2, a device path) and a node on it, both its client's: a
        // program's camera, never asked anything (it names a device); and then nobody is trusted (every camera a
        // program's)
        let fake = [
            ("object.serial", "901"),
            ("client.id", "120"),
            ("device.id", "900"),
            ("object.path", "v4l2:/dev/video0"),
            ("node.name", "v4l2_input.fake"),
            ("media.class", "Video/Source"),
            ("media.role", "Camera"),
        ];
        let fake = found_from(901, props(&fake)).unwrap();
        assert_eq!(origin(&fake, &trusted), Some(Origin::Program));
        assert!(fake.names_device, "never asked its formats");
        let mut with_fake = devices.clone();
        with_fake.push(dev(900, "120", "Video/Device", "v4l2"));
        assert_eq!(session_manager(&clients, &with_fake, exe, 1000), None, "another client made a camera's device");
        // a sandboxed one making a device is no claim of its own
        let mut sandboxed = clients.clone();
        sandboxed.push(client(140, "8888", "flatpak"));
        assert_eq!(session_manager(&sandboxed, &devices, exe, 1000), Some(35));
        // when it cannot be told: a sandboxed manager, no binary known, the person's other user
        assert_eq!(session_manager(&[client(35, "5887", "flatpak")], &devices, exe, 1000), None);
        assert_eq!(session_manager(&clients, &devices, |_| None, 1000), None);
        assert_eq!(session_manager(&clients, &devices, exe, 1001), None, "another user's process");
        // one session manager's client alone is it
        assert_eq!(session_manager(&[client(35, "5887", "unrestricted"), client(120, "9999", "unrestricted")], &[], exe, 1000), Some(35));
    }

    /// A copy of the binary named `wireplumber` (a program of the person's, from their own folder) is no session
    /// manager, and its claim makes nobody trusted: the system's binary is told by its whole path, root's and
    /// writable by root alone (" (deleted)" after an upgrade is the same file's), run by the person.
    #[test]
    fn a_copy_named_wireplumber_is_no_session_manager_and_spoils_the_trust() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-fake-wp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("wireplumber");
        std::fs::copy("/usr/bin/sleep", &copy).unwrap();
        let mut child = cast_core::fork::spawn(std::process::Command::new(&copy).arg("30")).unwrap();
        let pid = child.id();
        // a child just spawned may not have become the copy yet (the kernel lets the parent go on before the new
        // program is in place: still this test's binary for a moment): waited for, never read too early
        let copy_real = std::fs::canonicalize(&copy).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_link(format!("/proc/{pid}/exe")).ok().as_deref() != Some(copy_real.as_path()) {
            assert!(std::time::Instant::now() < end, "the child never ran the copy");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let fake = exe_of(pid).expect("the copy's exe");
        let _ = child.kill();
        let _ = child.wait();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(fake.claims(), "it says it is one: {fake:?}");
        assert!(!fake.trusted(my_uid()), "but it is not the system's: {fake:?}");
        assert_eq!(fake.uid, my_uid());
        assert!(!fake.root_only, "the person's own file");
        // the rules, on what the kernel would say
        assert!(sys("wireplumber").trusted(1000) && sys("pipewire-media-session").trusted(1000));
        assert!(Exe { path: "/usr/bin/wireplumber (deleted)".into(), root_only: true, uid: 1000 }.trusted(1000));
        assert!(!Exe { path: "/usr/bin/wireplumber".into(), root_only: false, uid: 1000 }.trusted(1000), "writable by others");
        assert!(!Exe { path: "/usr/local/bin/wireplumber".into(), root_only: true, uid: 1000 }.trusted(1000));
        assert!(!Exe { path: "/usr/bin/wireplumber2".into(), root_only: true, uid: 1000 }.claims());
        // the copy beside the real one: two processes claim it, nobody is trusted (every camera a program's)
        let client = |id, pid: &'static str| client_info(id, props(&[("pipewire.sec.pid", pid), ("pipewire.access", "unrestricted")]));
        // the system's one run by the same person as the copy (the test's own user: 1000 on a desktop, not on a CI runner)
        let real_and_copy = |p: u32| match p {
            5887 => Some(Exe { uid: fake.uid, ..sys("wireplumber") }),
            7777 => Some(fake.clone()),
            _ => None,
        };
        let devices = vec![device_info(43, props(&[("client.id", "35"), ("media.class", "Video/Device"), ("device.api", "v4l2")]))];
        assert_eq!(session_manager(&[client(35, "5887")], &devices, real_and_copy, fake.uid), Some(35));
        assert_eq!(session_manager(&[client(35, "5887"), client(130, "7777")], &devices, real_and_copy, fake.uid), None);
        assert_eq!(session_manager(&[client(130, "7777")], &devices, real_and_copy, fake.uid), None, "the copy alone");
        // two processes of the system's binary: nobody either
        let two = |p: u32| (p == 5887 || p == 6000).then(|| sys("wireplumber"));
        assert_eq!(session_manager(&[client(35, "5887"), client(36, "6000")], &devices, two, 1000), None);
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
