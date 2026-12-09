//! The screencast's PipeWire video stream.
//!
//! The stream runs on its own thread with its own PipeWire loop. That thread first builds the sink (the engine
//! creates the GPU context and the encoder there: GL contexts belong to a thread), which says which DMA-BUF
//! modifiers it can import; those are offered first (the compositor picks one and allocates GPU buffers), then a
//! shared-memory format as the fallback. Each frame is handed to the sink during PipeWire's `process` callback,
//! with the buffer's fds (never mapped) or its mapped memory, and given back to the compositor right after; or, when
//! the sink holds it back (a frame early for the recording's rate: `cast_core::rate`), kept until the sink's time for
//! it, handed again then (a loop timer), and given back; a newer frame first gives it back unseen.
//!
//! A camera is captured the same way, linked to its node by the node's serial (never reused). Cameras often send YUY2
//! (packed 4:2:2), which is turned into BGRx in a buffer of the capture's own, reused frame after frame. A capture whose
//! node goes away is never moved to another one (the session manager would link it to the default camera): it fails.

use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use cast_core::{fourcc, monotonic_ns, tr, DmaBufFrame, DmaBufPlane, ShmFrame, VideoFrame};
use pipewire as pw;
use pw::spa;
use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use spa::param::ParamType;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Pod, Property, PropertyFlags, Value};
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Rectangle, SpaTypes};

use crate::guard::Guarded;
use crate::CaptureError;

/// The negotiated stream format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFormat {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    /// Some for DMA-BUF (the modifier the compositor chose), None for shared memory.
    pub modifier: Option<u64>,
}

/// Receives the frames, on the capture thread.
pub trait VideoSink {
    /// The format was (re)negotiated: the buffers that come next are of this kind.
    fn format(&mut self, format: &StreamFormat);
    /// A frame, received at `received_ns` (monotonic). Its buffer goes back to the compositor when this returns; or,
    /// when this returns `Some(t)`, it is kept and the frame handed again at monotonic `t` (as received then), unless a
    /// newer frame comes first (it then goes back unseen). Handed again, it goes back whatever this returns.
    fn frame(&mut self, frame: &VideoFrame, received_ns: u64) -> Option<u64>;
    /// How often [`VideoSink::tick`] is wanted, whether frames come or not (a still screen sends none); None: never.
    fn every(&self) -> Option<std::time::Duration> {
        None
    }
    /// That time came (`now_ns`: monotonic).
    fn tick(&mut self, _now_ns: u64) {}
    /// A frame the compositor sent empty or marked corrupted, or that came while the sink was busy.
    fn skipped(&mut self) {}
    /// A callback panicked (in this sink or below it): the capture stops and nothing else reaches the sink.
    fn failed(&mut self, _why: &str) {}
}

impl crate::guard::Failing for Box<dyn VideoSink> {
    fn failed(&mut self, why: &str) {
        VideoSink::failed(&mut **self, why);
    }
}

/// Counters readable from any thread.
#[derive(Default, Debug)]
pub struct VideoCounters {
    pub frames: AtomicU64,
    pub skipped: AtomicU64,
    pub dmabuf: AtomicBool,
}

/// The node a capture is linked to.
#[derive(Clone, Copy, Debug)]
struct Target {
    node_id: u32,
    /// A camera's serial: the session manager links the capture to that node or to nothing.
    serial: Option<u64>,
    camera: bool,
}

/// A running video capture thread.
pub struct VideoCapture {
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<Result<(), CaptureError>>>,
    pub counters: Arc<VideoCounters>,
}

impl VideoCapture {
    /// Starts capturing PipeWire node `node_id`. `make_sink` runs first on the new thread and returns the sink and
    /// the DMA-BUF modifiers it imports for XRGB8888/ARGB8888 (empty: shared memory only).
    pub fn start<F>(node_id: u32, make_sink: F) -> Result<VideoCapture, CaptureError>
    where
        F: FnOnce() -> Result<(Box<dyn VideoSink>, Vec<u64>), String> + Send + 'static,
    {
        Self::start_on(Target { node_id, serial: None, camera: false }, make_sink)
    }

    /// Starts capturing a camera (the node of [`crate::cameras::by_serial`]), as [`VideoCapture::start`] does a screen; its
    /// frames come as BGRx or BGRA (a YUY2 camera's turned into BGRx).
    pub fn start_camera<F>(camera: &crate::cameras::CameraNode, make_sink: F) -> Result<VideoCapture, CaptureError>
    where
        F: FnOnce() -> Result<(Box<dyn VideoSink>, Vec<u64>), String> + Send + 'static,
    {
        Self::start_on(Target { node_id: camera.id, serial: Some(camera.serial), camera: true }, make_sink)
    }

    fn start_on<F>(target: Target, make_sink: F) -> Result<VideoCapture, CaptureError>
    where
        F: FnOnce() -> Result<(Box<dyn VideoSink>, Vec<u64>), String> + Send + 'static,
    {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let counters = Arc::new(VideoCounters::default());
        let c2 = counters.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), CaptureError>>();
        let thread = std::thread::Builder::new()
            .name("cast-video".into())
            .spawn(move || {
                // a panic anywhere in the thread ends the capture with an error instead of unwinding into nothing
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(target, make_sink, quit_rx, c2, ready_tx)))
                    .unwrap_or_else(|p| Err(CaptureError(format!("video thread panicked: {}", crate::guard::panic_text(&*p)))))
            })
            .map_err(|e| CaptureError(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(VideoCapture { quit: quit_tx, thread: Some(thread), counters }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(thread.join().ok().and_then(|r| r.err()).unwrap_or_else(|| CaptureError("video thread".into()))),
        }
    }

    /// Stops the stream and waits for the thread (the sink is dropped there, with its GPU context).
    pub fn stop(mut self) -> Result<(), CaptureError> {
        let _ = self.quit.send(());
        self.thread.take().map(|t| t.join().unwrap_or_else(|_| Err(CaptureError("video thread panicked".into())))).unwrap_or(Ok(()))
    }
}

impl Drop for VideoCapture {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serialize(obj: spa::pod::Object) -> Vec<u8> {
    PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(obj)).map(|(c, _)| c.into_inner()).unwrap_or_default()
}

pub(crate) fn video_format_pod(format: VideoFormat, modifiers: Option<&[u64]>) -> Vec<u8> {
    let mut props = vec![
        pw::spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pw::spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pw::spa::pod::property!(FormatProperties::VideoFormat, Id, format),
    ];
    if let Some(mods) = modifiers {
        let alts: Vec<i64> = mods.iter().map(|m| *m as i64).collect();
        props.push(Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
            value: Value::Choice(ChoiceValue::Long(Choice(ChoiceFlags::empty(), ChoiceEnum::Enum { default: alts[0], alternatives: alts }))),
        });
    }
    props.push(pw::spa::pod::property!(
        FormatProperties::VideoSize,
        Choice,
        Range,
        Rectangle,
        Rectangle { width: 1920, height: 1080 },
        Rectangle { width: 1, height: 1 },
        Rectangle { width: 16384, height: 16384 }
    ));
    props.push(pw::spa::pod::property!(
        FormatProperties::VideoFramerate,
        Choice,
        Range,
        Fraction,
        Fraction { num: 0, denom: 1 },
        Fraction { num: 0, denom: 1 },
        Fraction { num: 1000, denom: 1 }
    ));
    serialize(spa::pod::Object { type_: SpaTypes::ObjectParamFormat.as_raw(), id: ParamType::EnumFormat.as_raw(), properties: props })
}

fn buffers_pod(dmabuf: bool) -> Vec<u8> {
    let types = if dmabuf { 1 << spa::sys::SPA_DATA_DmaBuf } else { (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr) };
    serialize(spa::pod::Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), ChoiceEnum::Range { default: 4, min: 2, max: 16 }))),
            },
            Property { key: spa::sys::SPA_PARAM_BUFFERS_dataType, flags: PropertyFlags::empty(), value: Value::Int(types) },
        ],
    })
}

fn meta_header_pod() -> Vec<u8> {
    serialize(spa::pod::Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa::sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(spa::utils::Id(spa::sys::SPA_META_Header)),
            },
            Property {
                key: spa::sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
            },
        ],
    })
}

struct State {
    sink: Guarded<Box<dyn VideoSink>>,
    inner: Inner,
    /// The buffer the sink held back (not given back to the compositor) and when to hand it again (monotonic ns).
    held: Option<(*mut pw::sys::pw_buffer, u64)>,
}

struct Inner {
    format: Option<StreamFormat>,
    counters: Arc<VideoCounters>,
    planes: Vec<DmaBufPlane>,
    /// A YUY2 frame turned into BGRx (allocated when the size is negotiated, then reused).
    converted: Vec<u8>,
}

fn drm_fourcc(f: VideoFormat) -> Option<u32> {
    match f {
        VideoFormat::BGRx => Some(fourcc::XRGB8888),
        VideoFormat::BGRA => Some(fourcc::ARGB8888),
        VideoFormat::RGBx => Some(fourcc::XBGR8888),
        VideoFormat::RGBA => Some(fourcc::ABGR8888),
        VideoFormat::YUY2 => Some(fourcc::YUYV),
        _ => None,
    }
}

fn run<F>(
    target: Target,
    make_sink: F,
    quit: pw::channel::Receiver<()>,
    counters: Arc<VideoCounters>,
    ready: std::sync::mpsc::Sender<Result<(), CaptureError>>,
) -> Result<(), CaptureError>
where
    F: FnOnce() -> Result<(Box<dyn VideoSink>, Vec<u64>), String>,
{
    let fail = |e: CaptureError| {
        let _ = ready.send(Err(CaptureError(e.0.clone())));
        Err(e)
    };
    pw::init();
    let (sink, modifiers) = match make_sink() {
        Ok(x) => x,
        Err(e) => return fail(CaptureError(e)),
    };
    let every = sink.every();
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(m) => m,
        Err(e) => return fail(e.into()),
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(e) => return fail(e.into()),
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(e) => return fail(e.into()),
    };
    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |_| ml.quit());
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => if target.camera { "Camera" } else { "Screen" },
        // the node it was linked to gone (or not there at all), the capture fails: never moved to another node (the
        // session manager's fallback is the default camera)
        "node.dont-reconnect" => "true",
    };
    if let Some(serial) = target.serial {
        props.insert("target.object", serial.to_string());
    }
    let stream = match pw::stream::StreamBox::new(&core, "kalango-cast-video", props) {
        Ok(s) => s,
        Err(e) => return fail(e.into()),
    };
    let state = std::rc::Rc::new(std::cell::RefCell::new(State {
        sink: Guarded::new(sink),
        inner: Inner { format: None, counters, planes: Vec::with_capacity(4), converted: Vec::new() },
        held: None,
    }));
    let quit_loop: std::rc::Rc<dyn Fn()> = {
        let ml = mainloop.clone();
        std::rc::Rc::new(move || ml.quit())
    };
    let (quit_a, quit_b, quit_c, quit_d, quit_e) = (quit_loop.clone(), quit_loop.clone(), quit_loop.clone(), quit_loop.clone(), quit_loop);
    // set before the stream is let go: its own disconnection is no failure
    let stopping = std::rc::Rc::new(std::cell::Cell::new(false));
    let stopping_seen = stopping.clone();
    // the held frame's time came with no newer frame: handed again, then given back
    let stream_ptr = stream.as_raw_ptr();
    let timer_state = state.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        let mut st = timer_state.borrow_mut();
        let Some((buf, at)) = st.held.take() else { return };
        let State { sink, inner, .. } = &mut *st;
        sink.call(&*quit_c, |sink| {
            // SAFETY: `buf` was dequeued from this stream and not given back (held); its data stays valid until it is.
            let _ = unsafe { deliver(inner, &mut **sink, buf, at, true) };
        });
        // SAFETY: the stream outlives this timer (declared before it), and `buf` is given back once.
        unsafe { pw::sys::pw_stream_queue_buffer(stream_ptr, buf) };
    });
    // what the sink does now and then, with or without frames
    let tick_state = state.clone();
    let ticker = mainloop.loop_().add_timer(move |_| {
        let mut st = tick_state.borrow_mut();
        st.sink.call(&*quit_e, |sink| sink.tick(monotonic_ns()));
    });
    if let Some(d) = every {
        let _ = ticker.update_timer(Some(d), Some(d));
    }
    // SAFETY: the timer lives until this function returns, after the listener (declared after it, dropped before it)
    // whose callbacks are the only ones to use this reference.
    let timer_ref: &'static pw::loop_::TimerSource<'static> = unsafe { &*std::ptr::from_ref(&timer).cast::<pw::loop_::TimerSource<'static>>() };
    let listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, st, _, new| {
            if stopping_seen.get() {
                return;
            }
            // the node went away, or the link could not be made (no format in common, no such node): the capture is
            // over, said once (the session manager's error comes first, then the disconnection: only the first is told)
            let why = match new {
                pw::stream::StreamState::Error(e) => e,
                pw::stream::StreamState::Unconnected => tr("the stream was disconnected").to_string(),
                _ => return,
            };
            stopping_seen.set(true);
            st.borrow_mut().sink.call(&*quit_d, |sink| sink.failed(&why));
            quit_d();
        })
        .param_changed(move |stream, st, id, param| {
            let Some(param) = param else { return };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let mut st = st.borrow_mut();
            // everything here runs inside the sink's guard (parsing, the sink, building the pods): a panic never
            // unwinds into PipeWire's C frames
            let State { sink, inner, .. } = &mut *st;
            sink.call(&*quit_a, |sink| {
                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let has_modifier =
                    param.as_object().ok().and_then(|o| o.find_prop(spa::utils::Id(FormatProperties::VideoModifier.as_raw()))).is_some();
                let Some(fourcc) = drm_fourcc(info.format()) else { return };
                let format =
                    StreamFormat { width: info.size().width, height: info.size().height, fourcc, modifier: has_modifier.then(|| info.modifier()) };
                inner.counters.dmabuf.store(has_modifier, Ordering::Relaxed);
                inner.format = Some(format);
                if fourcc == fourcc::YUYV {
                    // the BGRx frame it becomes: allocated now, once per size
                    inner.converted.resize(format.width as usize * format.height as usize * 4, 0);
                }
                // the sink sees what it is handed: BGRx frames
                let fourcc = if fourcc == fourcc::YUYV { fourcc::XRGB8888 } else { fourcc };
                sink.format(&StreamFormat { fourcc, ..format });
                let buffers = buffers_pod(has_modifier);
                let meta = meta_header_pod();
                let (Some(b), Some(m)) = (Pod::from_bytes(&buffers), Pod::from_bytes(&meta)) else { return };
                let _ = stream.update_params(&mut [b, m]);
            });
        })
        .remove_buffer(|_, st, buf| {
            // a buffer going away (a renegotiation) is never handed again
            let mut st = st.borrow_mut();
            if st.held.is_some_and(|(held, _)| held == buf) {
                st.held = None;
            }
        })
        .process(move |stream, st| {
            // SAFETY: dequeue returns null or a buffer owned by the stream until we queue it back below.
            let buf = unsafe { stream.dequeue_raw_buffer() };
            if buf.is_null() {
                return;
            }
            let now = monotonic_ns();
            let mut st = st.borrow_mut();
            // a newer frame: the one held back goes back unseen (this one stands for it)
            if let Some((old, _)) = st.held.take() {
                // SAFETY: it came from this stream's dequeue and was not given back.
                unsafe { stream.queue_raw_buffer(old) };
            }
            let State { sink, inner, held } = &mut *st;
            let mut until = None;
            // SAFETY: buf is a valid pw_buffer; its spa_buffer and datas stay valid until queued back. A panic in the
            // sink is caught here (it must not unwind into PipeWire's C frames).
            sink.call(&*quit_b, |sink| until = unsafe { deliver(inner, &mut **sink, buf, now, false) });
            match until {
                Some(at) => {
                    *held = Some((buf, at));
                    let _ = timer_ref.update_timer(Some(std::time::Duration::from_nanos(at.saturating_sub(now).max(1))), None);
                }
                // SAFETY: the buffer came from this stream's dequeue and is given back once.
                None => unsafe { stream.queue_raw_buffer(buf) },
            }
        })
        .register();
    let _listener = match listener {
        Ok(l) => l,
        Err(e) => return fail(e.into()),
    };
    let mut pods: Vec<Vec<u8>> = Vec::new();
    if !modifiers.is_empty() {
        pods.push(video_format_pod(VideoFormat::BGRx, Some(&modifiers)));
        pods.push(video_format_pod(VideoFormat::BGRA, Some(&modifiers)));
    }
    pods.push(video_format_pod(VideoFormat::BGRx, None));
    pods.push(video_format_pod(VideoFormat::BGRA, None));
    if target.camera {
        // what webcams send (converted here); last, so a camera that also gives BGRx is taken as it is
        pods.push(video_format_pod(VideoFormat::YUY2, None));
    }
    let mut params: Vec<&Pod> = pods.iter().filter_map(|p| Pod::from_bytes(p)).collect();
    if let Err(e) = stream.connect(
        Direction::Input,
        Some(target.node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        return fail(e.into());
    }
    let _ = ready.send(Ok(()));
    mainloop.run();
    stopping.set(true);
    let _ = stream.disconnect();
    Ok(())
}

/// Hands one buffer to the sink (`again`: a held one, already counted); what the sink returned for it.
///
/// # Safety
/// `buf` must be a dequeued, not yet queued pw_buffer of the stream.
unsafe fn deliver(st: &mut Inner, sink: &mut dyn VideoSink, buf: *mut pw::sys::pw_buffer, now: u64, again: bool) -> Option<u64> {
    // SAFETY: guaranteed by the caller.
    let spa_buf = unsafe { (*buf).buffer };
    if spa_buf.is_null() {
        return None;
    }
    // SAFETY: spa_buf is valid; datas has n_datas entries.
    let (n, datas) = unsafe { ((*spa_buf).n_datas as usize, (*spa_buf).datas) };
    let format = st.format?;
    if n == 0 || datas.is_null() {
        return None;
    }
    // SAFETY: datas[0] exists (n > 0); its chunk pointer is set by PipeWire.
    let d0 = unsafe { &*datas };
    // SAFETY: as above.
    let chunk = unsafe { &*d0.chunk };
    if chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 || (chunk.size == 0 && d0.type_ != spa::sys::SPA_DATA_DmaBuf) {
        st.counters.skipped.fetch_add(1, Ordering::Relaxed);
        sink.skipped();
        return None;
    }
    let count = |st: &Inner| {
        if !again {
            st.counters.frames.fetch_add(1, Ordering::Relaxed);
        }
    };
    match d0.type_ {
        // YUY2 is converted from memory only (no modifier is offered for it)
        spa::sys::SPA_DATA_DmaBuf if format.fourcc == fourcc::YUYV => {
            st.counters.skipped.fetch_add(1, Ordering::Relaxed);
            sink.skipped();
            None
        }
        spa::sys::SPA_DATA_DmaBuf => {
            st.planes.clear();
            for i in 0..n {
                // SAFETY: i < n_datas.
                let d = unsafe { &*datas.add(i) };
                // SAFETY: each data has its chunk.
                let c = unsafe { &*d.chunk };
                st.planes.push(DmaBufPlane { fd: d.fd as RawFd, offset: c.offset, stride: c.stride.max(0) as u32 });
            }
            let frame = VideoFrame::DmaBuf(DmaBufFrame {
                width: format.width,
                height: format.height,
                fourcc: format.fourcc,
                modifier: format.modifier.unwrap_or(cast_core::modifier::INVALID),
                planes: &st.planes,
            });
            count(st);
            sink.frame(&frame, now)
        }
        spa::sys::SPA_DATA_MemFd | spa::sys::SPA_DATA_MemPtr => {
            if d0.data.is_null() {
                return None;
            }
            let offset = chunk.offset as usize % d0.maxsize.max(1) as usize;
            let len = (chunk.size as usize).min(d0.maxsize as usize - offset);
            // SAFETY: PipeWire mapped maxsize bytes at data (MAP_BUFFERS); offset + len stay inside them.
            let data = unsafe { std::slice::from_raw_parts((d0.data as *const u8).add(offset), len) };
            if format.fourcc == fourcc::YUYV {
                let stride = if chunk.stride > 0 { chunk.stride as usize } else { format.width as usize * 2 };
                if !yuy2_to_bgrx(data, stride, format.width as usize, format.height as usize, &mut st.converted) {
                    st.counters.skipped.fetch_add(1, Ordering::Relaxed);
                    sink.skipped();
                    return None;
                }
                count(st);
                let frame = VideoFrame::Shm(ShmFrame {
                    width: format.width,
                    height: format.height,
                    stride: format.width * 4,
                    fourcc: fourcc::XRGB8888,
                    data: &st.converted,
                });
                return sink.frame(&frame, now);
            }
            let stride = if chunk.stride > 0 { chunk.stride as u32 } else { format.width * 4 };
            let frame = VideoFrame::Shm(ShmFrame { width: format.width, height: format.height, stride, fourcc: format.fourcc, data });
            count(st);
            sink.frame(&frame, now)
        }
        _ => {
            st.counters.skipped.fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

/// Turns a YUY2 frame (`Y0 U Y1 V` per two pixels, BT.601 limited range, as cameras send it; rows `stride` bytes
/// apart) into BGRx rows of `width * 4` bytes in `out` (already of that size). False, and nothing written, when the
/// frame or `out` is too short.
pub fn yuy2_to_bgrx(src: &[u8], stride: usize, width: usize, height: usize, out: &mut [u8]) -> bool {
    let pairs = width / 2;
    if width == 0 || height == 0 || stride < pairs * 4 || out.len() < width * height * 4 || src.len() < stride * (height - 1) + pairs * 4 {
        return false;
    }
    // one pixel: its luma term and the pair's chroma terms (from the tables), each channel cut to 0…255
    #[inline(always)]
    fn px(y: u8, blue: i32, green: i32, red: i32, out: &mut [u8]) {
        let c = YUV_Y[usize::from(y)];
        let ch = |t: i32| ((c + t) >> 8).clamp(0, 255) as u32;
        out.copy_from_slice(&(ch(blue) | ch(green) << 8 | ch(red) << 16 | 0xff00_0000).to_le_bytes());
    }
    let chroma = |u: u8, v: u8| (YUV_UB[usize::from(u)], YUV_UG[usize::from(u)] + YUV_VG[usize::from(v)], YUV_VR[usize::from(v)]);
    for (row, dst) in out.chunks_exact_mut(width * 4).take(height).enumerate() {
        let line = &src[row * stride..row * stride + pairs * 4];
        for (yuyv, two) in line.chunks_exact(4).zip(dst.chunks_exact_mut(8)) {
            let (b, g, r) = chroma(yuyv[1], yuyv[3]);
            let (first, second) = two.split_at_mut(4);
            px(yuyv[0], b, g, r, first);
            px(yuyv[2], b, g, r, second);
        }
        // an odd width's last pixel takes the last pair's colour
        if width % 2 == 1 {
            let (last, prev) = (width - 1, pairs.saturating_sub(1) * 4);
            let at = |i: usize, or: u8| line.get(prev + i).copied().unwrap_or(or);
            let (b, g, r) = chroma(at(1, 128), at(3, 128));
            px(at(2, 16), b, g, r, &mut dst[last * 4..last * 4 + 4]);
        }
    }
    true
}

/// `mul × (i − sub) + add` for every byte `i`: the BT.601 limited-range terms in 8.8 fixed point, computed at build.
const fn yuv_table(mul: i32, sub: i32, add: i32) -> [i32; 256] {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = mul * (i as i32 - sub) + add;
        i += 1;
    }
    t
}

static YUV_Y: [i32; 256] = yuv_table(298, 16, 128);
static YUV_UB: [i32; 256] = yuv_table(516, 128, 0);
static YUV_UG: [i32; 256] = yuv_table(-100, 128, 0);
static YUV_VG: [i32; 256] = yuv_table(-208, 128, 0);
static YUV_VR: [i32; 256] = yuv_table(409, 128, 0);

#[cfg(test)]
mod tests {
    use super::*;

    /// One YUY2 pair of two pixels of the same colour (BT.601 limited range).
    fn yuy2_of(rgb: [f64; 3]) -> [u8; 4] {
        let [r, g, b] = rgb;
        let y = 16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0;
        let u = 128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0;
        let v = 128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0;
        let (y, u, v) = (y.round() as u8, u.round() as u8, v.round() as u8);
        [y, u, y, v]
    }

    #[test]
    fn yuy2_becomes_the_colours_it_holds() {
        // a 4 × 2 frame: red and green on the first row, blue and white on the second; rows padded to 12 bytes
        let mut src = Vec::new();
        for rgb in [[[255.0, 0.0, 0.0], [0.0, 255.0, 0.0]], [[0.0, 0.0, 255.0], [255.0, 255.0, 255.0]]] {
            src.extend_from_slice(&yuy2_of(rgb[0]));
            src.extend_from_slice(&yuy2_of(rgb[1]));
            src.extend_from_slice(&[0xAA; 4]);
        }
        let mut out = vec![0u8; 4 * 2 * 4];
        assert!(yuy2_to_bgrx(&src, 12, 4, 2, &mut out));
        let at = |x: usize, y: usize| {
            let i = (y * 4 + x) * 4;
            [out[i], out[i + 1], out[i + 2], out[i + 3]]
        };
        let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 3);
        for (x, y, bgrx) in
            [(0, 0, [0, 0, 255, 255]), (1, 0, [0, 0, 255, 255]), (2, 0, [0, 255, 0, 255]), (0, 1, [255, 0, 0, 255]), (3, 1, [255, 255, 255, 255])]
        {
            assert!(near(at(x, y), bgrx), "({x}, {y}): {:?} is not {bgrx:?}", at(x, y));
        }
        // black and white ends stay in range (limited-range 16 and 235)
        let mut out1 = [0u8; 8];
        assert!(yuy2_to_bgrx(&[16, 128, 235, 128], 4, 2, 1, &mut out1));
        assert_eq!(out1, [0, 0, 0, 255, 255, 255, 255, 255]);
        // too short a frame, or too small a buffer: nothing written
        let mut small = vec![7u8; 8];
        assert!(yuy2_to_bgrx(&src[..20], 12, 4, 2, &mut out), "the last row needs no padding");
        assert!(!yuy2_to_bgrx(&src[..19], 12, 4, 2, &mut out));
        assert!(!yuy2_to_bgrx(&src, 12, 4, 2, &mut small));
        assert!(!yuy2_to_bgrx(&src, 4, 4, 2, &mut out), "a stride shorter than a row");
        assert_eq!(small, vec![7u8; 8]);
        // an odd width: the last pixel takes its pair's colour
        let mut odd = vec![0u8; 3 * 4];
        let red = yuy2_of([255.0, 0.0, 0.0]);
        assert!(yuy2_to_bgrx(&[red[0], red[1], red[2], red[3], 0, 0], 6, 3, 1, &mut odd));
        assert!(near([odd[8], odd[9], odd[10], odd[11]], [0, 0, 255, 255]), "{odd:?}");
    }

    /// By hand (`cargo test --release -p cast-capture yuy2_cost -- --ignored --nocapture`): what turning a camera's
    /// YUY2 frame into BGRx costs, at 1280 × 720 and 1920 × 1080.
    #[test]
    #[ignore]
    fn yuy2_cost() {
        for (w, h) in [(1280usize, 720usize), (1920, 1080)] {
            let src: Vec<u8> = (0..w * h * 2).map(|i| (i * 7 % 251) as u8).collect();
            let mut out = vec![0u8; w * h * 4];
            for _ in 0..10 {
                yuy2_to_bgrx(&src, w * 2, w, h, &mut out);
            }
            let n = 200;
            let t = std::time::Instant::now();
            for _ in 0..n {
                yuy2_to_bgrx(std::hint::black_box(&src), w * 2, w, h, &mut out);
            }
            println!("YUY2 → BGRx {w}×{h}: {:.3} ms per frame", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
        }
    }

    /// The pods the format callback hands back to PipeWire are always valid (with and without DMA-BUF modifiers).
    #[test]
    fn the_buffer_and_meta_pods_are_valid() {
        for has_modifier in [false, true] {
            assert!(Pod::from_bytes(&buffers_pod(has_modifier)).is_some(), "buffers pod, modifier {has_modifier}");
        }
        assert!(Pod::from_bytes(&meta_header_pod()).is_some());
    }
}
