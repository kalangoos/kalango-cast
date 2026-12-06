//! kalango-cast-damage: a damage-driven video source for Kalango Cast's tests (what niri does: frames only when the
//! screen changes). A PipeWire `Video/Source` node (shared memory, BGRx) that sends bursts of solid-color frames and
//! nothing in between, while staying connected (a still screen).
//!
//! `kalango-cast-damage [--name NODE] [--size WxH] [--bursts N] [--every MS] [--offsets MS,MS,...] [--start MS]`: burst
//! `b` starts at `start + b·every` ms after the first consumer connects, with a frame at each offset; frame `k` (from 0)
//! is the color `color(k)` all over. Prints `ready` once it is a node, then one line per frame sent: `frame K R G B
//! MONOTONIC_NS`, and `done` after the last burst (it then stays still until killed).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use cast_core::monotonic_ns;
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::VideoFormat;
use spa::param::ParamType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{Pod, Property, PropertyFlags, Value};
use spa::utils::{Direction, Fraction, Rectangle, SpaTypes};

/// Frame `k`'s color (R, G, B): far apart, so a decoded frame tells which it is.
fn color(k: u32) -> (u8, u8, u8) {
    const PALETTE: [(u8, u8, u8); 8] =
        [(240, 20, 20), (20, 240, 20), (20, 20, 240), (240, 240, 20), (20, 240, 240), (240, 20, 240), (240, 240, 240), (128, 64, 0)];
    PALETTE[k as usize % PALETTE.len()]
}

fn serialize(obj: spa::pod::Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)).map(|(c, _)| c.into_inner()).unwrap_or_default()
}

struct Args {
    name: String,
    width: u32,
    height: u32,
    bursts: u32,
    every_ms: u64,
    offsets_ms: Vec<u64>,
    start_ms: u64,
}

fn args() -> Args {
    let mut a = Args { name: "lab-damage".into(), width: 320, height: 180, bursts: 10, every_ms: 1000, offsets_ms: vec![0, 10], start_ms: 1000 };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_default();
        match k.as_str() {
            "--name" => a.name = v,
            "--size" => {
                let (w, h) = v.split_once('x').expect("--size WxH");
                (a.width, a.height) = (w.parse().expect("width"), h.parse().expect("height"));
            }
            "--bursts" => a.bursts = v.parse().expect("--bursts N"),
            "--every" => a.every_ms = v.parse().expect("--every MS"),
            "--offsets" => a.offsets_ms = v.split(',').map(|x| x.parse().expect("--offsets MS,MS")).collect(),
            "--start" => a.start_ms = v.parse().expect("--start MS"),
            _ => panic!("unknown argument {k}"),
        }
    }
    a
}

struct State {
    /// The frames still to send: (monotonic ns, frame number), in order; set once a consumer connected.
    plan: Vec<(u64, u32)>,
    /// The frame the next process callback fills.
    next: Option<u32>,
    stride: u32,
}

fn main() {
    let a = args();
    pw::init();
    let ml = pw::main_loop::MainLoopRc::new(None).expect("pw loop");
    let ctx = pw::context::ContextRc::new(&ml, None).expect("pw context");
    let core = ctx.connect_rc(None).expect("pw core");
    let stream = pw::stream::StreamBox::new(
        &core,
        "kalango-cast-damage",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Source",
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::NODE_NAME => a.name.as_str(),
        },
    )
    .expect("stream");
    let state = Rc::new(RefCell::new(State { plan: Vec::new(), next: None, stride: a.width * 4 }));
    let stream_ptr = stream.as_raw_ptr();
    // each planned frame's time: the next process callback fills it
    let timer_state = state.clone();
    let timer = ml.loop_().add_timer(move |_| {
        {
            let mut st = timer_state.borrow_mut();
            if st.plan.is_empty() {
                return;
            }
            let (_, k) = st.plan.remove(0);
            st.next = Some(k);
        }
        // (the process callback may run right in this call: nothing of the state is borrowed here)
        // SAFETY: the stream outlives the timer (declared before it).
        unsafe { pw::sys::pw_stream_trigger_process(stream_ptr) };
    });
    // SAFETY: the timer lives until main returns, after the listener (declared after it) whose callbacks use this.
    let timer_ref: &'static pw::loop_::TimerSource<'static> = unsafe { &*std::ptr::from_ref(&timer).cast::<pw::loop_::TimerSource<'static>>() };
    let arm = move |plan: &[(u64, u32)]| {
        if let Some((at, _)) = plan.first() {
            let _ = timer_ref.update_timer(Some(Duration::from_nanos(at.saturating_sub(monotonic_ns()).max(1))), None);
        }
    };
    let (width, height) = (a.width, a.height);
    let (bursts, every, offsets, start) = (a.bursts, a.every_ms, a.offsets_ms.clone(), a.start_ms);
    let _listener = stream
        .add_local_listener_with_user_data(state.clone())
        .state_changed(move |_, st, _, new| {
            // streaming: a consumer is connected; the bursts are planned from now
            if matches!(new, pw::stream::StreamState::Streaming) && st.borrow().plan.is_empty() && st.borrow().next.is_none() {
                let now = monotonic_ns();
                let mut plan = Vec::new();
                let mut k = 0;
                for b in 0..u64::from(bursts) {
                    for o in &offsets {
                        plan.push((now + (start + b * every + o) * 1_000_000, k));
                        k += 1;
                    }
                }
                st.borrow_mut().plan = plan;
                arm(&st.borrow().plan);
            }
        })
        .param_changed(move |stream, _, id, param| {
            if id != ParamType::Format.as_raw() || param.is_none() {
                return;
            }
            let buffers = serialize(spa::pod::Object {
                type_: SpaTypes::ObjectParamBuffers.as_raw(),
                id: ParamType::Buffers.as_raw(),
                properties: vec![
                    Property { key: spa::sys::SPA_PARAM_BUFFERS_buffers, flags: PropertyFlags::empty(), value: Value::Int(4) },
                    Property { key: spa::sys::SPA_PARAM_BUFFERS_blocks, flags: PropertyFlags::empty(), value: Value::Int(1) },
                    Property { key: spa::sys::SPA_PARAM_BUFFERS_size, flags: PropertyFlags::empty(), value: Value::Int((width * height * 4) as i32) },
                    Property { key: spa::sys::SPA_PARAM_BUFFERS_stride, flags: PropertyFlags::empty(), value: Value::Int((width * 4) as i32) },
                    Property {
                        key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                        flags: PropertyFlags::empty(),
                        value: Value::Int((1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)),
                    },
                ],
            });
            let Some(b) = Pod::from_bytes(&buffers) else { return };
            let _ = stream.update_params(&mut [b]);
        })
        .process(move |stream, st| {
            let mut st = st.borrow_mut();
            let Some(k) = st.next.take() else { return };
            // SAFETY: dequeue returns null or a buffer owned by the stream until it is queued back below.
            let buf = unsafe { stream.dequeue_raw_buffer() };
            if buf.is_null() {
                println!("frame {k} lost: no buffer");
            } else {
                let (r, g, b) = color(k);
                let filled;
                // SAFETY: buf is a dequeued pw_buffer; with MAP_BUFFERS its first data is mapped, maxsize bytes.
                unsafe {
                    let sb = (*buf).buffer;
                    let d = &mut *(*sb).datas;
                    let len = (st.stride * height).min(d.maxsize) as usize;
                    filled = (len, d.type_);
                    let px = std::slice::from_raw_parts_mut(d.data as *mut u8, len);
                    for p in px.chunks_exact_mut(4) {
                        p.copy_from_slice(&[b, g, r, 255]);
                    }
                    let c = &mut *d.chunk;
                    c.offset = 0;
                    c.size = len as u32;
                    c.stride = st.stride as i32;
                    stream.queue_raw_buffer(buf);
                }
                println!("frame {k} {r} {g} {b} {} ({} bytes, data type {})", monotonic_ns(), filled.0, filled.1);
            }
            if st.plan.is_empty() {
                println!("done");
            } else {
                arm(&st.plan);
            }
        })
        .register()
        .expect("listener");
    let format = serialize(spa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            pw::spa::pod::property!(FormatProperties::VideoFormat, Id, VideoFormat::BGRx),
            pw::spa::pod::property!(FormatProperties::VideoSize, Rectangle, Rectangle { width: a.width, height: a.height }),
            pw::spa::pod::property!(FormatProperties::VideoFramerate, Fraction, Fraction { num: 0, denom: 1 }),
        ],
    });
    let mut params = [Pod::from_bytes(&format).expect("format pod")];
    stream.connect(Direction::Output, None, pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS, &mut params).expect("connect");
    println!("ready");
    ml.run();
}
