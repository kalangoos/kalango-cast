//! NVIDIA NVENC through libnvidia-encode (loaded at run time, API 13.0) with its OpenGL interface: the frame is a
//! GL texture (a DMA-BUF imported in place, then a GPU blit into the registered input texture), so pixels never pass
//! through the CPU. Encoding is synchronous (Linux has no async mode): submit, then lock the bitstream, which waits
//! for the GPU (~1–3 ms at 1080p).

#[allow(clippy::all)]
#[allow(
    unnecessary_transmutes,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unused_imports,
    clippy::all,
    clippy::pedantic,
    clippy::undocumented_unsafe_blocks
)]
mod sys;

use std::ffi::{c_void, CStr};
use std::ptr;

use cast_core::{tr, EncoderKind, Rect, VideoCodec, VideoFrame};
use libloading::Library;
use sys::*;

use crate::gl::{GlContext, GL_TEXTURE_2D};
use crate::{Capability, EncodeError, EncodedFrame, EncoderInfo, Settings, VideoEncoder};

const API_MAJOR: u32 = 13;
const API_MINOR: u32 = 0;
const API_VERSION: u32 = API_MAJOR | (API_MINOR << 24);

const fn struct_version(v: u32) -> u32 {
    API_VERSION | (v << 16) | (0x7 << 28)
}

const FUNCTION_LIST_VER: u32 = struct_version(2);
const OPEN_SESSION_VER: u32 = struct_version(1);
const INITIALIZE_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const CONFIG_VER: u32 = struct_version(9) | (1 << 31);
const PRESET_CONFIG_VER: u32 = struct_version(5) | (1 << 31);
const PIC_PARAMS_VER: u32 = struct_version(7) | (1 << 31);
const LOCK_BITSTREAM_VER: u32 = struct_version(2) | (1 << 31);
const MAP_INPUT_RESOURCE_VER: u32 = struct_version(4);
const REGISTER_RESOURCE_VER: u32 = struct_version(5);
const CREATE_BITSTREAM_BUFFER_VER: u32 = struct_version(1);
const SEQUENCE_PARAM_PAYLOAD_VER: u32 = struct_version(1);
/// API 13's reconfigure parameters are version 2; a driver that only knows version 1 says so (and is asked with it).
const RECONFIGURE_PARAMS_VER: u32 = struct_version(2) | (1 << 31);
const RECONFIGURE_PARAMS_VER_1: u32 = struct_version(1) | (1 << 31);

/// NVENC_INFINITE_GOPLENGTH
const INFINITE_GOP: u32 = 0xffff_ffff;

const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
    GUID { Data1: d1, Data2: d2, Data3: d3, Data4: d4 }
}

const CODEC_H264: GUID = guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
const CODEC_HEVC: GUID = guid(0x790cdc88, 0x4522, 0x4d7b, [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03]);
/// P4: the middle of NVENC's speed/quality scale (P1 fastest, P7 best).
const PRESET_P4: GUID = guid(0x90a7b826, 0xdf06, 0x4862, [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]);

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.Data1 == b.Data1 && a.Data2 == b.Data2 && a.Data3 == b.Data3 && a.Data4 == b.Data4
}

fn codec_guid(c: VideoCodec) -> GUID {
    match c {
        VideoCodec::H264 => CODEC_H264,
        VideoCodec::Hevc => CODEC_HEVC,
    }
}

/// libnvidia-encode and its function table.
struct Api {
    _lib: &'static Library,
    f: NV_ENCODE_API_FUNCTION_LIST,
}

impl Api {
    fn load() -> Result<Api, EncodeError> {
        // (loaded once and kept: crate::driver_library)
        let lib = crate::driver_library("libnvidia-encode.so.1").map_err(|e| EncodeError(format!("libnvidia-encode: {e}")))?;
        type MaxVersion = unsafe extern "C" fn(*mut u32) -> NVENCSTATUS;
        type CreateInstance = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;
        // SAFETY: the two entry points of nvEncodeAPI.h, looked up with their exact signatures.
        let (max_version, create): (libloading::Symbol<MaxVersion>, libloading::Symbol<CreateInstance>) = unsafe {
            (
                lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0").map_err(|e| EncodeError(e.to_string()))?,
                lib.get(b"NvEncodeAPICreateInstance\0").map_err(|e| EncodeError(e.to_string()))?,
            )
        };
        let mut max = 0;
        // SAFETY: writes one u32.
        unsafe { max_version(&mut max) };
        let (dmajor, dminor) = (max >> 4, max & 0xf);
        if (dmajor, dminor) < (API_MAJOR, API_MINOR) {
            return Err(EncodeError(format!("{} {dmajor}.{dminor} < {API_MAJOR}.{API_MINOR}", tr("NVIDIA driver too old for NVENC API"))));
        }
        let mut f = NV_ENCODE_API_FUNCTION_LIST { version: FUNCTION_LIST_VER, ..Default::default() };
        // SAFETY: fills the function table we pass (its version set as the API requires).
        let st = unsafe { create(&mut f) };
        check(st, "NvEncodeAPICreateInstance")?;
        let _ = (max_version, create);
        Ok(Api { _lib: lib, f })
    }
}

fn check(status: NVENCSTATUS, what: &str) -> Result<(), EncodeError> {
    if status == _NVENCSTATUS_NV_ENC_SUCCESS {
        Ok(())
    } else {
        Err(EncodeError(format!("{what}: NVENCSTATUS {status}")))
    }
}

macro_rules! call {
    ($api:expr, $f:ident ( $($arg:expr),* )) => {{
        let f = $api.f.$f.ok_or_else(|| EncodeError(concat!(stringify!($f), " missing").into()))?;
        // SAFETY: an NVENC entry point from the driver's function table, called with the arguments its header
        // declares; the session handle and buffers passed are ours and alive.
        let st = unsafe { f($($arg),*) };
        check(st, stringify!($f))
    }};
}

/// An open encode session on the current GL context.
struct Session {
    api: Api,
    enc: *mut c_void,
}

impl Session {
    /// The SPS and PPS (and VPS) of what the session encodes now.
    fn parameter_sets(&self) -> Result<Vec<u8>, EncodeError> {
        let mut buf = vec![0u8; 1024];
        let mut size = 0u32;
        let mut payload = NV_ENC_SEQUENCE_PARAM_PAYLOAD {
            version: SEQUENCE_PARAM_PAYLOAD_VER,
            inBufferSize: buf.len() as u32,
            spsppsBuffer: buf.as_mut_ptr().cast(),
            outSPSPPSPayloadSize: &mut size,
            ..Default::default()
        };
        call!(self.api, nvEncGetSequenceParams(self.enc, &mut payload))?;
        buf.truncate(size as usize);
        Ok(buf)
    }

    fn open() -> Result<Session, EncodeError> {
        let api = Api::load()?;
        let mut params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: OPEN_SESSION_VER,
            deviceType: _NV_ENC_DEVICE_TYPE_NV_ENC_DEVICE_TYPE_OPENGL,
            device: ptr::null_mut(),
            apiVersion: API_VERSION,
            ..Default::default()
        };
        let mut enc = ptr::null_mut();
        call!(api, nvEncOpenEncodeSessionEx(&mut params, &mut enc))?;
        // (the vendor's libraries the session just loaded: held from now on)
        crate::keep_vendor_libraries();
        Ok(Session { api, enc })
    }

    fn codecs(&self) -> Result<Vec<VideoCodec>, EncodeError> {
        let mut n = 0;
        call!(self.api, nvEncGetEncodeGUIDCount(self.enc, &mut n))?;
        let mut guids = vec![GUID::default(); n as usize];
        let mut got = 0;
        call!(self.api, nvEncGetEncodeGUIDs(self.enc, guids.as_mut_ptr(), n, &mut got))?;
        guids.truncate(got as usize);
        Ok([VideoCodec::H264, VideoCodec::Hevc].into_iter().filter(|c| guids.iter().any(|g| same_guid(g, &codec_guid(*c)))).collect())
    }

    fn last_error(&self) -> String {
        let Some(f) = self.api.f.nvEncGetLastErrorString else { return String::new() };
        // SAFETY: returns a NUL-terminated string owned by the session (or null).
        let p = unsafe { f(self.enc) };
        if p.is_null() {
            return String::new();
        }
        // SAFETY: non-null, NUL-terminated.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(f) = self.api.f.nvEncDestroyEncoder {
            // SAFETY: the session is ours; nothing uses it after this.
            unsafe { f(self.enc) };
        }
    }
}

/// Is NVENC usable here, and with which codecs (opens a GL context and a session on the probing thread).
pub fn probe() -> Capability {
    let result = on_probe_thread(|| -> Result<(Vec<VideoCodec>, String), EncodeError> {
        let gl = GlContext::new(None)?;
        let s = Session::open()?;
        let codecs = s.codecs()?;
        drop(s);
        Ok((codecs, gl.renderer.clone()))
    });
    match result {
        Ok((codecs, device)) => Capability { kind: EncoderKind::Nvenc, available: !codecs.is_empty(), hardware: true, codecs, device, reason: None },
        Err(e) => Capability { kind: EncoderKind::Nvenc, available: false, hardware: true, codecs: vec![], device: String::new(), reason: Some(e.0) },
    }
}

/// A probe's work.
type ProbeJob = Box<dyn FnOnce() -> Result<(Vec<VideoCodec>, String), EncodeError> + Send>;

/// Runs `f` on the one thread of this process that probes the GPU, and waits for it. That thread never ends: NVIDIA's
/// driver tears its per-thread state down when a thread that used GL exits, outside any lock, and a `fork` from
/// another thread meanwhile crashes in its fork handler (`pthread_mutex_lock(NULL)`: seen in the app's tests, a probe
/// thread exiting while the Director started kalango-agente). A thread that stays has nothing to tear down.
fn on_probe_thread(
    f: impl FnOnce() -> Result<(Vec<VideoCodec>, String), EncodeError> + Send + 'static,
) -> Result<(Vec<VideoCodec>, String), EncodeError> {
    type Reply = std::sync::mpsc::Sender<Result<(Vec<VideoCodec>, String), EncodeError>>;
    static JOBS: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<(ProbeJob, Reply)>>> = std::sync::OnceLock::new();
    let jobs = JOBS.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(ProbeJob, Reply)>();
        let _ = std::thread::Builder::new().name("cast-gpu-probe".into()).spawn(move || {
            for (job, reply) in rx {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).unwrap_or_else(|_| Err(EncodeError("probe panicked".into())));
                let _ = reply.send(r);
            }
        });
        std::sync::Mutex::new(tx)
    });
    let (reply, answer) = std::sync::mpsc::channel();
    let sent = jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner).send((Box::new(f), reply));
    if sent.is_err() {
        return Err(EncodeError("the probing thread is gone".into()));
    }
    answer.recv().unwrap_or_else(|_| Err(EncodeError("probe panicked".into())))
}

pub struct NvencEncoder {
    info: EncoderInfo,
    // drop order: session resources first (Drop below), then the session, then GL
    session: Session,
    gl: GlContext,
    /// The input frames are put in now, and every one made (one per size the session has had).
    input: Input,
    inputs: Vec<Input>,
    bitstream: *mut c_void,
    param_sets: Vec<u8>,
    force_idr: bool,
    frame: u64,
    /// The session's configuration, kept for a change in place (`init.encodeConfig` points into `cfg`: both
    /// boxed, they never move).
    cfg: Box<NV_ENC_CONFIG>,
    init: Box<NV_ENC_INITIALIZE_PARAMS>,
}

/// A texture of the session's GL context registered with it as an input picture of its size.
#[derive(Clone, Copy)]
struct Input {
    width: u32,
    height: u32,
    texture: u32,
    registered: *mut c_void,
}

impl Input {
    fn register(session: &Session, gl: &GlContext, width: u32, height: u32) -> Result<Input, EncodeError> {
        let texture = gl.create_texture(width, height);
        let mut tex = NV_ENC_INPUT_RESOURCE_OPENGL_TEX { texture, target: GL_TEXTURE_2D };
        let mut reg = NV_ENC_REGISTER_RESOURCE {
            version: REGISTER_RESOURCE_VER,
            resourceType: _NV_ENC_INPUT_RESOURCE_TYPE_NV_ENC_INPUT_RESOURCE_TYPE_OPENGL_TEX,
            width,
            height,
            pitch: 0,
            resourceToRegister: (&mut tex as *mut NV_ENC_INPUT_RESOURCE_OPENGL_TEX).cast(),
            // GL's RGBA8 is bytes R, G, B, A: NVENC calls that ABGR (a little-endian word)
            bufferFormat: _NV_ENC_BUFFER_FORMAT_NV_ENC_BUFFER_FORMAT_ABGR,
            bufferUsage: _NV_ENC_BUFFER_USAGE_NV_ENC_INPUT_IMAGE,
            ..Default::default()
        };
        if let Err(e) = call!(session.api, nvEncRegisterResource(session.enc, &mut reg)) {
            gl.delete_texture(texture);
            return Err(EncodeError(format!("{e} ({})", session.last_error())));
        }
        Ok(Input { width, height, texture, registered: reg.registeredResource })
    }
}

/// The rate control's numbers for an average bitrate (VBR, peaks to twice it, a one-second buffer).
fn set_rate(cfg: &mut NV_ENC_CONFIG, bitrate: u32) {
    cfg.rcParams.rateControlMode = _NV_ENC_PARAMS_RC_MODE_NV_ENC_PARAMS_RC_VBR;
    cfg.rcParams.averageBitRate = bitrate;
    cfg.rcParams.maxBitRate = bitrate.saturating_mul(2);
    cfg.rcParams.vbvBufferSize = bitrate;
    cfg.rcParams.vbvInitialDelay = bitrate;
}

impl NvencEncoder {
    pub fn open(s: &Settings, gl: GlContext) -> Result<NvencEncoder, EncodeError> {
        let session = Session::open()?;
        let codec = codec_guid(s.codec);
        if !session.codecs()?.contains(&s.codec) {
            return Err(EncodeError(format!("NVENC: {:?} {}", s.codec, tr("is not supported by this GPU"))));
        }
        let tuning = NV_ENC_TUNING_INFO_NV_ENC_TUNING_INFO_LOW_LATENCY;
        let mut preset = NV_ENC_PRESET_CONFIG { version: PRESET_CONFIG_VER, ..Default::default() };
        preset.presetCfg.version = CONFIG_VER;
        call!(session.api, nvEncGetEncodePresetConfigEx(session.enc, codec, PRESET_P4, tuning, &mut preset))?;
        let mut cfg = Box::new(preset.presetCfg);
        cfg.version = CONFIG_VER;
        // keyframes come when the engine asks (every 2 s of media time: screen capture has a variable frame rate)
        cfg.gopLength = INFINITE_GOP;
        // IPPP: no B-frames, so frames come out in order with no reordering delay
        cfg.frameIntervalP = 1;
        set_rate(&mut cfg, s.bitrate_bps());
        // SAFETY: the union member written is the one of the codec being configured.
        unsafe {
            match s.codec {
                VideoCodec::H264 => {
                    let h = &mut cfg.encodeCodecConfig.h264Config;
                    h.idrPeriod = INFINITE_GOP;
                    h.set_repeatSPSPPS(0);
                    h.set_outputAUD(0);
                    let v = &mut h.h264VUIParameters;
                    v.videoSignalTypePresentFlag = 1;
                    v.videoFormat = _NV_ENC_VUI_VIDEO_FORMAT_NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
                    v.videoFullRangeFlag = 0;
                    v.colourDescriptionPresentFlag = 1;
                    v.colourPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES_NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                    v.transferCharacteristics = _NV_ENC_VUI_TRANSFER_CHARACTERISTIC_NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                    v.colourMatrix = _NV_ENC_VUI_MATRIX_COEFFS_NV_ENC_VUI_MATRIX_COEFFS_BT709;
                }
                VideoCodec::Hevc => {
                    let h = &mut cfg.encodeCodecConfig.hevcConfig;
                    h.idrPeriod = INFINITE_GOP;
                    h.set_repeatSPSPPS(0);
                    h.set_outputAUD(0);
                    let v = &mut h.hevcVUIParameters;
                    v.videoSignalTypePresentFlag = 1;
                    v.videoFormat = _NV_ENC_VUI_VIDEO_FORMAT_NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
                    v.videoFullRangeFlag = 0;
                    v.colourDescriptionPresentFlag = 1;
                    v.colourPrimaries = _NV_ENC_VUI_COLOR_PRIMARIES_NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                    v.transferCharacteristics = _NV_ENC_VUI_TRANSFER_CHARACTERISTIC_NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                    v.colourMatrix = _NV_ENC_VUI_MATRIX_COEFFS_NV_ENC_VUI_MATRIX_COEFFS_BT709;
                }
            }
        }
        let mut init = Box::new(NV_ENC_INITIALIZE_PARAMS {
            version: INITIALIZE_PARAMS_VER,
            encodeGUID: codec,
            presetGUID: PRESET_P4,
            encodeWidth: s.width,
            encodeHeight: s.height,
            darWidth: s.width,
            darHeight: s.height,
            frameRateNum: s.fps.max(1),
            frameRateDen: 1,
            enablePTD: 1,
            encodeConfig: &mut *cfg,
            maxEncodeWidth: s.width,
            maxEncodeHeight: s.height,
            tuningInfo: tuning,
            ..Default::default()
        });
        if let Err(e) = call!(session.api, nvEncInitializeEncoder(session.enc, &mut *init)) {
            return Err(EncodeError(format!("{e} ({})", session.last_error())));
        }
        let input = Input::register(&session, &gl, s.width, s.height)?;
        let mut bs = NV_ENC_CREATE_BITSTREAM_BUFFER { version: CREATE_BITSTREAM_BUFFER_VER, ..Default::default() };
        call!(session.api, nvEncCreateBitstreamBuffer(session.enc, &mut bs))?;
        let mut enc = NvencEncoder {
            info: EncoderInfo { kind: EncoderKind::Nvenc, codec: s.codec, device: gl.renderer.clone(), hardware: true, zero_copy: true },
            session,
            gl,
            input,
            inputs: vec![input],
            bitstream: bs.bitstreamBuffer,
            param_sets: Vec::new(),
            force_idr: false,
            frame: 0,
            cfg,
            init,
        };
        enc.param_sets = enc.session.parameter_sets()?;
        Ok(enc)
    }
}

impl VideoEncoder for NvencEncoder {
    fn info(&self) -> &EncoderInfo {
        &self.info
    }
    fn gl(&mut self) -> Option<&mut GlContext> {
        Some(&mut self.gl)
    }

    fn parameter_sets(&self) -> &[u8] {
        &self.param_sets
    }

    fn force_keyframe(&mut self) {
        self.force_idr = true;
    }

    /// `nvEncReconfigureEncoder`: the session stays. A new size resets the rate control, starts at an IDR picture, and
    /// uses an input texture of that size (made the first time, then kept).
    fn reconfigure(&mut self, s: &Settings) -> Result<(), EncodeError> {
        let (w, h) = (s.width & !1, s.height & !1);
        if w > self.init.maxEncodeWidth || h > self.init.maxEncodeHeight || w == 0 || h == 0 {
            return Err(EncodeError(format!("NVENC: {w}×{h} > {}×{}", self.init.maxEncodeWidth, self.init.maxEncodeHeight)));
        }
        let resized = (w, h) != (self.input.width, self.input.height);
        let input = match self.inputs.iter().find(|i| (i.width, i.height) == (w, h)) {
            Some(i) => *i,
            None => {
                let i = Input::register(&self.session, &self.gl, w, h)?;
                self.inputs.push(i);
                i
            }
        };
        // (kept as they were if the driver refuses)
        let (cfg, init) = (*self.cfg, *self.init);
        set_rate(&mut self.cfg, s.bitrate_bps());
        (self.init.encodeWidth, self.init.encodeHeight, self.init.darWidth, self.init.darHeight) = (w, h, w, h);
        (self.init.frameRateNum, self.init.frameRateDen) = (s.fps.max(1), 1);
        self.init.encodeConfig = &mut *self.cfg;
        let mut done = Err(EncodeError("nvEncReconfigureEncoder: no version of its parameters the driver takes".into()));
        for version in [RECONFIGURE_PARAMS_VER, RECONFIGURE_PARAMS_VER_1] {
            let mut p = NV_ENC_RECONFIGURE_PARAMS { version, reInitEncodeParams: *self.init, ..Default::default() };
            p.set_resetEncoder(u32::from(resized));
            p.set_forceIDR(u32::from(resized));
            done = call!(self.session.api, nvEncReconfigureEncoder(self.session.enc, &mut p));
            match &done {
                Err(e) if e.0.ends_with(&format!("NVENCSTATUS {_NVENCSTATUS_NV_ENC_ERR_INVALID_VERSION}")) => continue,
                _ => break,
            }
        }
        if let Err(e) = done {
            (*self.cfg, *self.init) = (cfg, init);
            self.init.encodeConfig = &mut *self.cfg;
            return Err(EncodeError(format!("{e} ({})", self.session.last_error())));
        }
        self.input = input;
        if resized {
            self.force_idr = true;
            self.param_sets = self.session.parameter_sets()?;
        }
        Ok(())
    }

    fn input_texture(&self) -> Option<(u32, u32, u32)> {
        Some((self.input.texture, self.input.width, self.input.height))
    }

    fn encode(&mut self, frame: &VideoFrame, crop: Option<Rect>, pts_ns: u64, out: &mut EncodedFrame) -> Result<(), EncodeError> {
        let (src, w, h) = self.gl.frame_texture(frame)?;
        self.gl.blit(src, w, h, crop, self.input.texture, self.input.width, self.input.height)?;
        self.gl.flush();
        let mut map = NV_ENC_MAP_INPUT_RESOURCE { version: MAP_INPUT_RESOURCE_VER, registeredResource: self.input.registered, ..Default::default() };
        call!(self.session.api, nvEncMapInputResource(self.session.enc, &mut map))?;
        let mut flags = 0;
        if self.force_idr {
            flags |= _NV_ENC_PIC_FLAGS_NV_ENC_PIC_FLAG_FORCEIDR;
            self.force_idr = false;
        }
        let mut pic = NV_ENC_PIC_PARAMS {
            version: PIC_PARAMS_VER,
            inputWidth: self.input.width,
            inputHeight: self.input.height,
            inputPitch: self.input.width,
            encodePicFlags: flags,
            frameIdx: self.frame as u32,
            inputTimeStamp: pts_ns,
            inputBuffer: map.mappedResource,
            outputBitstream: self.bitstream,
            bufferFmt: map.mappedBufferFmt,
            pictureStruct: _NV_ENC_PIC_STRUCT_NV_ENC_PIC_STRUCT_FRAME,
            ..Default::default()
        };
        self.frame += 1;
        let encoded = call!(self.session.api, nvEncEncodePicture(self.session.enc, &mut pic));
        let result = encoded.and_then(|_| {
            let mut lock = NV_ENC_LOCK_BITSTREAM { version: LOCK_BITSTREAM_VER, outputBitstream: self.bitstream, ..Default::default() };
            call!(self.session.api, nvEncLockBitstream(self.session.enc, &mut lock))?;
            // SAFETY: while locked, the driver's buffer holds bitstreamSizeInBytes bytes at bitstreamBufferPtr.
            let data = unsafe { std::slice::from_raw_parts(lock.bitstreamBufferPtr as *const u8, lock.bitstreamSizeInBytes as usize) };
            out.data.clear();
            out.data.extend_from_slice(data);
            out.keyframe = lock.pictureType == _NV_ENC_PIC_TYPE_NV_ENC_PIC_TYPE_IDR || lock.pictureType == _NV_ENC_PIC_TYPE_NV_ENC_PIC_TYPE_I;
            call!(self.session.api, nvEncUnlockBitstream(self.session.enc, self.bitstream))
        });
        call!(self.session.api, nvEncUnmapInputResource(self.session.enc, map.mappedResource))?;
        result.map_err(|e| EncodeError(format!("{e} ({})", self.session.last_error())))
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        // SAFETY: the resources belong to this session and are not mapped (encode unmaps before returning).
        unsafe {
            if let Some(f) = self.session.api.f.nvEncUnregisterResource {
                for i in &self.inputs {
                    f(self.session.enc, i.registered);
                }
            }
            if let Some(f) = self.session.api.f.nvEncDestroyBitstreamBuffer {
                f(self.session.enc, self.bitstream);
            }
        }
        for i in &self.inputs {
            self.gl.delete_texture(i.texture);
        }
    }
}
