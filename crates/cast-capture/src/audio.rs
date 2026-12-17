//! Sound capture: the desktop (the default output's monitor, or a named sink's), the microphone (the default input, or a
//! named source) and the sound of one program (every playback stream it has, linked into one capture as they come and
//! go: PipeWire mixes them), each a PipeWire capture stream of 48 kHz stereo float, all on one thread.
//!
//! Each buffer's first sample is placed on the monotonic clock from the stream's own timing
//! (`pw_stream_get_time_n`: the graph cycle's time, minus the delay the samples spent before reaching us).

use std::cell::RefCell;
use std::rc::Rc;
use std::thread::JoinHandle;

use pipewire as pw;
use pw::spa;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::param::ParamType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{Pod, Value};
use spa::utils::{Direction, SpaTypes};

use crate::guard::Guarded;
use crate::CaptureError;

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioTarget {
    /// What a sink plays (None: the default output; Some: that sink, by its `object.serial` or node name, never another).
    Desktop { sink: Option<String> },
    /// A source (None: the default input; Some: that source, by its `object.serial` or node name, never another).
    Mic { source: Option<String> },
    /// What one program plays ([`AppSound`]): each of its playback streams, now and later, linked into this capture by
    /// Kalango Cast itself (no session manager decides where it goes); none playing, silence.
    App { app: AppSound },
    /// The sound of a media file a scene of this process plays, handed to it by the player itself
    /// ([`crate::media::take_sound`]): no stream of PipeWire's, so no other program hears it or stands in for it.
    Media { path: String },
}

/// A program whose sound can be recorded alone, as its playback streams name it (`application.process.binary`, and
/// `application.name`, what people read). What a stream says of itself is the program's own word: another program can
/// say the same, and what a program plays may be anything (a microphone too): the person is told so.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct AppSound {
    /// Its executable's name (empty when its streams do not say it).
    #[serde(default)]
    pub binary: String,
    /// The name it gives itself.
    #[serde(default)]
    pub name: String,
}

impl AppSound {
    /// The program a playback stream with these properties is (its binary and its name), None when it says neither.
    pub fn of(binary: Option<&str>, name: Option<&str>) -> Option<AppSound> {
        let (binary, name) = (binary.unwrap_or_default().trim(), name.unwrap_or_default().trim());
        (!binary.is_empty() || !name.is_empty()).then(|| AppSound { binary: binary.to_string(), name: name.to_string() })
    }

    /// Whether a playback stream with these properties is this program's: by its binary when this one has one, else by
    /// its name.
    pub fn matches(&self, binary: Option<&str>, name: Option<&str>) -> bool {
        if self.binary.is_empty() {
            !self.name.is_empty() && name.map(str::trim) == Some(self.name.as_str())
        } else {
            binary.map(str::trim) == Some(self.binary.as_str())
        }
    }

    /// What people read: its name, else its binary.
    pub fn label(&self) -> &str {
        if self.name.is_empty() {
            &self.binary
        } else {
            &self.name
        }
    }
}

/// The `media.class` of a program's playback stream.
const PLAYBACK: &str = "Stream/Output/Audio";

/// Whether a playback stream that says `said` of itself (its binary, its program's name, its node's name) is Kalango
/// Cast's own: never offered (recording our own sound makes an echo). Which of them it says, and how, depends on how the
/// sound goes out: PipeWire's own streams name the node only, PulseAudio's the program, ALSA's "PipeWire ALSA [binary]"
/// and "alsa_playback.binary".
fn is_ours(said: &[Option<&str>]) -> bool {
    const OURS: [&str; 5] = ["kalango-castd", "kalango-cast-app", "kalango-cast", "kalango cast", "os.kalango.cast"];
    said.iter().flatten().any(|s| {
        let s = s.trim().to_lowercase();
        let inside = s.strip_prefix("pipewire alsa [").and_then(|r| r.strip_suffix(']')).or(s.strip_prefix("alsa_playback."));
        OURS.contains(&inside.unwrap_or(&s))
    })
}

/// The programs playing sound now, each once, with how many playback streams it has (Kalango Cast's own left out),
/// sorted by what people read. Asked on a thread of its own, within 5 s.
pub fn app_sounds() -> Result<Vec<(AppSound, usize)>, CaptureError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("cast-audio-apps".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(list_apps).unwrap_or_else(|p| Err(CaptureError(crate::guard::panic_text(&*p))));
            let _ = tx.send(r);
        })
        .map_err(|e| CaptureError(e.to_string()))?;
    rx.recv_timeout(START_WAIT)
        .unwrap_or_else(|_| Err(CaptureError(cast_core::trf("PipeWire did not answer in {s} s", &[("s", START_WAIT.as_secs().to_string())]))))
}

fn list_apps() -> Result<Vec<(AppSound, usize)>, CaptureError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let found: Rc<RefCell<Vec<AppSound>>> = Rc::new(RefCell::new(Vec::new()));
    let done = Rc::new(std::cell::Cell::new(false));
    let pending = core.sync(0)?;
    let _core_listener = {
        let (ml, done) = (mainloop.clone(), done.clone());
        core.add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.set(true);
                    ml.quit();
                }
            })
            .register()
    };
    let _registry_listener = {
        let found = found.clone();
        registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                if g.type_ != pw::types::ObjectType::Node || props.get("media.class") != Some(PLAYBACK) {
                    return;
                }
                let (binary, name) = (props.get("application.process.binary"), props.get("application.name"));
                if is_ours(&[binary, name, props.get("node.name")]) {
                    return;
                }
                if let Some(app) = AppSound::of(binary, name) {
                    found.borrow_mut().push(app);
                }
            })
            .register()
    };
    while !done.get() {
        mainloop.run();
    }
    Ok(count_apps(found.take()))
}

/// Each program once, with how many streams it has, sorted by what people read (then by binary).
fn count_apps(mut all: Vec<AppSound>) -> Vec<(AppSound, usize)> {
    all.sort_by(|a, b| a.label().to_lowercase().cmp(&b.label().to_lowercase()).then_with(|| a.cmp(b)));
    let mut out: Vec<(AppSound, usize)> = Vec::new();
    for a in all {
        match out.last_mut() {
            Some((last, n)) if *last == a => *n += 1,
            _ => out.push((a, 1)),
        }
    }
    out
}

/// Which input port of a capture each output port of a program's stream goes to (`outs`, `ins`: (port id, its
/// `audio.channel`)): the same channel; a mono one ("MONO", or a port that says none) to every input; any other channel
/// by its place, so nothing it plays is left out. Nothing until the capture's every input is known (round 40: with
/// only its left one known, the right channel went there too, and stayed there once the right one came).
pub fn port_pairs(outs: &[(u32, String)], ins: &[(u32, String)]) -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    if ins.len() < CHANNELS {
        return pairs;
    }
    for (k, (out, ch)) in outs.iter().enumerate() {
        if ch == "MONO" || ch.is_empty() {
            pairs.extend(ins.iter().map(|(i, _)| (*out, *i)));
        } else if let Some((i, _)) = ins.iter().find(|(_, c)| c == ch) {
            pairs.push((*out, *i));
        } else {
            pairs.push((*out, ins[k % ins.len()].0));
        }
    }
    pairs
}

/// A port of PipeWire's graph, as the registry says it.
#[derive(Clone, Debug)]
struct PortFacts {
    id: u32,
    node: u32,
    output: bool,
    channel: String,
}

/// What the audio thread knows of the graph for the programs' sounds: the playback streams it takes (node, the
/// capture it goes to), the ports, the clients' processes, the captures' own nodes, and the links it made (kept while
/// they hold).
#[derive(Default)]
struct AppGraph {
    /// Per capture: its index, what it takes, and its capture stream's node once PipeWire has it.
    captures: Vec<(usize, AppSound, Option<u32>)>,
    /// The playback streams taken: (node, the capture's index).
    streams: Vec<(u32, usize)>,
    ports: Vec<PortFacts>,
    links: Vec<(u32, u32, pw::link::Link)>,
}

impl AppGraph {
    /// Links what is not linked yet: every output port of each capture's program's streams to the capture's inputs.
    fn link(&mut self, core: &pw::core::CoreRc) {
        for (index, _, node) in &self.captures {
            let Some(node) = *node else { continue };
            let ins: Vec<(u32, String)> = self.ports.iter().filter(|p| p.node == node && !p.output).map(|p| (p.id, p.channel.clone())).collect();
            for (stream, _) in self.streams.iter().filter(|(_, i)| i == index) {
                let outs: Vec<(u32, String)> =
                    self.ports.iter().filter(|p| p.node == *stream && p.output).map(|p| (p.id, p.channel.clone())).collect();
                for (out, inp) in port_pairs(&outs, &ins) {
                    if self.links.iter().any(|(o, i, _)| *o == out && *i == inp) {
                        continue;
                    }
                    let props = pw::properties::properties! {
                        "link.output.node" => stream.to_string(),
                        "link.output.port" => out.to_string(),
                        "link.input.node" => node.to_string(),
                        "link.input.port" => inp.to_string(),
                        "object.linger" => "false",
                    };
                    match core.create_object::<pw::link::Link>("link-factory", &props) {
                        Ok(l) => self.links.push((out, inp, l)),
                        Err(e) => eprintln!("kalango-cast: {}: {e}", cast_core::tr("A program's sound could not be linked")),
                    }
                }
            }
        }
    }

    /// Something left the graph: what of it was known goes (its links with it).
    fn removed(&mut self, id: u32) {
        self.streams.retain(|(n, _)| *n != id);
        self.ports.retain(|p| p.id != id && p.node != id);
        let ports: Vec<u32> = self.ports.iter().map(|p| p.id).collect();
        self.links.retain(|(o, i, _)| ports.contains(o) && ports.contains(i));
    }
}

/// What the audio thread knows of the graph for the microphones it captures. With no microphone (none there, or the last
/// one unplugged), the session manager's "default source" is what a sink plays, and it links our capture to that: the
/// computer's sound, taken as the person's voice, allowed or not. So what a microphone's capture gets is its own only
/// while everything linked to it is a source; until that is known, nothing is.
#[derive(Default)]
struct MicGraph {
    /// Per microphone's capture: its index, and its stream's node once PipeWire has it.
    captures: Vec<(usize, Option<u32>)>,
    /// The nodes that are sources.
    sources: Vec<u32>,
    /// The links: (its id, the node it comes from, the node it goes to).
    links: Vec<(u32, u32, u32)>,
    /// The microphones the person named, each followed so it comes back by itself ([`NamedMic`]).
    named: Vec<NamedMic>,
    /// The microphones' nodes, each with its order of coming (`seq`: the last one's), the devices and the clients: what
    /// tells a named microphone back from a program's node in its name ([`mic_back`]).
    mic_nodes: Vec<(u64, MicNode)>,
    seq: u64,
    cards: Vec<CardFacts>,
    clients: Vec<ClientFacts>,
}

/// A microphone the person named. Its capture names that very node (`target.object`, never moved to another one), so
/// once it is unplugged nothing comes, and plugged back it is a new node the session manager never links to it (F26:
/// the rest of the recording silent, the microphone back all along). A node that is that microphone back
/// ([`mic_back`]: decided only on what no program can forge) is linked to the capture here, by us; and again each time
/// it comes back. One that cannot be told apart from a program's node is never linked: the warning stays.
struct NamedMic {
    /// Its capture's index, and what the capture names (a serial, or a node's name).
    index: usize,
    target: String,
    /// The node it named (seen once, to know it again).
    was: Option<WasMic>,
    /// The node it named left the graph: only nodes that came after (their order, in `MicGraph::seq`) can be it back.
    gone: Option<u64>,
    /// The node it came back as (ours to link), and the links we made from it.
    back: Option<u32>,
    links: Vec<(u32, u32, pw::link::Link)>,
    /// Nodes in its name that were not taken for it (said once each).
    refused: Vec<u32>,
}

/// The node a named microphone named: the node, and the card it is on (once known; only for a sound card's node, see
/// [`card_of`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasMic {
    pub node: MicNode,
    pub card: Option<String>,
}

/// A microphone's node (a source): its id, its name, and what the server says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicNode {
    pub id: u32,
    pub name: String,
    pub facts: NodeFacts,
}

/// A sound device of the registry and the card it is: its `device.name` (or, with none, its `api.alsa.path`), as the
/// one that made it set it (asked only of a device of the session manager's: [`card_of`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardFacts {
    pub device: DeviceFacts,
    pub card: Option<String>,
}

/// The card a node is on, only when the node is a sound card's ([`device_backed`]: it and its device made by the session
/// manager, `trusted`); none for any other node (a program's, a virtual one), whatever it says of itself.
pub fn card_of<'a>(node: NodeFacts, cards: &'a [CardFacts], trusted: &[u32]) -> Option<&'a str> {
    let c = cards.iter().find(|c| Some(c.device.id) == node.device_id)?;
    device_backed(node, std::slice::from_ref(&c.device), trusted).then_some(c.card.as_deref()).flatten()
}

/// Whether `node`, come after the node a named microphone named left (see `MicGraph::settle`), is it back (`was`):
/// another node with its name, a sound card's ([`card_of`]: made by the session manager, as its device) and on the very card it was on. Nothing
/// a program sets decides it: a program can make a node with the name, and say any device is behind it, but not be the
/// session manager nor make the card's device. A microphone that was not a sound card's (a virtual one, a program's) is
/// never known again.
pub fn mic_back(was: &WasMic, node: &MicNode, cards: &[CardFacts], trusted: &[u32]) -> bool {
    let Some(card) = was.card.as_deref() else { return false };
    node.id != was.node.id && node.name == was.node.name && card_of(node.facts, cards, trusted) == Some(card)
}

impl NamedMic {
    fn new(index: usize, target: String) -> NamedMic {
        NamedMic { index, target, was: None, gone: None, back: None, links: Vec::new(), refused: Vec::new() }
    }

    /// Links the node it came back as to the capture (`capture`: its stream's node), by channel; what is linked already
    /// stays as it is.
    fn link(&mut self, capture: u32, ports: &[PortFacts], core: &pw::core::CoreRc) {
        let Some(from) = self.back else { return };
        let ins: Vec<(u32, String)> = ports.iter().filter(|p| p.node == capture && !p.output).map(|p| (p.id, p.channel.clone())).collect();
        let outs: Vec<(u32, String)> = ports.iter().filter(|p| p.node == from && p.output).map(|p| (p.id, p.channel.clone())).collect();
        for (out, inp) in port_pairs(&outs, &ins) {
            if self.links.iter().any(|(o, i, _)| *o == out && *i == inp) {
                continue;
            }
            let props = pw::properties::properties! {
                "link.output.node" => from.to_string(),
                "link.output.port" => out.to_string(),
                "link.input.node" => capture.to_string(),
                "link.input.port" => inp.to_string(),
                "object.linger" => "false",
            };
            match core.create_object::<pw::link::Link>("link-factory", &props) {
                Ok(l) => self.links.push((out, inp, l)),
                Err(e) => eprintln!("kalango-cast: {}: {e}", cast_core::tr("The microphone that came back could not be linked")),
            }
        }
    }
}

impl MicGraph {
    /// Whether capture `index` gets a microphone's sound now.
    fn hears(&self, index: usize) -> bool {
        let Some(node) = self.captures.iter().find(|(i, _)| *i == index).and_then(|(_, n)| *n) else { return false };
        let mut from = self.links.iter().filter(|(_, _, to)| *to == node).peekable();
        from.peek().is_some() && from.all(|(_, from, _)| self.sources.contains(from))
    }

    /// A node of `media.class` `class` came.
    fn node(&mut self, id: u32, class: &str) {
        // (a duplex node too: what it gives is what it captures)
        if device_kind(class) == Some(false) || class == "Audio/Duplex" {
            self.sources.push(id);
        }
    }

    /// A node of `media.class` `class` came, its serial `serial`: a microphone's (a source) is kept, and the one a named
    /// microphone names is known as it.
    fn mic_node(&mut self, class: &str, node: MicNode, serial: Option<&str>) {
        if device_kind(class) != Some(false) {
            return;
        }
        for m in self.named.iter_mut().filter(|m| m.was.is_none()) {
            if serial == Some(m.target.as_str()) || node.name == m.target {
                m.was = Some(WasMic { node: node.clone(), card: None });
            }
        }
        self.seq += 1;
        self.mic_nodes.push((self.seq, node));
    }

    /// A device came (`card`: what it calls itself).
    fn device(&mut self, device: CardFacts) {
        self.cards.push(device);
    }

    /// A client came.
    fn client(&mut self, client: ClientFacts) {
        self.clients.push(client);
    }

    /// Something left the graph.
    fn removed(&mut self, id: u32) {
        self.sources.retain(|n| *n != id);
        self.links.retain(|(l, _, _)| *l != id);
        self.mic_nodes.retain(|(_, n)| n.id != id);
        self.cards.retain(|c| c.device.id != id);
        self.clients.retain(|c| c.id != id);
        for m in &mut self.named {
            if m.back == Some(id) {
                m.back = None;
                m.links.clear();
            }
            if m.gone.is_none() && m.was.as_ref().is_some_and(|w| w.node.id == id) {
                m.gone = Some(self.seq);
            }
        }
    }

    /// Learns the card of each named microphone's node while it is there, and takes a node that is one gone back
    /// ([`mic_back`]); `is_manager`: whether a process is the session manager ([`session_manager`]). Whether one was
    /// taken now (its ports are to be linked).
    fn settle(&mut self, is_manager: impl Fn(u32) -> bool) -> bool {
        let learning = |m: &NamedMic| m.gone.is_none() && m.was.as_ref().is_some_and(|w| w.card.is_none());
        let looking = |m: &NamedMic| m.gone.is_some() && m.back.is_none() && m.was.is_some();
        if !self.named.iter().any(|m| learning(m) || looking(m)) {
            return false;
        }
        let devices: Vec<DeviceFacts> = self.cards.iter().map(|c| c.device).collect();
        let trusted = session_manager(&self.clients, &devices, is_manager);
        let mut taken = false;
        for m in &mut self.named {
            let Some(was) = &mut m.was else { continue };
            let Some(gone) = m.gone else {
                if was.card.is_none() {
                    was.card = card_of(was.node.facts, &self.cards, &trusted).map(str::to_string);
                }
                continue;
            };
            if m.back.is_some() {
                continue;
            }
            for (_, node) in self.mic_nodes.iter().filter(|(seq, n)| *seq > gone && n.name == was.node.name) {
                if mic_back(was, node, &self.cards, &trusted) {
                    eprintln!("kalango-cast: {} {}", cast_core::tr("The microphone is back, it goes on being recorded:"), node.name);
                    m.back = Some(node.id);
                    taken = true;
                    break;
                }
                if !m.refused.contains(&node.id) {
                    m.refused.push(node.id);
                    eprintln!(
                        "kalango-cast: {} {}",
                        cast_core::tr("A microphone in its name came, but nothing says it is the same card's (a program could make one): not recorded, the warning stays:"),
                        node.name
                    );
                }
            }
        }
        taken
    }

    /// Links each named microphone that came back to its capture (as their ports come).
    fn link_back(&mut self, ports: &[PortFacts], core: &pw::core::CoreRc) {
        let captures = self.captures.clone();
        for m in &mut self.named {
            if let Some(node) = captures.iter().find(|(i, _)| *i == m.index).and_then(|(_, n)| *n) {
                m.link(node, ports, core);
            }
        }
    }
}

/// A sound device PipeWire offers to record from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Its node name (what a request names).
    pub name: String,
    /// What it calls itself (`node.description`).
    pub description: String,
    /// Its `object.serial`: this very node (a node made later with the same name has another).
    pub serial: String,
    /// A sink (what it plays is the computer's sound) or a source (a microphone).
    pub sink: bool,
    /// Not a sound card's (see [`device_backed`]): a mix, a loopback, a null sink, any program's node, whatever its
    /// `media.class` says: anything may be sent to it, a microphone too.
    pub virtual_device: bool,
}

/// Whether a node of `media.class` `class` is a sink (`Some(true)`: what it plays is the computer's sound), a source
/// (`Some(false)`: a microphone), or neither. A duplex node (a headset or an interface that also captures) is neither:
/// named as the computer's sound it would record a microphone, and the person would read "computer sound".
pub fn device_kind(class: &str) -> Option<bool> {
    match class {
        "Audio/Sink" | "Audio/Sink/Virtual" => Some(true),
        "Audio/Source" | "Audio/Source/Virtual" => Some(false),
        _ => None,
    }
}

/// A sound node, as the PipeWire server says (its creator cannot set `client.id`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeFacts {
    /// The device it says is behind it (checked against the registry's devices and who made them).
    pub device_id: Option<u32>,
    /// The client that made it (set by the server).
    pub client_id: Option<u32>,
}

/// A device of the registry: who made it, and whether it is a sound card's (an `Audio/Device` of ALSA or Bluetooth).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceFacts {
    pub id: u32,
    pub client_id: Option<u32>,
    pub sound: bool,
}

/// A client of the registry, as the server says (no program sets these): its process and whether it is sandboxed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientFacts {
    pub id: u32,
    pub pid: Option<u32>,
    pub unrestricted: bool,
}

/// The session managers' binaries, where the system installs them (the only places trusted: a copy elsewhere, of any
/// name, is a program's).
const SESSION_MANAGERS: [&str; 4] = ["/usr/bin/wireplumber", "/usr/bin/pipewire-media-session", "/bin/wireplumber", "/bin/pipewire-media-session"];

/// Whether `exe` (what `/proc/<pid>/exe` says, maybe with " (deleted)" after an upgrade replaced the file) is a session
/// manager's binary at its system path, the file there owned by root and writable by nobody else (`owner`, `mode`: of
/// the file now at that path).
pub fn manager_binary(exe: &str, owner: u32, mode: u32) -> bool {
    let path = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    SESSION_MANAGERS.contains(&path) && owner == 0 && mode & 0o022 == 0
}

/// Whether a process is the session manager as installed by the system, run by this user: its executable (`exe`, the
/// file there `owner` and `mode`) passes [`manager_binary`] and the process (`proc_uid`) is this user's (`me`): one of
/// another user's would be no manager of this one's sound.
pub fn manager_process(exe: &str, owner: u32, mode: u32, proc_uid: u32, me: u32) -> bool {
    manager_binary(exe, owner, mode) && proc_uid == me
}

/// [`manager_process`] for process `pid`, as the kernel says.
fn system_manager(pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else { return false };
    let exe = exe.to_string_lossy().into_owned();
    let path = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
    let (Ok(file), Ok(proc_dir)) = (std::fs::metadata(path), std::fs::metadata(format!("/proc/{pid}"))) else { return false };
    // SAFETY: getuid has no preconditions
    let me = unsafe { libc::getuid() };
    manager_process(&exe, file.uid(), file.mode(), proc_dir.uid(), me)
}

/// The clients trusted as the session manager: those of the one process that is the system's session manager
/// (`is_manager` of its pid; WirePlumber may have several clients). None at all (every sound node is then warned about)
/// when no process is, when more than one process claims to be, or when an unsandboxed client of another process made a
/// sound device (something else is making cards: nothing is told apart).
pub fn session_manager(clients: &[ClientFacts], devices: &[DeviceFacts], is_manager: impl Fn(u32) -> bool) -> Vec<u32> {
    let mut pids: Vec<u32> = clients.iter().filter(|c| c.unrestricted).filter_map(|c| c.pid).filter(|p| is_manager(*p)).collect();
    pids.sort_unstable();
    pids.dedup();
    let [pid] = pids.as_slice() else { return Vec::new() };
    let trusted: Vec<u32> = clients.iter().filter(|c| c.unrestricted && c.pid == Some(*pid)).map(|c| c.id).collect();
    let others_made_cards = devices.iter().any(|d| d.sound && d.client_id.is_some_and(|c| !trusted.contains(&c)));
    if others_made_cards {
        return Vec::new();
    }
    trusted
}

/// Whether a sound node is a sound card's, decided only on what its creator cannot forge (all set by the PipeWire
/// server): the node and the sound device it names were made by the same client, and that client is the session manager
/// (`trusted`). Everything else (a null sink, a loopback, a mix, any program's node, whatever its `media.class` says) is
/// not: what it plays may carry a microphone.
pub fn device_backed(node: NodeFacts, devices: &[DeviceFacts], trusted: &[u32]) -> bool {
    match (node.device_id, node.client_id) {
        (Some(d), Some(c)) if trusted.contains(&c) => devices.iter().any(|v| v.id == d && v.sound && v.client_id == Some(c)),
        _ => false,
    }
}

/// The sound devices PipeWire offers now: its sinks and sources (see [`device_kind`]; duplex nodes are left out). Asked
/// on a thread of its own, within 5 s.
pub fn audio_devices() -> Result<Vec<AudioDevice>, CaptureError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("cast-audio-list".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(list_devices).unwrap_or_else(|p| Err(CaptureError(crate::guard::panic_text(&*p))));
            let _ = tx.send(r);
        })
        .map_err(|e| CaptureError(e.to_string()))?;
    rx.recv_timeout(START_WAIT)
        .unwrap_or_else(|_| Err(CaptureError(cast_core::trf("PipeWire did not answer in {s} s", &[("s", START_WAIT.as_secs().to_string())]))))
}

fn list_devices() -> Result<Vec<AudioDevice>, CaptureError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let found: Rc<RefCell<Vec<(AudioDevice, NodeFacts)>>> = Rc::new(RefCell::new(Vec::new()));
    let devices: Rc<RefCell<Vec<DeviceFacts>>> = Rc::new(RefCell::new(Vec::new()));
    let clients: Rc<RefCell<Vec<ClientFacts>>> = Rc::new(RefCell::new(Vec::new()));
    let done = Rc::new(std::cell::Cell::new(false));
    let pending = core.sync(0)?;
    let _core_listener = {
        let (ml, done) = (mainloop.clone(), done.clone());
        core.add_listener_local()
            .done(move |id, seq| {
                if id == pw::core::PW_ID_CORE && seq == pending {
                    done.set(true);
                    ml.quit();
                }
            })
            .register()
    };
    let _registry_listener = {
        let (found, devices, clients) = (found.clone(), devices.clone(), clients.clone());
        registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                let id_of = |k: &str| props.get(k).and_then(|v| v.parse::<u32>().ok());
                match g.type_ {
                    pw::types::ObjectType::Device => {
                        let sound = props.get("media.class") == Some("Audio/Device") && matches!(props.get("device.api"), Some("alsa" | "bluez5"));
                        devices.borrow_mut().push(DeviceFacts { id: g.id, client_id: id_of("client.id"), sound });
                        return;
                    }
                    pw::types::ObjectType::Client => {
                        clients.borrow_mut().push(ClientFacts {
                            id: g.id,
                            pid: id_of("pipewire.sec.pid"),
                            unrestricted: props.get("pipewire.access") == Some("unrestricted"),
                        });
                        return;
                    }
                    pw::types::ObjectType::Node => {}
                    _ => return,
                }
                let class = props.get("media.class").unwrap_or_default();
                let Some(sink) = device_kind(class) else { return };
                let (Some(name), Some(serial)) = (props.get("node.name"), props.get("object.serial")) else { return };
                found.borrow_mut().push((
                    AudioDevice {
                        name: name.to_string(),
                        description: props.get("node.description").unwrap_or(name).to_string(),
                        serial: serial.to_string(),
                        sink,
                        virtual_device: true,
                    },
                    NodeFacts { device_id: id_of("device.id"), client_id: id_of("client.id") },
                ));
            })
            .register()
    };
    while !done.get() {
        mainloop.run();
    }
    let (devices, clients) = (devices.borrow().clone(), clients.borrow().clone());
    let trusted = session_manager(&clients, &devices, system_manager);
    let list = found
        .borrow()
        .iter()
        .map(|(d, facts)| AudioDevice { virtual_device: d.virtual_device && !device_backed(*facts, &devices, &trusted), ..d.clone() })
        .collect();
    Ok(list)
}

/// Receives the sound of every stream, on the audio thread.
pub trait AudioSink: Send {
    /// `pcm`: `frames` × [`CHANNELS`] interleaved samples of stream `index`, the first one captured at `first_ns`
    /// (monotonic).
    fn samples(&mut self, index: usize, pcm: &[f32], frames: usize, first_ns: i64);
    /// The clock (monotonic), every [`TICK`] while the capture runs, whether any sound comes or none does (every device
    /// unplugged, none there): what is behind it is over.
    fn tick(&mut self, _now_ns: u64) {}
    /// A callback panicked (in this sink or below it): the capture stops and nothing else reaches the sink.
    fn failed(&mut self, _why: &str) {}
}

/// How often the sink is told the time ([`AudioSink::tick`]).
pub const TICK: std::time::Duration = std::time::Duration::from_millis(100);

impl crate::guard::Failing for Box<dyn AudioSink> {
    fn failed(&mut self, why: &str) {
        AudioSink::failed(&mut **self, why);
    }
}

pub struct AudioCapture {
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

/// How long a start waits for PipeWire.
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(test)]
thread_local! {
    /// Test seam: the capture thread never says it is ready (a PipeWire that does not answer); the wait is shortened.
    static STALL_START: std::cell::Cell<Option<()>> = const { std::cell::Cell::new(None) };
}

impl AudioCapture {
    pub fn start(targets: Vec<AudioTarget>, sink: Box<dyn AudioSink>) -> Result<AudioCapture, CaptureError> {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), CaptureError>>();
        #[cfg(test)]
        let stall = STALL_START.with(|s| s.get()).is_some();
        let thread = std::thread::Builder::new()
            .name("cast-audio".into())
            .spawn(move || {
                // a panic anywhere in the thread is an error of the capture, never an unwind into nothing
                #[cfg(test)]
                if stall {
                    // never ready (the timed-out start tells it to quit; this stand-in just ends a little later)
                    let _keep = (quit_rx, ready_tx);
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    return;
                }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(targets, sink, quit_rx, &ready_tx)))
                    .unwrap_or_else(|p| Err(CaptureError(format!("audio thread panicked: {}", crate::guard::panic_text(&*p)))));
                if let Err(e) = r {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| CaptureError(e.to_string()))?;
        // never wait forever (a PipeWire that does not answer would freeze whoever started this, a window included):
        // after 5 s the capture is told to quit and the start is an error
        #[cfg(test)]
        let wait = STALL_START.with(|s| s.get()).map_or(START_WAIT, |_| std::time::Duration::from_millis(200));
        #[cfg(not(test))]
        let wait = START_WAIT;
        match ready_rx.recv_timeout(wait) {
            Ok(Ok(())) => Ok(AudioCapture { quit: quit_tx, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = quit_tx.send(());
                Err(CaptureError(cast_core::trf("PipeWire did not answer in {s} s", &[("s", START_WAIT.as_secs().to_string())])))
            }
            Err(_) => Err(CaptureError("audio thread".into())),
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct StreamData {
    index: usize,
    sink: Rc<RefCell<Guarded<Box<dyn AudioSink>>>>,
    quit: Rc<dyn Fn()>,
    /// A microphone's: what it is linked to.
    mic: Option<Rc<RefCell<MicGraph>>>,
}

fn format_pod() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS as u32);
    let mut pos = [0; spa::param::audio::MAX_CHANNELS];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    let obj = spa::pod::Object { type_: SpaTypes::ObjectParamFormat.as_raw(), id: ParamType::EnumFormat.as_raw(), properties: info.into() };
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)).map(|(c, _)| c.into_inner()).unwrap_or_default()
}

/// The stream properties that name its device: that device and no other. When it is gone (or never was), the stream
/// stays unlinked, never moved to the default device (which would record a microphone the person did not allow).
fn target_props(target: Option<&str>) -> Vec<(&'static str, String)> {
    match target {
        None => Vec::new(),
        Some(t) => vec![("target.object", t.to_string()), ("node.dont-reconnect", "true".into()), ("node.dont-fallback", "true".into())],
    }
}

fn run(
    targets: Vec<AudioTarget>,
    sink: Box<dyn AudioSink>,
    quit: pw::channel::Receiver<()>,
    ready: &std::sync::mpsc::Sender<Result<(), CaptureError>>,
) -> Result<(), CaptureError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |_| ml.quit());
    let sink = Rc::new(RefCell::new(Guarded::new(sink)));
    let quit_loop: Rc<dyn Fn()> = {
        let ml = mainloop.clone();
        Rc::new(move || ml.quit())
    };
    let pod = format_pod();
    let mut streams = Vec::new();
    let graph: Rc<RefCell<AppGraph>> = Rc::default();
    let mics: Rc<RefCell<MicGraph>> = Rc::default();
    // the media files' sounds taken (until this thread ends)
    let mut files = Vec::new();
    for (index, target) in targets.into_iter().enumerate() {
        let (name, target_name, capture_sink) = match &target {
            AudioTarget::Desktop { sink } => ("kalango-cast-desktop", sink.clone(), true),
            AudioTarget::Mic { source } => {
                let mut m = mics.borrow_mut();
                m.captures.push((index, None));
                if let Some(target) = source {
                    m.named.push(NamedMic::new(index, target.clone()));
                }
                ("kalango-cast-mic", source.clone(), false)
            }
            AudioTarget::App { app } => {
                graph.borrow_mut().captures.push((index, app.clone(), None));
                ("kalango-cast-app-sound", None, false)
            }
            // a media file's: its player's own pieces, on this loop like every other sound
            AudioTarget::Media { path } => {
                let (tx, rx) = pw::channel::channel::<crate::media::Piece>();
                let taking = crate::media::take_sound(std::path::Path::new(path), move |p| {
                    let _ = tx.send(p);
                });
                let (sink, quit) = (sink.clone(), quit_loop.clone());
                let attached = rx.attach(mainloop.loop_(), move |p| {
                    sink.borrow_mut().call(&*quit, |s| s.samples(index, &p.pcm, p.pcm.len() / CHANNELS, p.first_ns));
                });
                files.push((taking, attached));
                continue;
            }
        };
        let app = matches!(target, AudioTarget::App { .. });
        let mut props = pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Production",
            *pw::keys::NODE_NAME => name,
            *pw::keys::APP_NAME => "Kalango Cast",
        };
        if capture_sink {
            props.insert("stream.capture.sink", "true");
        }
        for (k, v) in target_props(target_name.as_deref()) {
            props.insert(k, v);
        }
        let stream = pw::stream::StreamBox::new(&core, name, props)?;
        let linked = (graph.clone(), core.clone(), mics.clone());
        let mic = matches!(target, AudioTarget::Mic { .. }).then(|| mics.clone());
        let listener = stream
            .add_local_listener_with_user_data(StreamData { index, sink: sink.clone(), quit: quit_loop.clone(), mic })
            // a program's capture: its node, once PipeWire has it, is where the program's streams are linked
            .state_changed(move |stream, data, _, new| {
                if !matches!(new, pw::stream::StreamState::Paused | pw::stream::StreamState::Streaming) {
                    return;
                }
                let (graph, core, mics) = &linked;
                let mut g = graph.borrow_mut();
                let node = stream.node_id();
                if let Some(c) = mics.borrow_mut().captures.iter_mut().find(|(i, _)| *i == data.index) {
                    c.1 = Some(node);
                }
                if let Some(c) = g.captures.iter_mut().find(|(i, _, n)| *i == data.index && n.is_none()) {
                    c.2 = Some(node);
                    g.link(core);
                }
            })
            .process(|stream, data| {
                // SAFETY: null or a buffer owned by us until queued back below.
                let buf = unsafe { stream.dequeue_raw_buffer() };
                if buf.is_null() {
                    return;
                }
                // SAFETY: pw_time is plain data; get_time_n fills up to the size we pass.
                let mut t: pw::sys::pw_time = unsafe { std::mem::zeroed() };
                // SAFETY: the stream is valid during its own callback.
                unsafe { pw::sys::pw_stream_get_time_n(stream.as_raw_ptr(), &mut t, std::mem::size_of::<pw::sys::pw_time>()) };
                // (a microphone's capture linked to something else: not its sound)
                if data.mic.as_ref().is_none_or(|m| m.borrow().hears(data.index)) {
                    // SAFETY: buf is valid until queued.
                    unsafe { deliver(data, buf, &t) };
                }
                // SAFETY: given back once.
                unsafe { stream.queue_raw_buffer(buf) };
            })
            .register()?;
        let mut params = [Pod::from_bytes(&pod).ok_or_else(|| CaptureError("pod".into()))?];
        stream.connect(
            Direction::Input,
            None,
            // (no RT_PROCESS: the callbacks run on this thread's loop, where the shared sink lives; a program's capture
            // is linked by us, never by the session manager)
            if app { pw::stream::StreamFlags::MAP_BUFFERS } else { pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS },
            &mut params,
        )?;
        streams.push((stream, listener));
    }
    // the programs' playback streams and the ports, as they come and go: each program's linked into its capture
    let registry = core.get_registry_rc()?;
    let watched = !graph.borrow().captures.is_empty() || !mics.borrow().captures.is_empty();
    let _registry_listener = watched.then(|| {
        let (graph, graph2, core) = (graph.clone(), graph.clone(), core.clone());
        let (mics, mics2) = (mics.clone(), mics.clone());
        registry
            .add_listener_local()
            .global(move |g| {
                let Some(props) = g.props else { return };
                let id_of = |k: &str| props.get(k).and_then(|v| v.parse::<u32>().ok());
                let named = !mics.borrow().named.is_empty();
                match (&g.type_, props.get("media.class")) {
                    (pw::types::ObjectType::Node, Some(class)) => {
                        let mut m = mics.borrow_mut();
                        m.node(g.id, class);
                        if let (true, Some(name)) = (named, props.get("node.name")) {
                            let facts = NodeFacts { device_id: id_of("device.id"), client_id: id_of("client.id") };
                            m.mic_node(class, MicNode { id: g.id, name: name.to_string(), facts }, props.get("object.serial"));
                        }
                    }
                    (pw::types::ObjectType::Link, _) => {
                        let node = |k| props.get(k).and_then(|n| n.parse().ok());
                        if let (Some(from), Some(to)) = (node("link.output.node"), node("link.input.node")) {
                            mics.borrow_mut().links.push((g.id, from, to));
                        }
                    }
                    // (what tells a named microphone back from a program's node in its name, as in `list_devices`)
                    (pw::types::ObjectType::Device, class) if named => {
                        let sound = class == Some("Audio/Device") && matches!(props.get("device.api"), Some("alsa" | "bluez5"));
                        let card = props.get("device.name").or_else(|| props.get("api.alsa.path")).map(str::to_string);
                        mics.borrow_mut().device(CardFacts { device: DeviceFacts { id: g.id, client_id: id_of("client.id"), sound }, card });
                    }
                    (pw::types::ObjectType::Client, _) if named => mics.borrow_mut().client(ClientFacts {
                        id: g.id,
                        pid: id_of("pipewire.sec.pid"),
                        unrestricted: props.get("pipewire.access") == Some("unrestricted"),
                    }),
                    _ => {}
                }
                let changes = matches!(g.type_, pw::types::ObjectType::Node | pw::types::ObjectType::Device | pw::types::ObjectType::Client);
                if named && changes && mics.borrow_mut().settle(system_manager) {
                    mics.borrow_mut().link_back(&graph.borrow().ports, &core);
                }
                let mut gr = graph.borrow_mut();
                match g.type_ {
                    pw::types::ObjectType::Node if props.get("media.class") == Some(PLAYBACK) => {
                        let (binary, name) = (props.get("application.process.binary"), props.get("application.name"));
                        if is_ours(&[binary, name, props.get("node.name")]) {
                            return;
                        }
                        let taking: Vec<usize> = gr.captures.iter().filter(|(_, a, _)| a.matches(binary, name)).map(|(i, _, _)| *i).collect();
                        gr.streams.extend(taking.into_iter().map(|i| (g.id, i)));
                    }
                    pw::types::ObjectType::Port => {
                        let (Some(node), Some(dir)) = (props.get("node.id").and_then(|n| n.parse().ok()), props.get("port.direction")) else {
                            return;
                        };
                        let channel = props.get("audio.channel").unwrap_or_default().to_string();
                        gr.ports.push(PortFacts { id: g.id, node, output: dir == "out", channel });
                        // (a named microphone back: its ports linked to its capture as they come)
                        mics.borrow_mut().link_back(&gr.ports, &core);
                    }
                    _ => return,
                }
                gr.link(&core);
            })
            .global_remove(move |id| {
                graph2.borrow_mut().removed(id);
                mics2.borrow_mut().removed(id);
            })
            .register()
    });
    // the clock, on this loop like the sound (the sink lives here)
    let tick = {
        let (sink, quit) = (sink.clone(), quit_loop.clone());
        mainloop.loop_().add_timer(move |_| sink.borrow_mut().call(&*quit, |s| s.tick(cast_core::clock::monotonic_ns())))
    };
    let _ = tick.update_timer(Some(TICK), Some(TICK));
    let _ = ready.send(Ok(()));
    mainloop.run();
    // (the links first: they go with this client anyway)
    graph.borrow_mut().links.clear();
    for (s, _) in &streams {
        let _ = s.disconnect();
    }
    Ok(())
}

/// The monotonic time of a buffer's first sample from the stream timing: the cycle's time minus the samples'
/// delay (the device and graph latency, in the graph's rate) and the buffer's own length.
/// Saturating: odd timing from the graph never overflows (it runs inside the callback's guard all the same).
pub fn first_sample_ns(now: i64, delay_ticks: i64, rate_num: u32, rate_denom: u32, frames: usize) -> i64 {
    let delay_ns = if rate_denom > 0 {
        (delay_ticks as i128 * rate_num as i128 * 1_000_000_000 / rate_denom as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64
    } else {
        0
    };
    let length_ns = (frames as i128 * 1_000_000_000 / RATE as i128).min(i64::MAX as i128) as i64;
    now.saturating_sub(delay_ns).saturating_sub(length_ns)
}

#[cfg(test)]
thread_local! {
    /// Test seam: reading the next buffer panics (it must be caught by the guard, never reach PipeWire's C frames).
    static PANIC_IN_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The samples of a buffer: (interleaved F32 samples, frames), or None for an empty or malformed buffer.
///
/// # Safety
/// `buf` must be a dequeued, not yet queued pw_buffer of a stream with the F32 stereo format, mapped (MAP_BUFFERS).
unsafe fn buffer_samples<'a>(buf: *mut pw::sys::pw_buffer) -> Option<(&'a [f32], usize)> {
    #[cfg(test)]
    if PANIC_IN_READ.with(std::cell::Cell::get) {
        panic!("injected panic reading the buffer");
    }
    // SAFETY: guaranteed by the caller.
    let spa_buf = unsafe { (*buf).buffer };
    if spa_buf.is_null() {
        return None;
    }
    // SAFETY: spa_buf valid; datas has n_datas entries.
    let (n, datas) = unsafe { ((*spa_buf).n_datas, (*spa_buf).datas) };
    if n == 0 || datas.is_null() {
        return None;
    }
    // SAFETY: datas[0] exists.
    let d = unsafe { &*datas };
    if d.data.is_null() || d.chunk.is_null() {
        return None;
    }
    // SAFETY: the chunk is set by PipeWire.
    let c = unsafe { &*d.chunk };
    let offset = (c.offset as usize).min(d.maxsize as usize);
    let size = (c.size as usize).min(d.maxsize as usize - offset);
    let frames = size / (CHANNELS * 4);
    if frames == 0 {
        return None;
    }
    // SAFETY: MAP_BUFFERS mapped maxsize bytes at data; offset + size stay inside; F32 samples are 4-byte aligned.
    let pcm = unsafe { std::slice::from_raw_parts((d.data as *const u8).add(offset) as *const f32, frames * CHANNELS) };
    Some((pcm, frames))
}

/// Hands a buffer to the sink. Everything, reading the buffer and the timing included, runs inside the sink's guard:
/// a panic anywhere here becomes the sink's failure and stops the loop, never an unwind into PipeWire's C frames.
///
/// # Safety
/// As [`buffer_samples`].
unsafe fn deliver(data: &mut StreamData, buf: *mut pw::sys::pw_buffer, t: &pw::sys::pw_time) {
    let index = data.index;
    let quit = data.quit.clone();
    let (now, delay, num, denom) = (t.now, t.delay, t.rate.num, t.rate.denom);
    data.sink.borrow_mut().call(&*quit, |sink| {
        // SAFETY: guaranteed by the caller.
        let Some((pcm, frames)) = (unsafe { buffer_samples(buf) }) else { return };
        let first = first_sample_ns(now, delay, num, denom, frames);
        sink.samples(index, pcm, frames, first);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sound node is a sound card's only on server-set facts: made, with the ALSA device it names, by the session
    /// manager. A null sink a program made with `media.class` "Audio/Sink" (round 20) is not; nor is a node that names a
    /// real card but was made by another client, nor anything when the session manager cannot be told.
    #[test]
    fn only_the_session_managers_card_nodes_are_not_virtual() {
        let is_manager = |pid: u32| pid == 100;
        let clients = [
            ClientFacts { id: 30, pid: Some(100), unrestricted: true },
            ClientFacts { id: 33, pid: Some(100), unrestricted: true },
            ClientFacts { id: 31, pid: Some(200), unrestricted: true },
        ];
        let devices = [DeviceFacts { id: 40, client_id: Some(30), sound: true }, DeviceFacts { id: 41, client_id: Some(31), sound: false }];
        let wp = session_manager(&clients, &devices, is_manager);
        assert_eq!(wp, vec![30, 33], "the manager's clients (WirePlumber has several)");
        let card = NodeFacts { device_id: Some(40), client_id: Some(30) };
        assert!(device_backed(card, &devices, &wp), "the card's output");
        for (fake, what) in [
            (NodeFacts { device_id: None, client_id: Some(31) }, "a program's null sink"),
            (NodeFacts { device_id: Some(40), client_id: Some(31) }, "a program's node naming the real card"),
            (NodeFacts { device_id: Some(41), client_id: Some(31) }, "a program's own device"),
            (NodeFacts { device_id: None, client_id: Some(30) }, "the session manager's null sink (a loopback)"),
            (NodeFacts { device_id: Some(40), client_id: Some(33) }, "another client's node naming the card"),
            (NodeFacts { device_id: Some(40), client_id: None }, "no client said"),
        ] {
            assert!(!device_backed(fake, &devices, &wp), "{what}");
        }
        // sandboxed: not the manager
        let sandboxed = [ClientFacts { id: 30, pid: Some(100), unrestricted: false }];
        assert!(session_manager(&sandboxed, &devices, is_manager).is_empty());
        assert!(!device_backed(card, &devices, &[]), "nothing trusted: everything warned about");
        // two processes claim to be the manager: trust none
        let two = [ClientFacts { id: 30, pid: Some(100), unrestricted: true }, ClientFacts { id: 32, pid: Some(101), unrestricted: true }];
        assert!(session_manager(&two, &devices, |p| p == 100 || p == 101).is_empty());
        // another unsandboxed client made a sound card: trust none
        let cards_elsewhere = [DeviceFacts { id: 40, client_id: Some(30), sound: true }, DeviceFacts { id: 42, client_id: Some(31), sound: true }];
        assert!(session_manager(&clients, &cards_elsewhere, is_manager).is_empty());
    }

    /// The session manager's binary only at its system path, root's and writable by nobody else (" (deleted)" after an
    /// upgrade is still it); a copy named `wireplumber` anywhere else is not. And a real process running such a copy (a
    /// copy of `sleep` named wireplumber in a temporary folder) is not taken for the session manager.
    #[test]
    fn a_copy_named_wireplumber_is_not_the_session_manager() {
        assert!(manager_binary("/usr/bin/wireplumber", 0, 0o100755));
        assert!(manager_binary("/usr/bin/wireplumber (deleted)", 0, 0o100755));
        assert!(manager_binary("/usr/bin/pipewire-media-session", 0, 0o100755));
        assert!(!manager_binary("/home/me/bin/wireplumber", 0, 0o100755), "elsewhere");
        assert!(!manager_binary("/tmp/x/wireplumber", 1000, 0o100755));
        assert!(!manager_binary("/usr/bin/wireplumber", 1000, 0o100755), "not root's");
        assert!(!manager_binary("/usr/bin/wireplumber", 0, 0o100775), "group-writable");
        assert!(!manager_binary("/usr/bin/wireplumber", 0, 0o100757), "writable by others");
        assert!(manager_process("/usr/bin/wireplumber", 0, 0o100755, 1000, 1000));
        assert!(!manager_process("/usr/bin/wireplumber", 0, 0o100755, 1001, 1000), "another user's session manager");
        assert!(!manager_process("/tmp/wireplumber", 1000, 0o100755, 1000, 1000));
        let dir = cast_core::testing::path("cast-capture-fake-wp");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("wireplumber");
        let sleep = ["/usr/bin/sleep", "/bin/sleep"].into_iter().find(|p| std::path::Path::new(p).exists()).expect("sleep");
        std::fs::copy(sleep, &fake).unwrap();
        // (a copy just written may be "busy" for a moment if another test thread forks: try again)
        let mut child = None;
        for _ in 0..100 {
            match std::process::Command::new(&fake).arg("30").spawn() {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(std::time::Duration::from_millis(10)),
                Err(e) => panic!("{e}"),
            }
        }
        let mut child = child.expect("the copy runs");
        // a child just spawned may still be this test's binary for a moment (the copy not in place yet): waited for,
        // or the check below would pass on the wrong program
        let fake_real = std::fs::canonicalize(&fake).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_link(format!("/proc/{}/exe", child.id())).ok().as_deref() != Some(fake_real.as_path()) {
            assert!(std::time::Instant::now() < end, "the child never ran the copy");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!system_manager(child.id()), "a copy named wireplumber");
        let clients = [ClientFacts { id: 30, pid: Some(child.id()), unrestricted: true }];
        assert!(session_manager(&clients, &[], system_manager).is_empty());
        let _ = (child.kill(), child.wait());
        assert!(!system_manager(std::process::id()), "this test is not it either");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A PipeWire that never answers: the start is an error after the wait, never a freeze (the window that started it
    /// stays alive).
    /// A duplex node is neither the computer's sound nor a microphone: it is never offered (its capture side would be
    /// recorded under "computer sound").
    #[test]
    fn a_duplex_node_is_neither_a_sink_nor_a_source() {
        assert_eq!(device_kind("Audio/Sink"), Some(true));
        assert_eq!(device_kind("Audio/Sink/Virtual"), Some(true));
        assert_eq!(device_kind("Audio/Source"), Some(false));
        assert_eq!(device_kind("Audio/Source/Virtual"), Some(false));
        assert_eq!(device_kind("Audio/Duplex"), None);
        assert_eq!(device_kind("Video/Source"), None);
        assert_eq!(device_kind(""), None);
    }

    /// A named device is that device only: the session manager is told not to move the stream to another one (the
    /// default) when it is missing; the defaults name none.
    /// A named microphone unplugged and plugged back is a new node: taken for it (and linked to its capture: F26) only
    /// when the node it named is gone and the new one is the session manager's, on a device of the session manager's on
    /// the very same card. A node a program forges (the name, a device it says is behind it, a device it made itself on
    /// the card's name, another card's) is never taken, nor any node while the first is there, nor anything for a
    /// microphone that was no sound card's.
    #[test]
    fn a_named_microphone_back_is_only_its_own_card_s() {
        const WP: u32 = 100;
        const NAME: &str = "alsa_input.usb-Headset-00.mono-fallback";
        const USB: &str = "alsa_card.usb-Headset-00";
        let is_manager = |pid: u32| pid == WP;
        let client = |id, pid, unrestricted| ClientFacts { id, pid: Some(pid), unrestricted };
        let card =
            |id, client: u32, name: &str| CardFacts { device: DeviceFacts { id, client_id: Some(client), sound: true }, card: Some(name.into()) };
        let node = |id, name: &str, device: Option<u32>, client: u32| MicNode {
            id,
            name: name.into(),
            facts: NodeFacts { device_id: device, client_id: Some(client) },
        };
        // the session manager (client 3), a program of the person's (7, unsandboxed), a sandboxed one (8); the
        // microphone named by its serial "77": node 50 on the headset's card (device 10)
        let start = |original: MicNode| {
            let mut g = MicGraph::default();
            g.named.push(NamedMic::new(0, "77".into()));
            g.client(client(3, WP, true));
            g.client(client(7, 200, true));
            g.client(client(8, 300, false));
            g.device(card(10, 3, USB));
            g.mic_node("Audio/Source", original, Some("77"));
            assert!(!g.settle(is_manager));
            g
        };
        let unplugged = |g: &mut MicGraph| {
            g.removed(50);
            g.removed(10);
            assert!(!g.settle(is_manager));
        };
        let back = |g: &MicGraph| g.named[0].back;
        let usb = node(50, NAME, Some(10), 3);

        let mut g = start(usb.clone());
        assert_eq!(g.named[0].was.as_ref().and_then(|w| w.card.as_deref()), Some(USB), "its card, learnt while it is there");
        // the same card's node while the first is still there: not it back
        g.device(card(12, 3, USB));
        g.mic_node("Audio/Source", node(60, NAME, Some(12), 3), None);
        assert!(!g.settle(is_manager));
        // nor once the first left: it came before
        unplugged(&mut g);
        assert_eq!(back(&g), None);

        // forged, each after the microphone left: never taken
        let forged: [(&str, Vec<CardFacts>, MicNode); 6] = [
            ("the name, the gone device said behind it", vec![], node(61, NAME, Some(10), 7)),
            ("the name, no device", vec![], node(61, NAME, None, 7)),
            ("the name, the card's device of the session manager said behind it", vec![card(12, 3, USB)], node(61, NAME, Some(12), 7)),
            ("the name, from a sandboxed program", vec![card(12, 3, USB)], node(61, NAME, Some(12), 8)),
            ("a device of its own on the card's name", vec![card(12, 7, USB)], node(61, NAME, Some(12), 7)),
            ("the session manager's, on another card", vec![card(12, 3, "alsa_card.pci-0000_00_1f.3")], node(61, NAME, Some(12), 3)),
        ];
        for (what, cards, forged) in forged {
            let mut g = start(usb.clone());
            unplugged(&mut g);
            for c in cards {
                g.device(c);
            }
            g.mic_node("Audio/Source", forged, None);
            assert!(!g.settle(is_manager), "{what}");
            assert_eq!(back(&g), None, "{what}");
            assert_eq!(g.named[0].refused, [61], "said: {what}");
        }
        // with a program making sound cards, nothing is told apart: not even the true one is taken
        let mut g = start(usb.clone());
        unplugged(&mut g);
        g.device(card(13, 7, "alsa_card.usb-Other"));
        g.device(card(12, 3, USB));
        g.mic_node("Audio/Source", node(61, NAME, Some(12), 3), None);
        assert_eq!(back(&g), None);
        // another name on the card, a sink in its name: not looked at
        let mut g = start(usb.clone());
        unplugged(&mut g);
        g.device(card(12, 3, USB));
        g.mic_node("Audio/Source", node(61, "alsa_input.usb-Headset-00.analog-stereo", Some(12), 3), None);
        g.mic_node("Audio/Sink", node(62, NAME, Some(12), 3), None);
        assert!(!g.settle(is_manager));
        assert!(g.named[0].refused.is_empty());

        // the microphone back: its card again, the session manager's node in its name: taken; and each time again
        let mut g = start(usb.clone());
        unplugged(&mut g);
        g.device(card(12, 3, USB));
        g.mic_node("Audio/Source", node(61, NAME, Some(12), 3), None);
        assert!(g.settle(is_manager));
        assert_eq!(back(&g), Some(61));
        assert!(!g.settle(is_manager), "taken once");
        g.removed(61);
        g.removed(12);
        assert_eq!(back(&g), None);
        g.device(card(14, 3, USB));
        g.mic_node("Audio/Source", node(63, NAME, Some(14), 3), None);
        assert!(g.settle(is_manager));
        assert_eq!(back(&g), Some(63));

        // the device came after the node it named (the registry's order): its card is learnt all the same
        let mut g = MicGraph::default();
        g.named.push(NamedMic::new(0, "77".into()));
        g.mic_node("Audio/Source", usb.clone(), Some("77"));
        g.client(client(3, WP, true));
        assert!(!g.settle(is_manager));
        g.device(card(10, 3, USB));
        assert!(!g.settle(is_manager));
        assert_eq!(g.named[0].was.as_ref().and_then(|w| w.card.as_deref()), Some(USB));

        // a microphone that was no sound card's (a virtual one, a program's): never known again, the same node or not
        let mut g = start(node(50, "lab-vmic", None, 7));
        unplugged(&mut g);
        g.mic_node("Audio/Source/Virtual", node(61, "lab-vmic", None, 7), None);
        g.device(card(12, 3, USB));
        g.mic_node("Audio/Source", node(62, "lab-vmic", Some(12), 3), None);
        assert!(!g.settle(is_manager));
        assert_eq!(back(&g), None);
        assert_eq!(g.named[0].refused, [61, 62]);
    }

    #[test]
    fn a_named_device_never_falls_back_to_another() {
        assert!(target_props(None).is_empty());
        let p = target_props(Some("42"));
        assert!(p.contains(&("target.object", "42".to_string())));
        assert!(p.contains(&("node.dont-reconnect", "true".to_string())));
        assert!(p.contains(&("node.dont-fallback", "true".to_string())));
    }

    #[test]
    fn a_start_waits_for_pipewire_five_seconds() {
        assert_eq!(START_WAIT, std::time::Duration::from_secs(5), "long enough for a busy PipeWire, short enough for a window");
    }

    #[test]
    fn a_pipewire_that_never_answers_is_an_error_not_a_freeze() {
        struct Nothing;
        impl AudioSink for Nothing {
            fn samples(&mut self, _: usize, _: &[f32], _: usize, _: i64) {}
        }
        STALL_START.with(|s| s.set(Some(())));
        let t0 = std::time::Instant::now();
        let r = AudioCapture::start(Vec::new(), Box::new(Nothing));
        STALL_START.with(|s| s.set(None));
        let e = r.err().expect("an error");
        assert!(e.0.contains(&cast_core::trf("PipeWire did not answer in {s} s", &[("s", "5".into())])), "{}", e.0);
        assert!(t0.elapsed() < std::time::Duration::from_millis(900), "the wait ends, it does not wait for the thread");
    }
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct Sink {
        got: Arc<AtomicUsize>,
        failed: Arc<Mutex<Option<String>>>,
        panic: bool,
    }

    impl AudioSink for Sink {
        fn samples(&mut self, _index: usize, pcm: &[f32], frames: usize, _first_ns: i64) {
            assert_eq!(pcm.len(), frames * CHANNELS);
            if self.panic {
                panic!("the sink exploded");
            }
            self.got.fetch_add(frames, Ordering::SeqCst);
        }
        fn failed(&mut self, why: &str) {
            *self.failed.lock().unwrap() = Some(why.to_string());
        }
    }

    /// The audio callback's path goes through the guard: a panic in the sink (or in reading the buffer) is the sink's
    /// failure and stops the loop, and nothing reaches it after. Built on a real pw_buffer in memory.
    #[test]
    fn the_audio_callback_is_guarded() {
        let mut samples = vec![0f32; 480 * CHANNELS];
        // SAFETY: plain C structs (bindgen), zero is a valid value for each.
        let mut chunk: spa::sys::spa_chunk = unsafe { std::mem::zeroed() };
        chunk.size = (samples.len() * 4) as u32;
        // SAFETY: as above.
        let mut d: spa::sys::spa_data = unsafe { std::mem::zeroed() };
        d.data = samples.as_mut_ptr().cast();
        d.maxsize = (samples.len() * 4) as u32;
        d.chunk = &mut chunk;
        // SAFETY: as above.
        let mut sb: spa::sys::spa_buffer = unsafe { std::mem::zeroed() };
        sb.n_datas = 1;
        sb.datas = &mut d;
        // SAFETY: as above.
        let mut pwb: pw::sys::pw_buffer = unsafe { std::mem::zeroed() };
        pwb.buffer = &mut sb;
        // SAFETY: as above.
        let mut t: pw::sys::pw_time = unsafe { std::mem::zeroed() };
        t.now = 1_000_000_000;
        t.rate.num = 1;
        t.rate.denom = 48_000;
        t.delay = i64::MAX; // absurd timing: saturates instead of overflowing

        let (got, failed, quits) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None)), Rc::new(Cell::new(0)));
        let q = quits.clone();
        let make = |panic| StreamData {
            index: 0,
            sink: Rc::new(RefCell::new(Guarded::new(Box::new(Sink { got: got.clone(), failed: failed.clone(), panic }) as Box<dyn AudioSink>))),
            quit: {
                let q = q.clone();
                Rc::new(move || q.set(q.get() + 1))
            },
            mic: None,
        };
        let mut ok = make(false);
        // SAFETY: pwb points at live memory laid out as PipeWire would.
        unsafe { deliver(&mut ok, &mut pwb, &t) };
        assert_eq!((got.load(Ordering::SeqCst), quits.get()), (480, 0));

        let mut bad = make(true);
        // SAFETY: as above.
        unsafe { deliver(&mut bad, &mut pwb, &t) };
        assert_eq!(failed.lock().unwrap().as_deref(), Some("the sink exploded"), "the sink is told");
        assert_eq!(quits.get(), 1, "the loop is stopped");
        // SAFETY: as above.
        unsafe { deliver(&mut bad, &mut pwb, &t) };
        assert_eq!((got.load(Ordering::SeqCst), quits.get()), (480, 1), "nothing reaches a failed sink");

        // a panic in reading the buffer itself (not in the sink) is caught by the guard too
        let mut fresh = make(false);
        PANIC_IN_READ.with(|p| p.set(true));
        // SAFETY: as above.
        unsafe { deliver(&mut fresh, &mut pwb, &t) };
        PANIC_IN_READ.with(|p| p.set(false));
        assert_eq!(failed.lock().unwrap().as_deref(), Some("injected panic reading the buffer"), "the sink is told");
        assert_eq!(quits.get(), 2, "and the loop is stopped");
    }

    /// Which input of a capture each output of a program's stream goes to: the same channel, a mono stream to both, any
    /// other channel by its place (nothing it plays is left out).
    #[test]
    fn a_programs_ports_go_to_the_capture_by_channel() {
        let s = |v: &[(u32, &str)]| v.iter().map(|(i, c)| (*i, c.to_string())).collect::<Vec<_>>();
        let ins = s(&[(10, "FL"), (11, "FR")]);
        assert_eq!(port_pairs(&s(&[(1, "FL"), (2, "FR")]), &ins), [(1, 10), (2, 11)]);
        assert_eq!(port_pairs(&s(&[(2, "FR"), (1, "FL")]), &ins), [(2, 11), (1, 10)]);
        assert_eq!(port_pairs(&s(&[(1, "MONO")]), &ins), [(1, 10), (1, 11)]);
        assert_eq!(port_pairs(&s(&[(1, "")]), &ins), [(1, 10), (1, 11)], "a port that says no channel: mono");
        // the stream's ports come one by one: its left alone is the left only, never both
        assert_eq!(port_pairs(&s(&[(1, "FL")]), &ins), [(1, 10)]);
        // the capture's ports too: nothing until both are known (never the right channel into the left)
        assert!(port_pairs(&s(&[(1, "FL"), (2, "FR")]), &ins[..1]).is_empty());
        // 5.1: front by name, the rest by place
        let surround = s(&[(1, "FL"), (2, "FR"), (3, "FC"), (4, "LFE"), (5, "RL"), (6, "RR")]);
        assert_eq!(port_pairs(&surround, &ins), [(1, 10), (2, 11), (3, 10), (4, 11), (5, 10), (6, 11)]);
        assert!(port_pairs(&surround, &[]).is_empty(), "no capture port yet: nothing");
    }

    /// A program is known by its binary when its streams say one, else by its name; Kalango Cast's own streams are never
    /// offered; each program is listed once, with its streams counted, by the name people read.
    #[test]
    fn a_program_is_known_by_its_binary_then_its_name() {
        let ff = AppSound::of(Some("firefox"), Some("Firefox")).unwrap();
        assert!(ff.matches(Some("firefox"), Some("Other")), "its binary decides");
        assert!(!ff.matches(Some("chrome"), Some("Firefox")), "a name alone is not it");
        let named = AppSound::of(None, Some("Lab Player")).unwrap();
        assert!(named.matches(Some("anything"), Some("Lab Player")) && !named.matches(Some("x"), Some("Lab")));
        assert_eq!(AppSound::of(Some("  "), None), None, "says nothing: none");
        assert_eq!(named.label(), "Lab Player");
        assert_eq!(AppSound::of(Some("mpv"), None).unwrap().label(), "mpv");
        for ours in ["Kalango Cast", "kalango-castd", "kalango-cast-app", "PipeWire ALSA [kalango-cast-app]", "alsa_playback.kalango-cast-app"] {
            assert!(is_ours(&[None, Some(ours)]) && is_ours(&[Some(ours), Some("x")]) && is_ours(&[None, None, Some(ours)]), "{ours}");
        }
        for other in ["Firefox", "PipeWire ALSA [mpv]", "alsa_playback.kalango-audio", "kalango-audio", ""] {
            assert!(!is_ours(&[Some(other), None, Some(other)]), "{other}");
        }
        let listed = count_apps(vec![ff.clone(), named.clone(), ff.clone(), AppSound::of(Some("mpv"), None).unwrap()]);
        assert_eq!(
            listed.iter().map(|(a, n)| (a.label().to_string(), *n)).collect::<Vec<_>>(),
            [("Firefox".to_string(), 2), ("Lab Player".into(), 1), ("mpv".into(), 1)]
        );
    }

    /// With no microphone the session manager links our capture to what a sink plays: that is never taken for one. What a
    /// microphone's capture gets counts only while everything linked to it is a source.
    #[test]
    fn what_a_sink_plays_is_never_the_microphone() {
        let mut g = MicGraph { captures: vec![(0, None), (2, None)], ..MicGraph::default() };
        for (id, class) in [(10, "Audio/Sink"), (11, "Audio/Source"), (12, "Stream/Output/Audio"), (13, "Audio/Source/Virtual"), (14, "Audio/Duplex")]
        {
            g.node(id, class);
        }
        g.links.push((100, 11, 50));
        assert!(!g.hears(0), "its node is not known yet");
        g.captures[0].1 = Some(50);
        g.captures[1].1 = Some(51);
        assert!(g.hears(0) && !g.hears(2) && !g.hears(1), "only the one linked to a source");
        // unplugged: the link goes, and another comes from the sink
        g.removed(100);
        assert!(!g.hears(0), "linked to nothing");
        g.links.push((101, 10, 50));
        assert!(!g.hears(0), "what a sink plays");
        for other in [11, 13, 14] {
            g.links.push((102, other, 50));
            assert!(!g.hears(0), "a source and what a sink plays, mixed");
            g.links.retain(|l| l.0 != 101);
            assert!(g.hears(0), "node {other}");
            g.links[0] = (101, 10, 50);
        }
        g.links = vec![(103, 12, 50)];
        assert!(!g.hears(0), "a program's sound");
        // a source that left: its number may be another's later
        g.links = vec![(104, 11, 50)];
        g.removed(11);
        assert!(!g.hears(0));
    }

    /// A stand-in program for the tests: a playback stream named `name` that plays the constant `value` on both channels
    /// (what a capture holds then tells which streams were mixed into it), sent to the test's own null sink `sink` and
    /// never to another device, until dropped.
    struct Player {
        quit: pw::channel::Sender<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.quit.send(());
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn player(name: &str, sink: &str, value: f32) -> Player {
        let (quit, rx) = pw::channel::channel::<()>();
        let (name, sink) = (name.to_string(), sink.to_string());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            pw::init();
            let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
            let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
            let core = ctx.connect_rc(None).unwrap();
            let ml2 = ml.clone();
            let _q = rx.attach(ml.loop_(), move |_| ml2.quit());
            let props = pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::APP_NAME => name.as_str(),
                "target.object" => sink.as_str(),
                "node.dont-reconnect" => "true",
                "node.dont-fallback" => "true",
            };
            let stream = pw::stream::StreamBox::new(&core, &name, props).unwrap();
            let _l = stream
                .add_local_listener_with_user_data(value)
                .process(|stream, value| {
                    let Some(mut buf) = stream.dequeue_buffer() else { return };
                    let datas = buf.datas_mut();
                    let Some(d) = datas.first_mut() else { return };
                    let n = {
                        let Some(bytes) = d.data() else { return };
                        let n = bytes.len() / 4;
                        for c in bytes.chunks_exact_mut(4) {
                            c.copy_from_slice(&value.to_le_bytes());
                        }
                        n
                    };
                    let chunk = d.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = (CHANNELS * 4) as i32;
                    *chunk.size_mut() = (n * 4) as u32;
                })
                .register()
                .unwrap();
            let pod = format_pod();
            let mut params = [Pod::from_bytes(&pod).unwrap()];
            stream
                .connect(Direction::Output, None, pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS, &mut params)
                .unwrap();
            let _ = ready_tx.send(());
            ml.run();
            let _ = stream.disconnect();
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the player started");
        Player { quit, thread: Some(thread) }
    }

    /// A null sink of the test's own: the graph's clock for the players and the capture, and where the players play (no
    /// device is ever played to).
    fn null_sink(name: &str) -> Player {
        let (quit, rx) = pw::channel::channel::<()>();
        let name = name.to_string();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            pw::init();
            let ml = pw::main_loop::MainLoopRc::new(None).unwrap();
            let ctx = pw::context::ContextRc::new(&ml, None).unwrap();
            let core = ctx.connect_rc(None).unwrap();
            let props = pw::properties::properties! {
                "factory.name" => "support.null-audio-sink",
                "node.name" => name.as_str(),
                "node.description" => "Kalango Cast test",
                "media.class" => "Audio/Sink",
                "audio.position" => "[ FL FR ]",
                "audio.rate" => "48000",
                "object.linger" => "false",
            };
            let node: pw::node::Node = core.create_object("adapter", &props).unwrap();
            let ml2 = ml.clone();
            let _q = rx.attach(ml.loop_(), move |_| ml2.quit());
            let _ = ready_tx.send(());
            ml.run();
            drop(node);
        });
        ready_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the null sink started");
        Player { quit, thread: Some(thread) }
    }

    /// What the capture of a program's sound holds now: the newest buffer's first sample of each channel.
    struct Level(Arc<Mutex<Option<(f32, f32)>>>);

    impl AudioSink for Level {
        fn samples(&mut self, _index: usize, pcm: &[f32], frames: usize, _first_ns: i64) {
            if frames > 0 {
                *self.0.lock().unwrap() = Some((pcm[0], pcm[1]));
            }
        }
    }

    /// The sound of one program, in a PipeWire of the test's environment (skipped where there is none; run with a private
    /// one: nothing here is played to a device): what it plays is captured, and only what it plays (another program's
    /// is not), every stream of it mixed in, the ones it opens later too, the ones it closes leaving; and it is listed
    /// among the programs playing sound.
    #[test]
    fn the_sound_of_one_program_and_only_it() {
        if audio_devices().is_err() {
            eprintln!("no PipeWire here: skipped");
            return;
        }
        let pid = std::process::id();
        let sink_name = format!("kalango-cast-test-sink-{pid}");
        let _sink = null_sink(&sink_name);
        let (ours, theirs) = (format!("Kalango Test Player {pid}"), format!("Kalango Other Player {pid}"));
        let first = player(&ours, &sink_name, 0.25);
        let _other = player(&theirs, &sink_name, 0.5);
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !f() {
                assert!(std::time::Instant::now() < end, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        wait("the program is listed", &|| app_sounds().is_ok_and(|l| l.iter().any(|(a, n)| a.name == ours && *n == 1)));
        let level = Arc::new(Mutex::new(None));
        let app = AppSound { binary: String::new(), name: ours.clone() };
        let capture = AudioCapture::start(vec![AudioTarget::App { app }], Box::new(Level(level.clone()))).expect("the capture starts");
        let near = |want: f32| {
            let l = level.clone();
            move || l.lock().unwrap().is_some_and(|(a, b)| (a - want).abs() < 0.01 && (b - want).abs() < 0.01)
        };
        wait("its sound, and only its", &near(0.25));
        // it opens another stream: mixed in
        let second = player(&ours, &sink_name, 0.125);
        wait("its new stream mixed in", &near(0.375));
        drop(first);
        wait("its closed stream gone", &near(0.125));
        drop(second);
        drop(capture);
        eprintln!("the program's sound was captured alone, its streams followed as they came and went");
    }

    #[test]
    fn odd_timing_saturates() {
        assert_eq!(first_sample_ns(i64::MIN, i64::MAX, u32::MAX, 1, usize::MAX), i64::MIN);
        assert_eq!(first_sample_ns(i64::MAX, i64::MIN, u32::MAX, 1, 0), i64::MAX);
    }

    #[test]
    fn the_first_sample_is_before_the_cycle_by_the_delay_and_the_buffer() {
        // cycle at 10 s, 1024 ticks of delay at 1/48000, 480 frames: 21.33 ms + 10 ms earlier
        let t = first_sample_ns(10_000_000_000, 1024, 1, 48_000, 480);
        assert_eq!(t, 10_000_000_000 - 21_333_333 - 10_000_000);
        assert_eq!(first_sample_ns(5, 100, 1, 0, 0), 5, "no rate: no delay");
    }
}
