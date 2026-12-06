//! A headless OpenGL context on the GPU (EGL device platform, no window, no display server) and the few GL calls
//! the video path needs: importing a DMA-BUF as a texture (no copy: the texture *is* the compositor's buffer),
//! uploading a shared-memory frame, scaling/cropping one texture into another on the GPU, and, for scenes, contexts
//! that share textures with another one (each source's capture thread has its own), fences that hand a texture from
//! one thread to another, and drawing a layer onto a canvas in one draw (placed, cropped and trimmed, turned, masked,
//! chroma keyed, colour adjusted, with an opacity), its background blurred around the person first when asked (a few
//! passes at a fraction of its size, into textures made once). For the person mask, a frame is shrunk on the GPU and
//! read back without waiting for it (a pixel buffer and a fence).
//!
//! libEGL is opened at run time (dlopen) so the engine starts on machines without a GPU; every GL function comes from
//! `eglGetProcAddress`. All calls happen on the thread that made the context current (the capture thread).

// The transmute target type is the (extern fn) type of the field being filled; spelling out every signature twice adds nothing.
#![allow(clippy::missing_transmute_annotations)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr;

use cast_core::{fourcc, modifier, DmaBufFrame, Rect};
use libloading::Library;

pub type EGLDisplay = *mut c_void;
pub type EGLContext = *mut c_void;
pub type EGLImage = *mut c_void;
pub type EGLDeviceEXT = *mut c_void;
type EGLint = i32;
type EGLBoolean = u32;
type EGLenum = u32;
type GLuint = u32;
type GLint = i32;
type GLenum = u32;
type GLsizei = i32;
type GLsync = *mut c_void;
type GLfloat = f32;

const EGL_NONE: EGLint = 0x3038;
const EGL_EXTENSIONS: EGLint = 0x3055;
const EGL_WIDTH: EGLint = 0x3057;
const EGL_HEIGHT: EGLint = 0x3056;
const EGL_OPENGL_API: EGLenum = 0x30A2;
const EGL_CONTEXT_MAJOR_VERSION: EGLint = 0x3098;
const EGL_CONTEXT_MINOR_VERSION: EGLint = 0x30FB;
const EGL_CONTEXT_OPENGL_PROFILE_MASK: EGLint = 0x30FD;
const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: EGLint = 1;
const EGL_PLATFORM_DEVICE_EXT: EGLenum = 0x313F;
const EGL_DRM_RENDER_NODE_FILE_EXT: EGLint = 0x3377;
const EGL_LINUX_DMA_BUF_EXT: EGLenum = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: EGLint = 0x3271;
const EGL_IMAGE_PRESERVED_KHR: EGLint = 0x30D2;
/// Per plane: fd, offset, pitch, modifier low, modifier high.
const EGL_PLANE_ATTRIBS: [[EGLint; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

pub const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_RGBA8: GLenum = 0x8058;
const GL_BGRA: GLenum = 0x80E1;
const GL_RGBA: GLenum = 0x1908;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
const GL_PACK_ROW_LENGTH: GLenum = 0x0D02;
const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_LINEAR: GLint = 0x2601;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_RENDERER: GLenum = 0x1F01;
const GL_FRAMEBUFFER: GLenum = 0x8D40;
const GL_VERTEX_SHADER: GLenum = 0x8B31;
const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_TRIANGLE_STRIP: GLenum = 0x0005;
const GL_BLEND: GLenum = 0x0BE2;
const GL_SRC_ALPHA: GLenum = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: GLenum = 0x0303;
const GL_ONE: GLenum = 1;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_SYNC_GPU_COMMANDS_COMPLETE: GLenum = 0x9117;
const GL_TIMEOUT_IGNORED: u64 = u64::MAX;
const GL_R8: GLenum = 0x8229;
const GL_RED: GLenum = 0x1903;
const GL_RGBA16F: GLenum = 0x881A;
const GL_PIXEL_PACK_BUFFER: GLenum = 0x88EB;
const GL_STREAM_READ: GLenum = 0x88E1;
const GL_MAP_READ_BIT: u32 = 0x0001;
const GL_SYNC_FLUSH_COMMANDS_BIT: u32 = 0x0001;
const GL_ALREADY_SIGNALED: GLenum = 0x911A;
const GL_TIMESTAMP: GLenum = 0x8E28;
const GL_QUERY_RESULT: GLenum = 0x8866;
const GL_CONDITION_SATISFIED: GLenum = 0x911C;

/// Loads a function pointer type from a library by name; None if missing.
macro_rules! sym {
    ($lib:expr, $name:literal) => {{
        // SAFETY: the symbol is looked up with the exact C signature declared by the field it is assigned to.
        unsafe { $lib.get(concat!($name, "\0").as_bytes()).ok().map(|s: libloading::Symbol<_>| *s) }
    }};
}

struct Egl {
    _lib: &'static Library,
    get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
    terminate: unsafe extern "C" fn(EGLDisplay) -> EGLBoolean,
    query_string: unsafe extern "C" fn(EGLDisplay, EGLint) -> *const c_char,
    bind_api: unsafe extern "C" fn(EGLenum) -> EGLBoolean,
    create_context: unsafe extern "C" fn(EGLDisplay, *mut c_void, EGLContext, *const EGLint) -> EGLContext,
    destroy_context: unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean,
    make_current: unsafe extern "C" fn(EGLDisplay, *mut c_void, *mut c_void, EGLContext) -> EGLBoolean,
    get_error: unsafe extern "C" fn() -> EGLint,
    // extensions, from eglGetProcAddress
    query_devices: unsafe extern "C" fn(EGLint, *mut EGLDeviceEXT, *mut EGLint) -> EGLBoolean,
    query_device_string: unsafe extern "C" fn(EGLDeviceEXT, EGLint) -> *const c_char,
    get_platform_display: unsafe extern "C" fn(EGLenum, *mut c_void, *const EGLint) -> EGLDisplay,
    create_image: unsafe extern "C" fn(EGLDisplay, EGLContext, EGLenum, *mut c_void, *const EGLint) -> EGLImage,
    destroy_image: unsafe extern "C" fn(EGLDisplay, EGLImage) -> EGLBoolean,
    query_dmabuf_modifiers: Option<unsafe extern "C" fn(EGLDisplay, EGLint, EGLint, *mut u64, *mut EGLBoolean, *mut EGLint) -> EGLBoolean>,
}

#[allow(non_snake_case)]
struct Gl {
    GenTextures: unsafe extern "C" fn(GLsizei, *mut GLuint),
    DeleteTextures: unsafe extern "C" fn(GLsizei, *const GLuint),
    BindTexture: unsafe extern "C" fn(GLenum, GLuint),
    TexParameteri: unsafe extern "C" fn(GLenum, GLenum, GLint),
    TexStorage2D: unsafe extern "C" fn(GLenum, GLsizei, GLenum, GLsizei, GLsizei),
    TexSubImage2D: unsafe extern "C" fn(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *const c_void),
    PixelStorei: unsafe extern "C" fn(GLenum, GLint),
    GenFramebuffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    DeleteFramebuffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    BindFramebuffer: unsafe extern "C" fn(GLenum, GLuint),
    FramebufferTexture2D: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    CheckFramebufferStatus: unsafe extern "C" fn(GLenum) -> GLenum,
    BlitFramebuffer: unsafe extern "C" fn(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, u32, GLenum),
    ReadPixels: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    Finish: unsafe extern "C" fn(),
    Flush: unsafe extern "C" fn(),
    GetError: unsafe extern "C" fn() -> GLenum,
    GetString: unsafe extern "C" fn(GLenum) -> *const u8,
    EGLImageTargetTexture2DOES: unsafe extern "C" fn(GLenum, EGLImage),
    // drawing layers (GL 4.5 core)
    CreateShader: unsafe extern "C" fn(GLenum) -> GLuint,
    ShaderSource: unsafe extern "C" fn(GLuint, GLsizei, *const *const c_char, *const GLint),
    CompileShader: unsafe extern "C" fn(GLuint),
    GetShaderiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    DeleteShader: unsafe extern "C" fn(GLuint),
    CreateProgram: unsafe extern "C" fn() -> GLuint,
    AttachShader: unsafe extern "C" fn(GLuint, GLuint),
    LinkProgram: unsafe extern "C" fn(GLuint),
    GetProgramiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    UseProgram: unsafe extern "C" fn(GLuint),
    DeleteProgram: unsafe extern "C" fn(GLuint),
    GetUniformLocation: unsafe extern "C" fn(GLuint, *const c_char) -> GLint,
    Uniform4f: unsafe extern "C" fn(GLint, GLfloat, GLfloat, GLfloat, GLfloat),
    Uniform3f: unsafe extern "C" fn(GLint, GLfloat, GLfloat, GLfloat),
    Uniform2f: unsafe extern "C" fn(GLint, GLfloat, GLfloat),
    Uniform1f: unsafe extern "C" fn(GLint, GLfloat),
    Uniform1i: unsafe extern "C" fn(GLint, GLint),
    GenVertexArrays: unsafe extern "C" fn(GLsizei, *mut GLuint),
    BindVertexArray: unsafe extern "C" fn(GLuint),
    DeleteVertexArrays: unsafe extern "C" fn(GLsizei, *const GLuint),
    DrawArrays: unsafe extern "C" fn(GLenum, GLint, GLsizei),
    Viewport: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    Enable: unsafe extern "C" fn(GLenum),
    Disable: unsafe extern "C" fn(GLenum),
    BlendFuncSeparate: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLenum),
    ClearColor: unsafe extern "C" fn(GLfloat, GLfloat, GLfloat, GLfloat),
    Clear: unsafe extern "C" fn(u32),
    ActiveTexture: unsafe extern "C" fn(GLenum),
    FenceSync: unsafe extern "C" fn(GLenum, u32) -> GLsync,
    WaitSync: unsafe extern "C" fn(GLsync, u32, u64),
    DeleteSync: unsafe extern "C" fn(GLsync),
    // the person mask's read back (GL 4.5 core)
    ClientWaitSync: unsafe extern "C" fn(GLsync, u32, u64) -> GLenum,
    GenBuffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    DeleteBuffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    BindBuffer: unsafe extern "C" fn(GLenum, GLuint),
    BufferData: unsafe extern "C" fn(GLenum, isize, *const c_void, GLenum),
    MapBufferRange: unsafe extern "C" fn(GLenum, isize, isize, u32) -> *mut c_void,
    UnmapBuffer: unsafe extern "C" fn(GLenum) -> u8,
    // GPU time stamps (a benchmark's measure; GL 3.3 core)
    GenQueries: unsafe extern "C" fn(GLsizei, *mut GLuint),
    DeleteQueries: unsafe extern "C" fn(GLsizei, *const GLuint),
    QueryCounter: unsafe extern "C" fn(GLuint, GLenum),
    GetQueryObjectui64v: unsafe extern "C" fn(GLuint, GLenum, *mut u64),
}

/// The handles another thread needs to make a context that shares this one's textures (EGL handles are not tied to a
/// thread; only a context's being current is).
#[derive(Clone, Copy, Debug)]
pub struct ShareRoot {
    display: EGLDisplay,
    context: EGLContext,
}

// SAFETY: EGL display and context handles may be used from any thread; the context is only made current where it is
// created (a shared context is a new one), never the root itself.
unsafe impl Send for ShareRoot {}
// SAFETY: as above: the handles are only read.
unsafe impl Sync for ShareRoot {}

/// GPU work submitted in one context, for another context of the same share group to wait on before it reads what
/// that work wrote. Used once: [`GlContext::wait`] consumes it.
#[derive(Debug)]
pub struct Fence(GLsync);

// SAFETY: a GL sync object belongs to the share group, not to a thread; it is waited on and deleted exactly once.
unsafe impl Send for Fence {}

/// The program that draws a layer: a quad placed on the canvas (and turned around its centre), sampling a rectangle of
/// a texture, with an opacity, a mask, a chroma key, a colour adjustment and its blurred background mixed in where the
/// person is not. The uniforms' locations are looked up once, when it is made.
#[derive(Clone, Copy)]
struct LayerProgram {
    program: GLuint,
    vao: GLuint,
    dst: GLint,
    canvas: GLint,
    rot: GLint,
    src: GLint,
    alpha: GLint,
    tex: GLint,
    mask: GLint,
    mask_dir: GLint,
    key: GLint,
    grade: GLint,
    picture: GLint,
    blurred: GLint,
    person: GLint,
    blur: GLint,
}

/// The background blur's passes: the part of a frame a layer shows shrunk and weighted by how much each pixel is
/// background (`prep`), then a gaussian along one direction (`pass`, run twice). Both draw a quad over their target.
#[derive(Clone, Copy)]
struct BlurPrograms {
    vao: GLuint,
    prep: GLuint,
    prep_tex: GLint,
    prep_person: GLint,
    prep_src: GLint,
    prep_texel: GLint,
    prep_taps: GLint,
    prep_has_person: GLint,
    pass: GLuint,
    pass_tex: GLint,
    pass_dir: GLint,
    pass_sigma: GLint,
    pass_radius: GLint,
}

/// Two textures of one size the blur passes go back and forth between, each with a framebuffer of its own (made once
/// per size, checked once, then reused: a pass only binds it).
#[derive(Clone, Copy, Debug)]
struct BlurTarget {
    width: u32,
    height: u32,
    a: GLuint,
    b: GLuint,
    fa: GLuint,
    fb: GLuint,
}

/// At most this many sizes of blur targets are kept (one per blurred layer of a scene and format it is drawn in: eight
/// layers in three formats, whose sizes rarely change); a new size past it takes the oldest one's place.
const BLUR_TARGETS: usize = 24;

/// A frame shrunk on the GPU (halvings, each a box filter), read back into a pixel buffer without waiting: the
/// textures of each step (the last of the target size), the buffer, and the fence of a read back under way.
struct Shrink {
    from: (u32, u32),
    to: (u32, u32),
    levels: Vec<(GLuint, u32, u32)>,
    pbo: GLuint,
    pending: Option<GLsync>,
}

/// The shape a layer is cut to; sizes in canvas pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LayerMask {
    #[default]
    None,
    /// The place's rectangle, its corners rounded by `radius`, its edges soft over `feather`.
    Rect { radius: f32, feather: f32 },
    /// The ellipse that fills the place, its edge soft over `feather`.
    Ellipse { feather: f32 },
    /// Opaque, then a linear fade to transparent toward `angle_deg` (0: the right, 90: the bottom) over the last
    /// `feather` pixels before the far edge (0: across the whole layer).
    Gradient { angle_deg: f32, feather: f32 },
}

/// How a layer looks besides its place, crop and opacity. [`LayerEffects::NONE`] draws it as it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerEffects {
    /// Pixels cut from each side of the part shown (top, right, bottom, left), against the frame's real size.
    pub trim: [u32; 4],
    /// Degrees clockwise around the centre of the place.
    pub rotation_deg: f32,
    pub mask: LayerMask,
    /// The key colour (RGB) and how far from it a colour still goes (0…1): those pixels become transparent.
    pub chroma_key: Option<([u8; 3], f32)>,
    /// -100 (cooler, bluer) to 100 (warmer, redder).
    pub temperature: f32,
    /// -100 (flat grey) to 100 (twice the contrast), around mid-grey.
    pub contrast: f32,
    /// The texture is a picture with its own transparency (premultiplied alpha, see [`GlContext::picture_texture`]):
    /// what it leaves transparent shows what is under it. False for frames of the screen, whose fourth byte is padding:
    /// they are opaque.
    pub picture_alpha: bool,
    /// The background blurred around the person, this strong (0…1: none to the strongest); see
    /// [`GlContext::draw_layer_with_person`] for the person mask.
    pub background_blur: Option<f32>,
}

impl LayerEffects {
    pub const NONE: LayerEffects = LayerEffects {
        trim: [0; 4],
        rotation_deg: 0.0,
        mask: LayerMask::None,
        chroma_key: None,
        temperature: 0.0,
        contrast: 0.0,
        picture_alpha: false,
        background_blur: None,
    };
}

impl Default for LayerEffects {
    fn default() -> Self {
        LayerEffects::NONE
    }
}

/// How much the temperature changes the red and blue gains at ±100.
const TEMPERATURE_GAIN: f32 = 0.3;

// The place is in canvas pixels (row 0 the top): the quad turns around its centre in pixels, so the canvas's aspect
// does not skew it, then goes to device coordinates (row y is device -1 + 2y/h; nothing is flipped: frames and
// canvases are textures read and written the same way). `lp` is where in the (unturned) place, in pixels, for the mask.
const LAYER_VS: &str = "#version 450 core
uniform vec4 dst;
uniform vec2 canvas;
uniform vec2 rot;
uniform vec4 src;
out vec2 uv;
out vec2 lp;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    vec2 size = dst.zw - dst.xy;
    lp = p * size;
    vec2 d = lp - 0.5 * size;
    vec2 at = dst.xy + 0.5 * size + vec2(d.x * rot.x - d.y * rot.y, d.x * rot.y + d.y * rot.x);
    gl_Position = vec4(at / canvas * 2.0 - 1.0, 0.0, 1.0);
    uv = mix(src.xy, src.zw, p);
}
\0";

// mask: kind (0 none, 1 rectangle, 2 ellipse, 3 gradient), radius, feather; mask_dir: the gradient's direction;
// key: the key colour's chroma (Cb, Cr, BT.709), the tolerance, 1 when keying; grade: red gain, blue gain, contrast;
// picture: 1 when the texture's alpha is the picture's (premultiplied: its colour is divided back before the effects,
// and its alpha joins the layer's), 0 for frames (opaque, whatever their padding byte holds). A keyed colour within the tolerance of the key goes transparent, wholly kept 0.08 past it (a soft edge); up to 0.1
// past it, it loses its colour toward grey (the key's spill on edges and hair).
// blur: 1 when the background is blurred, its second value 1 when there is a person mask (none yet: all of it is
// background). `blurred` covers the part shown (`src`), weighted by how much each pixel is background (its alpha): its
// colour divided by that is the background alone, so the person's colours do not bleed round them. `person` covers the
// whole frame (0 background, 1 person), scaled up smoothly and given a soft edge.
const LAYER_FS: &str = "#version 450 core
uniform sampler2D tex;
uniform sampler2D blurred;
uniform sampler2D person;
uniform float alpha;
uniform vec4 dst;
uniform vec4 src;
uniform vec4 mask;
uniform vec2 mask_dir;
uniform vec4 key;
uniform vec3 grade;
uniform float picture;
uniform vec2 blur;
in vec2 uv;
in vec2 lp;
out vec4 color;
float edge(float d, float feather) {
    return clamp((0.5 - d) / max(feather, 1.0), 0.0, 1.0);
}
void main() {
    vec4 t = texture(tex, uv);
    vec3 c = t.rgb;
    float a = alpha;
    if (picture > 0.5) {
        c = t.a > 0.0 ? t.rgb / t.a : vec3(0.0);
        a *= t.a;
    }
    if (blur.x > 0.5) {
        vec4 b = texture(blurred, (uv - src.xy) / (src.zw - src.xy));
        float p = blur.y > 0.5 ? smoothstep(PERSON_LO, PERSON_HI, texture(person, uv).r) : 0.0;
        c = mix(b.a > 0.004 ? b.rgb / b.a : c, c, p);
    }
    if (key.w > 0.5) {
        vec2 chroma = vec2(dot(c, vec3(-0.1146, -0.3854, 0.5)), dot(c, vec3(0.5, -0.4542, -0.0458)));
        float off = distance(chroma, key.xy) - key.z;
        a *= pow(clamp(off / 0.08, 0.0, 1.0), 1.5);
        float grey = dot(c, vec3(0.2126, 0.7152, 0.0722));
        c = mix(vec3(grey), c, pow(clamp(off / 0.1, 0.0, 1.0), 1.5));
    }
    c = clamp((c * vec3(grade.x, 1.0, grade.y) - 0.5) * grade.z + 0.5, 0.0, 1.0);
    if (mask.x > 0.5) {
        vec2 hs = 0.5 * (dst.zw - dst.xy);
        vec2 q = lp - hs;
        float m;
        if (mask.x < 1.5) {
            float r = min(mask.y, min(hs.x, hs.y));
            vec2 e = abs(q) - (hs - r);
            m = edge(length(max(e, 0.0)) + min(max(e.x, e.y), 0.0) - r, mask.z);
        } else if (mask.x < 2.5) {
            float k0 = length(q / hs);
            float k1 = length(q / (hs * hs));
            m = edge(k1 > 1e-6 ? k0 * (k0 - 1.0) / k1 : -min(hs.x, hs.y), mask.z);
        } else {
            float reach = abs(hs.x * mask_dir.x) + abs(hs.y * mask_dir.y);
            float left = reach - dot(q, mask_dir);
            float fade = mask.z > 0.0 ? min(mask.z, 2.0 * reach) : 2.0 * reach;
            m = clamp(left / max(fade, 1e-6), 0.0, 1.0);
        }
        a *= m;
    }
    color = vec4(c, a);
}
\0";

// A quad over the whole target (the blur passes); `uv` 0…1 across it, row 0 the target's row 0 (nothing is flipped).
const QUAD_VS: &str = "#version 450 core
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    uv = p;
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
\0";

// The part of a frame a layer shows (`src`), shrunk: each pixel the mean of `taps` × `taps` bilinear samples (each of
// 2 × 2 texels: a box of the pixel's footprint), never reaching past the part shown (an area of a screen shows nothing
// of what is around it). Each sample is weighted by how much it is background (1 - person; 1 without a mask), and the
// result premultiplied: the colour times the weight, the weight in alpha.
const BLUR_PREP_FS: &str = "#version 450 core
uniform sampler2D tex;
uniform sampler2D person;
uniform vec4 src;
uniform vec2 texel;
uniform int taps;
uniform float has_person;
in vec2 uv;
out vec4 color;
void main() {
    vec2 f = mix(src.xy, src.zw, uv);
    vec2 lo = src.xy + 0.5 * texel;
    vec2 hi = src.zw - 0.5 * texel;
    vec3 sum = vec3(0.0);
    float weight = 0.0;
    for (int j = 0; j < taps; j++) {
        for (int i = 0; i < taps; i++) {
            vec2 at = clamp(f + vec2(float(2 * i + 1 - taps), float(2 * j + 1 - taps)) * texel, lo, hi);
            float w = has_person > 0.5 ? 1.0 - smoothstep(PERSON_LO, PERSON_HI, texture(person, at).r) : 1.0;
            sum += texture(tex, at).rgb * w;
            weight += w;
        }
    }
    float n = float(taps * taps);
    color = vec4(sum / n, weight / n);
}
\0";

// One direction of a gaussian of `sigma` pixels of this texture, `radius` pixels each side, two pixels per sample (a
// bilinear sample between them, placed by their weights).
const BLUR_PASS_FS: &str = "#version 450 core
uniform sampler2D tex;
uniform vec2 dir;
uniform float sigma;
uniform int radius;
in vec2 uv;
out vec4 color;
void main() {
    float k = -0.5 / (sigma * sigma);
    vec4 sum = texture(tex, uv);
    float weight = 1.0;
    for (int i = 1; i <= radius; i += 2) {
        float w0 = exp(k * float(i * i));
        float w1 = exp(k * float((i + 1) * (i + 1)));
        float w = w0 + w1;
        float o = (float(i) * w0 + float(i + 1) * w1) / w;
        sum += (texture(tex, uv + dir * o) + texture(tex, uv - dir * o)) * w;
        weight += 2.0 * w;
    }
    color = sum / weight;
}
\0";

/// Where the person mask's soft edge lies (0…1 of the model's certainty): below it background, above it person.
const PERSON_EDGE: (f32, f32) = (0.3, 0.7);

/// How strong the strongest blur is: its gaussian's sigma, as a share of the height of the part a layer shows (1080
/// rows: 32 px).
pub const BLUR_SIGMA_OF_HEIGHT: f32 = 0.03;

/// The blur runs at the part shown halved until at most this many rows (1080 → 270, 2160 → 270, 720 → 180): the same
/// cost whatever its size, and a wide gaussian with few samples.
const BLUR_ROWS: u32 = 300;

/// The widest gaussian, pixels each side at the reduced size.
const BLUR_RADIUS_MAX: i32 = 48;

/// The size the blur of a `w` × `h` part runs at: (width, height, how many times smaller).
pub fn blur_size(w: u32, h: u32) -> (u32, u32, u32) {
    let mut d = 2;
    while h / d > BLUR_ROWS && d < 16 {
        d *= 2;
    }
    (w.div_ceil(d).max(1), h.div_ceil(d).max(1), d)
}

/// The gaussian of a blur this `strength` (0…1) over a part `h` rows tall shrunk `d` times: (sigma, radius), in pixels
/// of the reduced size.
pub fn blur_gaussian(strength: f32, h: u32, d: u32) -> (f32, i32) {
    let sigma = (strength.clamp(0.0, 1.0) * BLUR_SIGMA_OF_HEIGHT * h as f32 / d as f32).max(0.5);
    (sigma, ((sigma * 2.5).ceil() as i32).clamp(1, BLUR_RADIUS_MAX))
}

/// A shader's source with the person mask's edge put in.
fn with_person_edge(src: &str) -> String {
    src.replace("PERSON_LO", &format!("{:.3}", PERSON_EDGE.0)).replace("PERSON_HI", &format!("{:.3}", PERSON_EDGE.1))
}

/// What of a `src_w` × `src_h` frame a layer shows, as texture coordinates (u0, v0, u1, v1): its `crop` (clipped to
/// the frame; the whole frame when none), then `trim` pixels cut from each side of that (top, right, bottom, left).
/// None when nothing of the crop is on the frame (never the whole frame instead: a crop is what the person approved,
/// an area of a monitor), or when the trim leaves nothing of this frame. Frames and canvases are textures whose row 0
/// is the picture's top, read and written the same way: nothing is flipped.
pub fn layer_src(src_w: u32, src_h: u32, crop: Option<Rect>, trim: [u32; 4]) -> Option<[f32; 4]> {
    let c = match crop {
        Some(c) => c.clipped(src_w, src_h)?,
        None => Rect { x: 0, y: 0, width: src_w, height: src_h },
    };
    let [top, right, bottom, left] = trim;
    let w = c.width.saturating_sub(left.saturating_add(right));
    let h = c.height.saturating_sub(top.saturating_add(bottom));
    if w == 0 || h == 0 {
        return None;
    }
    let (x, y) = (f64::from(c.x) + f64::from(left), f64::from(c.y) + f64::from(top));
    let (sw, sh) = (f64::from(src_w.max(1)), f64::from(src_h.max(1)));
    Some([(x / sw) as f32, (y / sh) as f32, ((x + f64::from(w)) / sw) as f32, ((y + f64::from(h)) / sh) as f32])
}

/// Where the corners of a layer placed at `place` and turned `rotation_deg` clockwise around its centre land on a
/// `canvas_w` × `canvas_h` canvas, in device coordinates (row `y` is device `-1 + 2y/h`), in the order the quad is
/// drawn: top-left, top-right, bottom-left, bottom-right of the layer. The layer program's vertex stage does the same.
pub fn layer_corners(canvas_w: u32, canvas_h: u32, place: impl Into<cast_core::Place>, rotation_deg: f32) -> [[f32; 2]; 4] {
    let place = place.into();
    let (cos, sin) = turn(rotation_deg);
    let (cos, sin) = (f64::from(cos), f64::from(sin));
    let (w, h) = (f64::from(place.width), f64::from(place.height));
    let (cx, cy) = (f64::from(place.x) + w / 2.0, f64::from(place.y) + h / 2.0);
    let mut out = [[0.0; 2]; 4];
    for (i, o) in out.iter_mut().enumerate() {
        let (dx, dy) = ((i & 1) as f64 * w - w / 2.0, (i >> 1) as f64 * h - h / 2.0);
        let (x, y) = (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos);
        *o = [(x / f64::from(canvas_w) * 2.0 - 1.0) as f32, (y / f64::from(canvas_h) * 2.0 - 1.0) as f32];
    }
    out
}

/// The cosine and sine of a clockwise turn of `deg` degrees (rows go down, so clockwise is the positive angle).
fn turn(deg: f32) -> (f32, f32) {
    let r = deg.to_radians();
    (r.cos(), r.sin())
}

/// The mask as the layer program takes it: (kind, radius, feather, 0) and the gradient's direction. A layer turned
/// off the right angles gets a plain rectangle mask: its edges, no longer on pixel rows, are smoothed over a pixel.
fn mask_uniforms(mask: LayerMask, rotation_deg: f32) -> ([f32; 4], [f32; 2]) {
    match mask {
        LayerMask::None if rotation_deg % 90.0 != 0.0 => ([1.0, 0.0, 0.0, 0.0], [1.0, 0.0]),
        LayerMask::None => ([0.0; 4], [1.0, 0.0]),
        LayerMask::Rect { radius, feather } => ([1.0, radius.max(0.0), feather.max(0.0), 0.0], [1.0, 0.0]),
        LayerMask::Ellipse { feather } => ([2.0, 0.0, feather.max(0.0), 0.0], [1.0, 0.0]),
        LayerMask::Gradient { angle_deg, feather } => {
            let (cos, sin) = turn(angle_deg);
            ([3.0, 0.0, feather.max(0.0), 0.0], [cos, sin])
        }
    }
}

/// A colour's chroma (Cb, Cr of BT.709, centred on 0), as the layer program reckons it.
pub fn chroma(rgb: [u8; 3]) -> [f32; 2] {
    let [r, g, b] = rgb.map(|v| f32::from(v) / 255.0);
    [-0.1146 * r - 0.3854 * g + 0.5 * b, 0.5 * r - 0.4542 * g - 0.0458 * b]
}

/// The chroma key as the layer program takes it: the key's chroma, the tolerance, and 1 when keying.
fn key_uniform(key: Option<([u8; 3], f32)>) -> [f32; 4] {
    match key {
        Some((rgb, tolerance)) => {
            let [cb, cr] = chroma(rgb);
            [cb, cr, tolerance.clamp(0.0, 1.0), 1.0]
        }
        None => [0.0; 4],
    }
}

/// The colour adjustment as the layer program takes it: the red gain, the blue gain and the contrast factor (all 1:
/// nothing changes).
pub fn grade_uniform(temperature: f32, contrast: f32) -> [f32; 3] {
    let t = temperature.clamp(-100.0, 100.0) / 100.0 * TEMPERATURE_GAIN;
    [1.0 + t, 1.0 - t, 1.0 + contrast.clamp(-100.0, 100.0) / 100.0]
}

/// A texture imported from a DMA-BUF, kept while its buffer comes back (PipeWire cycles a few buffers).
struct Import {
    fd: i32,
    inode: u64,
    width: u32,
    height: u32,
    modifier: u64,
    image: EGLImage,
    texture: GLuint,
}

/// The GL context and the frame operations on it.
pub struct GlContext {
    egl: Egl,
    gl: Gl,
    display: EGLDisplay,
    context: EGLContext,
    /// The render node of the GPU (`/dev/dri/renderD128`).
    pub render_node: String,
    pub renderer: String,
    imports: Vec<Import>,
    upload: Option<(GLuint, u32, u32)>,
    read_fbo: GLuint,
    draw_fbo: GLuint,
    /// The layer program, made on first use.
    layer: Option<LayerProgram>,
    /// The background blur's programs and targets, made on first use.
    blur: Option<BlurPrograms>,
    blur_targets: Vec<BlurTarget>,
    /// The person mask's shrink and read back, made on first use.
    shrink: Option<Shrink>,
    /// This context counts as one of the display's users (see [`start_display`]); a shared one leaves it to its root.
    owns_display: bool,
    /// Another handle on a context someone else owns ([`GlContext::alias`]): dropping it leaves the context alone.
    alias: bool,
}

/// GL could not be set up, or a frame could not be imported.
#[derive(Debug)]
pub struct GlError(pub String);

impl std::fmt::Display for GlError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err(s: impl Into<String>) -> GlError {
    GlError(s.into())
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: EGL/GL return NUL-terminated static strings; checked for null above.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

impl Egl {
    fn load() -> Result<Egl, GlError> {
        // (loaded once and kept: crate::driver_library)
        let lib = crate::driver_library("libEGL.so.1").map_err(|e| err(format!("libEGL: {e}")))?;
        let get_proc_address: unsafe extern "C" fn(*const c_char) -> *mut c_void =
            sym!(lib, "eglGetProcAddress").ok_or_else(|| err("eglGetProcAddress"))?;
        macro_rules! ext {
            ($name:literal) => {{
                // SAFETY: eglGetProcAddress takes a NUL-terminated name.
                let p = unsafe { get_proc_address(concat!($name, "\0").as_ptr().cast()) };
                if p.is_null() {
                    None
                } else {
                    // SAFETY: the pointer is the extension function named, with the signature of the field it fills.
                    Some(unsafe { std::mem::transmute::<*mut c_void, _>(p) })
                }
            }};
        }
        Ok(Egl {
            initialize: sym!(lib, "eglInitialize").ok_or_else(|| err("eglInitialize"))?,
            terminate: sym!(lib, "eglTerminate").ok_or_else(|| err("eglTerminate"))?,
            query_string: sym!(lib, "eglQueryString").ok_or_else(|| err("eglQueryString"))?,
            bind_api: sym!(lib, "eglBindAPI").ok_or_else(|| err("eglBindAPI"))?,
            create_context: sym!(lib, "eglCreateContext").ok_or_else(|| err("eglCreateContext"))?,
            destroy_context: sym!(lib, "eglDestroyContext").ok_or_else(|| err("eglDestroyContext"))?,
            make_current: sym!(lib, "eglMakeCurrent").ok_or_else(|| err("eglMakeCurrent"))?,
            get_error: sym!(lib, "eglGetError").ok_or_else(|| err("eglGetError"))?,
            query_devices: ext!("eglQueryDevicesEXT").ok_or_else(|| err("EGL_EXT_device_enumeration"))?,
            query_device_string: ext!("eglQueryDeviceStringEXT").ok_or_else(|| err("EGL_EXT_device_query"))?,
            get_platform_display: ext!("eglGetPlatformDisplayEXT").ok_or_else(|| err("EGL_EXT_platform_base"))?,
            create_image: ext!("eglCreateImageKHR").ok_or_else(|| err("EGL_KHR_image_base"))?,
            destroy_image: ext!("eglDestroyImageKHR").ok_or_else(|| err("EGL_KHR_image_base"))?,
            query_dmabuf_modifiers: ext!("eglQueryDmaBufModifiersEXT"),
            get_proc_address,
            _lib: lib,
        })
    }
}

impl Gl {
    fn load(egl: &Egl) -> Result<Gl, GlError> {
        macro_rules! f {
            ($name:literal) => {{
                // SAFETY: eglGetProcAddress takes a NUL-terminated name.
                let p = unsafe { (egl.get_proc_address)(concat!($name, "\0").as_ptr().cast()) };
                if p.is_null() {
                    return Err(err(concat!("GL: ", $name)));
                }
                // SAFETY: the pointer is the GL function named, with the signature of the field it fills.
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Ok(Gl {
            GenTextures: f!("glGenTextures"),
            DeleteTextures: f!("glDeleteTextures"),
            BindTexture: f!("glBindTexture"),
            TexParameteri: f!("glTexParameteri"),
            TexStorage2D: f!("glTexStorage2D"),
            TexSubImage2D: f!("glTexSubImage2D"),
            PixelStorei: f!("glPixelStorei"),
            GenFramebuffers: f!("glGenFramebuffers"),
            DeleteFramebuffers: f!("glDeleteFramebuffers"),
            BindFramebuffer: f!("glBindFramebuffer"),
            FramebufferTexture2D: f!("glFramebufferTexture2D"),
            CheckFramebufferStatus: f!("glCheckFramebufferStatus"),
            BlitFramebuffer: f!("glBlitFramebuffer"),
            ReadPixels: f!("glReadPixels"),
            Finish: f!("glFinish"),
            Flush: f!("glFlush"),
            GetError: f!("glGetError"),
            GetString: f!("glGetString"),
            EGLImageTargetTexture2DOES: f!("glEGLImageTargetTexture2DOES"),
            CreateShader: f!("glCreateShader"),
            ShaderSource: f!("glShaderSource"),
            CompileShader: f!("glCompileShader"),
            GetShaderiv: f!("glGetShaderiv"),
            DeleteShader: f!("glDeleteShader"),
            CreateProgram: f!("glCreateProgram"),
            AttachShader: f!("glAttachShader"),
            LinkProgram: f!("glLinkProgram"),
            GetProgramiv: f!("glGetProgramiv"),
            UseProgram: f!("glUseProgram"),
            DeleteProgram: f!("glDeleteProgram"),
            GetUniformLocation: f!("glGetUniformLocation"),
            Uniform4f: f!("glUniform4f"),
            Uniform3f: f!("glUniform3f"),
            Uniform2f: f!("glUniform2f"),
            Uniform1f: f!("glUniform1f"),
            Uniform1i: f!("glUniform1i"),
            GenVertexArrays: f!("glGenVertexArrays"),
            BindVertexArray: f!("glBindVertexArray"),
            DeleteVertexArrays: f!("glDeleteVertexArrays"),
            DrawArrays: f!("glDrawArrays"),
            Viewport: f!("glViewport"),
            Enable: f!("glEnable"),
            Disable: f!("glDisable"),
            BlendFuncSeparate: f!("glBlendFuncSeparate"),
            ClearColor: f!("glClearColor"),
            Clear: f!("glClear"),
            ActiveTexture: f!("glActiveTexture"),
            FenceSync: f!("glFenceSync"),
            WaitSync: f!("glWaitSync"),
            DeleteSync: f!("glDeleteSync"),
            ClientWaitSync: f!("glClientWaitSync"),
            GenBuffers: f!("glGenBuffers"),
            DeleteBuffers: f!("glDeleteBuffers"),
            BindBuffer: f!("glBindBuffer"),
            BufferData: f!("glBufferData"),
            MapBufferRange: f!("glMapBufferRange"),
            UnmapBuffer: f!("glUnmapBuffer"),
            GenQueries: f!("glGenQueries"),
            DeleteQueries: f!("glDeleteQueries"),
            QueryCounter: f!("glQueryCounter"),
            GetQueryObjectui64v: f!("glGetQueryObjectui64v"),
        })
    }
}

/// The inode of an fd: PipeWire may hand the same buffer under another fd number, and a closed fd number may be
/// reused by another buffer; (fd, inode) identifies a buffer.
fn inode(fd: i32) -> u64 {
    // SAFETY: fstat writes only the stat struct we pass; an invalid fd just fails.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstat(fd, &mut st) } == 0 {
        st.st_ino
    } else {
        0
    }
}

impl GlContext {
    /// A desktop GL 4.5 core context on the GPU whose render node is `render_node` (or the first GPU with one), made
    /// current on this thread.
    pub fn new(render_node: Option<&str>) -> Result<GlContext, GlError> {
        // no program is started while the driver starts (NVIDIA's fork handler before its lock: cast_core::fork)
        let _gpu = cast_core::fork::gpu_starting();
        let egl = Egl::load()?;
        let mut devices = [ptr::null_mut(); 16];
        let mut n = 0;
        // SAFETY: the array has room for 16 devices and n receives how many were written.
        if unsafe { (egl.query_devices)(16, devices.as_mut_ptr(), &mut n) } == 0 || n == 0 {
            return Err(err("no EGL device"));
        }
        let mut chosen = None;
        for &dev in &devices[..n as usize] {
            // SAFETY: dev came from eglQueryDevicesEXT; the strings are static or null.
            let node = cstr(unsafe { (egl.query_device_string)(dev, EGL_DRM_RENDER_NODE_FILE_EXT) });
            if node.is_empty() {
                continue;
            }
            if render_node.is_none_or(|r| r == node) {
                chosen = Some((dev, node));
                break;
            }
        }
        let Some((device, node)) = chosen else { return Err(err("no EGL device with a render node")) };
        // SAFETY: a valid device handle and an empty attribute list.
        let display = unsafe { (egl.get_platform_display)(EGL_PLATFORM_DEVICE_EXT, device, [EGL_NONE].as_ptr()) };
        if display.is_null() {
            return Err(err("eglGetPlatformDisplayEXT"));
        }
        start_display(&egl, display)?;
        // SAFETY: display is initialised.
        let exts = cstr(unsafe { (egl.query_string)(display, EGL_EXTENSIONS) });
        for needed in ["EGL_KHR_surfaceless_context", "EGL_EXT_image_dma_buf_import"] {
            if !exts.split(' ').any(|e| e == needed) {
                end_display(&egl, display);
                return Err(err(format!("{needed} missing")));
            }
        }
        // SAFETY: a plain API switch.
        unsafe { (egl.bind_api)(EGL_OPENGL_API) };
        let attribs = [
            EGL_CONTEXT_MAJOR_VERSION,
            4,
            EGL_CONTEXT_MINOR_VERSION,
            5,
            EGL_CONTEXT_OPENGL_PROFILE_MASK,
            EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
            EGL_NONE,
        ];
        // SAFETY: no config (EGL_KHR_no_config_context, needed for surfaceless), no share context.
        let context = unsafe { (egl.create_context)(display, ptr::null_mut(), ptr::null_mut(), attribs.as_ptr()) };
        if context.is_null() {
            // SAFETY: display is initialised.
            let e = unsafe { (egl.get_error)() };
            end_display(&egl, display);
            return Err(err(format!("eglCreateContext: {e:#x}")));
        }
        // SAFETY: surfaceless make-current (EGL_KHR_surfaceless_context, checked above).
        if unsafe { (egl.make_current)(display, ptr::null_mut(), ptr::null_mut(), context) } == 0 {
            // SAFETY: both handles are valid.
            unsafe { (egl.destroy_context)(display, context) };
            end_display(&egl, display);
            return Err(err("eglMakeCurrent"));
        }
        let gl = match Gl::load(&egl) {
            Ok(gl) => gl,
            Err(e) => {
                // SAFETY: both handles are valid and the context is current on this thread; nothing uses them after.
                unsafe {
                    (egl.make_current)(display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                    (egl.destroy_context)(display, context);
                }
                end_display(&egl, display);
                return Err(e);
            }
        };
        // SAFETY: the context is current; GetString returns a static string.
        let renderer = cstr(unsafe { (gl.GetString)(GL_RENDERER) }.cast());
        let (mut read_fbo, mut draw_fbo) = (0, 0);
        // SAFETY: the context is current; each call writes one name.
        unsafe {
            (gl.GenFramebuffers)(1, &mut read_fbo);
            (gl.GenFramebuffers)(1, &mut draw_fbo);
        }
        // (the vendor's libraries the driver just loaded: held from now on)
        crate::keep_vendor_libraries();
        let mut g = GlContext {
            egl,
            gl,
            display,
            context,
            render_node: node,
            renderer,
            imports: Vec::new(),
            upload: None,
            read_fbo,
            draw_fbo,
            layer: None,
            blur: None,
            blur_targets: Vec::with_capacity(BLUR_TARGETS),
            shrink: None,
            owns_display: true,
            alias: false,
        };
        g.prime_readback();
        Ok(g)
    }

    /// What another thread needs to make a context sharing this one's textures ([`GlContext::new_shared`]).
    pub fn share_root(&self) -> ShareRoot {
        ShareRoot { display: self.display, context: self.context }
    }

    /// A new context on the root's GPU that shares its textures and fences, made current on this thread. It leaves
    /// the display to the root: drop every shared context before the root.
    pub fn new_shared(root: ShareRoot, render_node: String) -> Result<GlContext, GlError> {
        // no program is started while the driver makes a context (NVIDIA's fork handler before its lock: cast_core::fork)
        let _gpu = cast_core::fork::gpu_starting();
        let egl = Egl::load()?;
        // SAFETY: a plain API switch.
        unsafe { (egl.bind_api)(EGL_OPENGL_API) };
        let attribs = [
            EGL_CONTEXT_MAJOR_VERSION,
            4,
            EGL_CONTEXT_MINOR_VERSION,
            5,
            EGL_CONTEXT_OPENGL_PROFILE_MASK,
            EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
            EGL_NONE,
        ];
        // SAFETY: the root's display is initialised and its context alive (the caller keeps the root until this one
        // is dropped); no config (surfaceless, as the root).
        let context = unsafe { (egl.create_context)(root.display, ptr::null_mut(), root.context, attribs.as_ptr()) };
        if context.is_null() {
            // SAFETY: plain error query.
            return Err(err(format!("eglCreateContext (shared): {:#x}", unsafe { (egl.get_error)() })));
        }
        // SAFETY: surfaceless make-current on this thread (the root was made that way, so the display supports it).
        if unsafe { (egl.make_current)(root.display, ptr::null_mut(), ptr::null_mut(), context) } == 0 {
            // SAFETY: the context is ours and not current anywhere.
            unsafe { (egl.destroy_context)(root.display, context) };
            return Err(err("eglMakeCurrent (shared)"));
        }
        let gl = Gl::load(&egl)?;
        // SAFETY: the context is current; GetString returns a static string.
        let renderer = cstr(unsafe { (gl.GetString)(GL_RENDERER) }.cast());
        let (mut read_fbo, mut draw_fbo) = (0, 0);
        // SAFETY: the context is current; each call writes one name (framebuffers are not shared: these are its own).
        unsafe {
            (gl.GenFramebuffers)(1, &mut read_fbo);
            (gl.GenFramebuffers)(1, &mut draw_fbo);
        }
        let mut g = GlContext {
            egl,
            gl,
            display: root.display,
            context,
            render_node,
            renderer,
            imports: Vec::new(),
            upload: None,
            read_fbo,
            draw_fbo,
            layer: None,
            blur: None,
            blur_targets: Vec::with_capacity(BLUR_TARGETS),
            shrink: None,
            owns_display: false,
            alias: false,
        };
        g.prime_readback();
        Ok(g)
    }

    /// Reads one pixel back before anything else is done in the context. Measured on the NVIDIA driver: in a context
    /// whose first read back comes after an upload from memory (a shared-memory frame), every read back afterwards
    /// crawls (640 × 360 BGRA: 48–160 ms, about 19 MB/s; the live picture of one source fell to a few pictures a second
    /// and stalled the stream); read once first, they take 0.1–2 ms. Costs well under a millisecond, once.
    fn prime_readback(&mut self) {
        let one = self.create_texture(1, 1);
        if self.clear(one, 1, 1, [0.0, 0.0, 0.0, 1.0]).is_ok() {
            let mut px = Vec::with_capacity(4);
            self.read_bgra(one, 1, 1, &mut px);
        }
        self.delete_texture(one);
    }

    /// Marks the moment the GPU reaches this point of the work submitted (a benchmark's measure, never the hot path):
    /// read it with [`GlContext::timestamp_ns`].
    pub fn timestamp(&self) -> u32 {
        let mut q = 0;
        // SAFETY: the context is current; one query name is written and stamped (GL 3.3 core).
        unsafe {
            (self.gl.GenQueries)(1, &mut q);
            (self.gl.QueryCounter)(q, GL_TIMESTAMP);
        }
        q
    }

    /// The GPU's clock, ns, when it reached the point marked by `q` (waits for it), and the mark goes.
    pub fn timestamp_ns(&self, q: u32) -> u64 {
        let mut ns = 0u64;
        // SAFETY: the context is current; `q` is a query this context made, read once (waiting for its result), then
        // deleted.
        unsafe {
            (self.gl.GetQueryObjectui64v)(q, GL_QUERY_RESULT, &mut ns);
            (self.gl.DeleteQueries)(1, &q);
        }
        ns
    }

    /// Another handle on this very context, for a second user on this thread (another encoder of the same canvases):
    /// the same EGL context, so no switch and nothing copied; its own framebuffers and programs. Dropping it leaves the
    /// context alone; drop every alias before the context itself.
    pub fn alias(&self) -> Result<GlContext, GlError> {
        let egl = Egl::load()?;
        let gl = Gl::load(&egl)?;
        let (mut read_fbo, mut draw_fbo) = (0, 0);
        // SAFETY: the context is current on this thread (its owner's); each call writes one name (framebuffers are not
        // shared between handles: these are the alias's own).
        unsafe {
            (gl.GenFramebuffers)(1, &mut read_fbo);
            (gl.GenFramebuffers)(1, &mut draw_fbo);
        }
        Ok(GlContext {
            egl,
            gl,
            display: self.display,
            context: self.context,
            render_node: self.render_node.clone(),
            renderer: self.renderer.clone(),
            imports: Vec::new(),
            upload: None,
            read_fbo,
            draw_fbo,
            layer: None,
            blur: None,
            blur_targets: Vec::with_capacity(BLUR_TARGETS),
            shrink: None,
            owns_display: false,
            alias: true,
        })
    }

    /// Marks the work submitted so far, for another context of the share group to wait on ([`GlContext::wait`]); the
    /// work is flushed so it runs.
    pub fn fence(&self) -> Fence {
        // SAFETY: the context is current; a fence on the commands so far, then a flush so it can be signalled.
        unsafe {
            let f = (self.gl.FenceSync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (self.gl.Flush)();
            Fence(f)
        }
    }

    /// Makes this context's next GPU work wait for `fence` (on the GPU: the thread does not block), then forgets it.
    pub fn wait(&self, fence: Fence) {
        if fence.0.is_null() {
            return;
        }
        // SAFETY: the context is current; the fence is a live sync object of the share group, used this once.
        unsafe {
            (self.gl.WaitSync)(fence.0, 0, GL_TIMEOUT_IGNORED);
            (self.gl.DeleteSync)(fence.0);
        }
    }

    /// Forgets a fence nobody will wait on.
    pub fn drop_fence(&self, fence: Fence) {
        if !fence.0.is_null() {
            // SAFETY: the context is current; the fence is a live sync object of the share group.
            unsafe { (self.gl.DeleteSync)(fence.0) };
        }
    }

    /// A program of the vertex and fragment sources `vs` and `fs` (NUL-terminated), or why not (`what` names it).
    fn program(&self, vs: &str, fs: &str, what: &str) -> Result<GLuint, GlError> {
        let gl = &self.gl;
        // SAFETY: the context is current; the sources are NUL-terminated; every object made here is checked or deleted
        // on failure.
        unsafe {
            let compile = |kind: GLenum, src: &str| -> Result<GLuint, GlError> {
                let sh = (gl.CreateShader)(kind);
                let p = src.as_ptr().cast::<c_char>();
                (gl.ShaderSource)(sh, 1, &p, ptr::null());
                (gl.CompileShader)(sh);
                let mut ok = 0;
                (gl.GetShaderiv)(sh, GL_COMPILE_STATUS, &mut ok);
                if ok == 0 {
                    (gl.DeleteShader)(sh);
                    return Err(err(format!("the {what} shader did not compile")));
                }
                Ok(sh)
            };
            let v = compile(GL_VERTEX_SHADER, vs)?;
            let f = match compile(GL_FRAGMENT_SHADER, fs) {
                Ok(f) => f,
                Err(e) => {
                    (gl.DeleteShader)(v);
                    return Err(e);
                }
            };
            let program = (gl.CreateProgram)();
            (gl.AttachShader)(program, v);
            (gl.AttachShader)(program, f);
            (gl.LinkProgram)(program);
            (gl.DeleteShader)(v);
            (gl.DeleteShader)(f);
            let mut ok = 0;
            (gl.GetProgramiv)(program, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                (gl.DeleteProgram)(program);
                return Err(err(format!("the {what} program did not link")));
            }
            Ok(program)
        }
    }

    /// Where uniform `name` (NUL-terminated) of `program` is.
    fn uniform(&self, program: GLuint, name: &str) -> GLint {
        // SAFETY: the context is current; the name is NUL-terminated.
        unsafe { (self.gl.GetUniformLocation)(program, name.as_ptr().cast()) }
    }

    fn layer_program(&mut self) -> Result<&LayerProgram, GlError> {
        if self.layer.is_none() {
            let program = self.program(LAYER_VS, &with_person_edge(LAYER_FS), "layer")?;
            let mut vao = 0;
            // SAFETY: the context is current; one name is written.
            unsafe { (self.gl.GenVertexArrays)(1, &mut vao) };
            let loc = |n: &str| self.uniform(program, n);
            self.layer = Some(LayerProgram {
                program,
                vao,
                dst: loc("dst\0"),
                canvas: loc("canvas\0"),
                rot: loc("rot\0"),
                src: loc("src\0"),
                alpha: loc("alpha\0"),
                tex: loc("tex\0"),
                mask: loc("mask\0"),
                mask_dir: loc("mask_dir\0"),
                key: loc("key\0"),
                grade: loc("grade\0"),
                picture: loc("picture\0"),
                blurred: loc("blurred\0"),
                person: loc("person\0"),
                blur: loc("blur\0"),
            });
        }
        self.layer.as_ref().ok_or_else(|| err("no layer program"))
    }

    fn blur_programs(&mut self) -> Result<BlurPrograms, GlError> {
        if let Some(b) = self.blur {
            return Ok(b);
        }
        let prep = self.program(QUAD_VS, &with_person_edge(BLUR_PREP_FS), "blur")?;
        let pass = match self.program(QUAD_VS, BLUR_PASS_FS, "blur") {
            Ok(p) => p,
            Err(e) => {
                // SAFETY: the context is current; the program is ours and used nowhere.
                unsafe { (self.gl.DeleteProgram)(prep) };
                return Err(e);
            }
        };
        let mut vao = 0;
        // SAFETY: the context is current; one name is written.
        unsafe { (self.gl.GenVertexArrays)(1, &mut vao) };
        let b = BlurPrograms {
            vao,
            prep,
            prep_tex: self.uniform(prep, "tex\0"),
            prep_person: self.uniform(prep, "person\0"),
            prep_src: self.uniform(prep, "src\0"),
            prep_texel: self.uniform(prep, "texel\0"),
            prep_taps: self.uniform(prep, "taps\0"),
            prep_has_person: self.uniform(prep, "has_person\0"),
            pass,
            pass_tex: self.uniform(pass, "tex\0"),
            pass_dir: self.uniform(pass, "dir\0"),
            pass_sigma: self.uniform(pass, "sigma\0"),
            pass_radius: self.uniform(pass, "radius\0"),
        };
        self.blur = Some(b);
        Ok(b)
    }

    /// The blur targets of this size (made the first time; past [`BLUR_TARGETS`] sizes, the oldest goes).
    fn blur_target(&mut self, width: u32, height: u32) -> Result<BlurTarget, GlError> {
        if let Some(t) = self.blur_targets.iter().find(|t| t.width == width && t.height == height) {
            return Ok(*t);
        }
        if self.blur_targets.len() >= BLUR_TARGETS {
            let old = self.blur_targets.remove(0);
            self.free_blur_target(old);
        }
        let (a, b) = (self.half_float_texture(width, height), self.half_float_texture(width, height));
        let (mut fa, mut fb) = (0, 0);
        // SAFETY: the context is current; each call writes one name; the framebuffers and textures are ours.
        let complete = unsafe {
            let gl = &self.gl;
            (gl.GenFramebuffers)(1, &mut fa);
            (gl.GenFramebuffers)(1, &mut fb);
            let mut all = true;
            for (f, t) in [(fa, a), (fb, b)] {
                (gl.BindFramebuffer)(GL_FRAMEBUFFER, f);
                (gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, t, 0);
                all &= (gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            }
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
            all
        };
        let t = BlurTarget { width, height, a, b, fa, fb };
        if !complete {
            self.free_blur_target(t);
            return Err(err("incomplete framebuffer"));
        }
        self.blur_targets.push(t);
        Ok(t)
    }

    fn free_blur_target(&self, t: BlurTarget) {
        self.delete_texture(t.a);
        self.delete_texture(t.b);
        // SAFETY: the context is current; the framebuffers are ours, deleted once.
        unsafe {
            (self.gl.DeleteFramebuffers)(1, &t.fa);
            (self.gl.DeleteFramebuffers)(1, &t.fb);
        }
    }

    /// A new RGBA texture of 16-bit floats (the blur's: its colours are premultiplied by small weights at the person's
    /// edge, where 8 bits would band).
    fn half_float_texture(&self, width: u32, height: u32) -> GLuint {
        let mut tex = 0;
        // SAFETY: the context is current; one name is written and the texture is ours.
        unsafe {
            (self.gl.GenTextures)(1, &mut tex);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.TexStorage2D)(GL_TEXTURE_2D, 1, GL_RGBA16F, width as GLsizei, height as GLsizei);
            self.edges_and_filter(GL_LINEAR);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        tex
    }

    /// The bound texture is sampled with `filter` and its edges are its own (not the far edge's, wrapped round).
    ///
    /// # Safety
    /// The context is current and a texture is bound to `GL_TEXTURE_2D`.
    unsafe fn edges_and_filter(&self, filter: GLint) {
        // SAFETY: as the caller guarantees.
        unsafe {
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        }
    }

    /// Makes `tex` (`w` × `h`) the target of the next draws.
    fn target(&self, tex: GLuint, w: u32, h: u32) -> Result<(), GlError> {
        // SAFETY: the context is current; the texture and framebuffer are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
            if (gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
                return Err(err("incomplete framebuffer"));
            }
            (gl.Viewport)(0, 0, w as GLsizei, h as GLsizei);
        }
        Ok(())
    }

    /// The part `s` (texture coordinates) of `src` (`src_w` × `src_h`) with its background blurred `strength` (0…1),
    /// at a fraction of its size, weighted by how much each pixel is background (`person`: the whole frame's mask;
    /// none: all of it is): the texture holding it (one of the reused targets, good until the next blur).
    fn blur_background(
        &mut self,
        src: GLuint,
        src_w: u32,
        src_h: u32,
        s: [f32; 4],
        person: Option<GLuint>,
        strength: f32,
    ) -> Result<GLuint, GlError> {
        let b = self.blur_programs()?;
        let (rw, rh) = (((s[2] - s[0]) * src_w as f32).round().max(1.0) as u32, ((s[3] - s[1]) * src_h as f32).round().max(1.0) as u32);
        let (tw, th, d) = blur_size(rw, rh);
        let (sigma, radius) = blur_gaussian(strength, rh, d);
        let t = self.blur_target(tw, th)?;
        // SAFETY: the context is current; the programs, textures, framebuffers and vertex array are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, t.fa);
            (gl.Viewport)(0, 0, tw as GLsizei, th as GLsizei);
            (gl.BindVertexArray)(b.vao);
            (gl.UseProgram)(b.prep);
            (gl.Uniform1i)(b.prep_tex, 0);
            (gl.Uniform1i)(b.prep_person, 2);
            (gl.Uniform4f)(b.prep_src, s[0], s[1], s[2], s[3]);
            (gl.Uniform2f)(b.prep_texel, 1.0 / src_w.max(1) as f32, 1.0 / src_h.max(1) as f32);
            (gl.Uniform1i)(b.prep_taps, (d / 2).max(1) as GLint);
            (gl.Uniform1f)(b.prep_has_person, if person.is_some() { 1.0 } else { 0.0 });
            (gl.ActiveTexture)(GL_TEXTURE0 + 2);
            (gl.BindTexture)(GL_TEXTURE_2D, person.unwrap_or(0));
            (gl.ActiveTexture)(GL_TEXTURE0);
            (gl.BindTexture)(GL_TEXTURE_2D, src);
            (gl.DrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            (gl.UseProgram)(b.pass);
            (gl.Uniform1i)(b.pass_tex, 0);
            (gl.Uniform1f)(b.pass_sigma, sigma);
            (gl.Uniform1i)(b.pass_radius, radius);
        }
        // across, into b; then down, back into a
        for (from, to, dir) in [(t.a, t.fb, [1.0 / tw as f32, 0.0]), (t.b, t.fa, [0.0, 1.0 / th as f32])] {
            // SAFETY: as above.
            unsafe {
                (self.gl.BindFramebuffer)(GL_FRAMEBUFFER, to);
                (self.gl.Uniform2f)(b.pass_dir, dir[0], dir[1]);
                (self.gl.BindTexture)(GL_TEXTURE_2D, from);
                (self.gl.DrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            }
        }
        // SAFETY: as above.
        unsafe {
            let gl = &self.gl;
            (gl.BindTexture)(GL_TEXTURE_2D, 0);
            (gl.ActiveTexture)(GL_TEXTURE0 + 2);
            (gl.BindTexture)(GL_TEXTURE_2D, 0);
            (gl.ActiveTexture)(GL_TEXTURE0);
            (gl.UseProgram)(0);
            (gl.BindVertexArray)(0);
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
        }
        Ok(t.a)
    }

    /// Fills `dst` (a `dst_w` × `dst_h` texture) with one colour (the canvas's background).
    pub fn clear(&self, dst: GLuint, dst_w: u32, dst_h: u32, rgba: [f32; 4]) -> Result<(), GlError> {
        // SAFETY: the context is current; the texture and framebuffer are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst, 0);
            if (gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
                return Err(err("incomplete framebuffer"));
            }
            (gl.Viewport)(0, 0, dst_w as GLsizei, dst_h as GLsizei);
            (gl.ClearColor)(rgba[0], rgba[1], rgba[2], rgba[3]);
            (gl.Clear)(GL_COLOR_BUFFER_BIT);
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
        }
        Ok(())
    }

    /// Draws `src` (a `src_w` × `src_h` texture), or its `crop` rectangle, into the `place` rectangle of `dst` (a
    /// `dst_w` × `dst_h` canvas), stretched to it, with `opacity` (0…1) and `effects` over what is there. One draw; a
    /// trim that leaves nothing of this frame draws nothing. A background blur here has no person mask: the whole
    /// layer is blurred ([`GlContext::draw_layer_with_person`] takes one).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_layer(
        &mut self,
        src: GLuint,
        src_w: u32,
        src_h: u32,
        crop: Option<Rect>,
        dst: GLuint,
        dst_w: u32,
        dst_h: u32,
        place: impl Into<cast_core::Place>,
        opacity: f32,
        effects: &LayerEffects,
    ) -> Result<(), GlError> {
        self.draw_layer_with_person(src, src_w, src_h, crop, dst, dst_w, dst_h, place, opacity, effects, None)
    }

    /// [`GlContext::draw_layer`], with `person` the frame's person mask for the background blur: a one-channel texture
    /// over the whole frame (any size, scaled up smoothly; see [`GlContext::create_mask_texture`]), 0 background, 1 the
    /// person. Where it is the person, the layer stays sharp; elsewhere it shows the blur of the background alone. The
    /// blur is a few passes before the draw, at a fraction of the part shown.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_layer_with_person(
        &mut self,
        src: GLuint,
        src_w: u32,
        src_h: u32,
        crop: Option<Rect>,
        dst: GLuint,
        dst_w: u32,
        dst_h: u32,
        place: impl Into<cast_core::Place>,
        opacity: f32,
        effects: &LayerEffects,
        person: Option<GLuint>,
    ) -> Result<(), GlError> {
        let Some(s) = layer_src(src_w, src_h, crop, effects.trim) else { return Ok(()) };
        // (a place may stick out of any side of the canvas: the draw is cut there, nothing wraps)
        let place = place.into();
        let d = [place.x as f32, place.y as f32, place.right() as f32, place.bottom() as f32];
        let (cos, sin) = turn(effects.rotation_deg);
        let (mask, dir) = mask_uniforms(effects.mask, effects.rotation_deg);
        let key = key_uniform(effects.chroma_key);
        let grade = grade_uniform(effects.temperature, effects.contrast);
        let blurred = match effects.background_blur.filter(|b| *b > 0.0) {
            Some(strength) => Some(self.blur_background(src, src_w, src_h, s, person, strength)?),
            None => None,
        };
        let p = *self.layer_program()?;
        self.target(dst, dst_w, dst_h)?;
        // SAFETY: the context is current; the textures, framebuffer, program and vertex array are ours.
        unsafe {
            let gl = &self.gl;
            (gl.UseProgram)(p.program);
            (gl.Uniform4f)(p.dst, d[0], d[1], d[2], d[3]);
            (gl.Uniform2f)(p.canvas, dst_w as f32, dst_h as f32);
            (gl.Uniform2f)(p.rot, cos, sin);
            (gl.Uniform4f)(p.src, s[0], s[1], s[2], s[3]);
            (gl.Uniform1f)(p.alpha, opacity.clamp(0.0, 1.0));
            (gl.Uniform4f)(p.mask, mask[0], mask[1], mask[2], mask[3]);
            (gl.Uniform2f)(p.mask_dir, dir[0], dir[1]);
            (gl.Uniform4f)(p.key, key[0], key[1], key[2], key[3]);
            (gl.Uniform3f)(p.grade, grade[0], grade[1], grade[2]);
            (gl.Uniform1f)(p.picture, if effects.picture_alpha { 1.0 } else { 0.0 });
            (gl.Uniform2f)(p.blur, if blurred.is_some() { 1.0 } else { 0.0 }, if person.is_some() { 1.0 } else { 0.0 });
            (gl.Uniform1i)(p.tex, 0);
            (gl.Uniform1i)(p.blurred, 1);
            (gl.Uniform1i)(p.person, 2);
            if let Some(b) = blurred {
                (gl.ActiveTexture)(GL_TEXTURE0 + 1);
                (gl.BindTexture)(GL_TEXTURE_2D, b);
                (gl.ActiveTexture)(GL_TEXTURE0 + 2);
                (gl.BindTexture)(GL_TEXTURE_2D, person.unwrap_or(0));
            }
            (gl.ActiveTexture)(GL_TEXTURE0);
            (gl.BindTexture)(GL_TEXTURE_2D, src);
            (gl.Enable)(GL_BLEND);
            (gl.BlendFuncSeparate)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            (gl.BindVertexArray)(p.vao);
            (gl.DrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            (gl.BindVertexArray)(0);
            (gl.Disable)(GL_BLEND);
            (gl.BindTexture)(GL_TEXTURE_2D, 0);
            if blurred.is_some() {
                for unit in [1, 2] {
                    (gl.ActiveTexture)(GL_TEXTURE0 + unit);
                    (gl.BindTexture)(GL_TEXTURE_2D, 0);
                }
                (gl.ActiveTexture)(GL_TEXTURE0);
            }
            (gl.UseProgram)(0);
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
            let e = (gl.GetError)();
            if e != 0 {
                return Err(err(format!("GL error {e:#x}")));
            }
        }
        Ok(())
    }

    /// The DMA-BUF modifiers this GPU imports for `fourcc` (and can render from, not external-only).
    pub fn dmabuf_modifiers(&self, fourcc: u32) -> Vec<u64> {
        let Some(query) = self.egl.query_dmabuf_modifiers else { return vec![modifier::LINEAR] };
        let mut n = 0;
        // SAFETY: first call asks only for the count.
        if unsafe { query(self.display, fourcc as EGLint, 0, ptr::null_mut(), ptr::null_mut(), &mut n) } == 0 || n <= 0 {
            return vec![];
        }
        let mut mods = vec![0u64; n as usize];
        let mut external = vec![0u32; n as usize];
        // SAFETY: both arrays have room for n entries.
        unsafe { query(self.display, fourcc as EGLint, n, mods.as_mut_ptr(), external.as_mut_ptr(), &mut n) };
        mods.iter().zip(&external).take(n.max(0) as usize).filter(|(_, ext)| **ext == 0).map(|(m, _)| *m).collect()
    }

    /// A new RGBA8 texture of this size (for the encoder's input).
    pub fn create_texture(&self, width: u32, height: u32) -> GLuint {
        let mut tex = 0;
        // SAFETY: the context is current on this thread (all GlContext methods require it).
        unsafe {
            (self.gl.GenTextures)(1, &mut tex);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.TexStorage2D)(GL_TEXTURE_2D, 1, GL_RGBA8, width as GLsizei, height as GLsizei);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            // a stretched layer's edge is its own, not the far edge's wrapped round (a picture's transparent side would
            // take the colour of its other side)
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        tex
    }

    /// A new texture holding a `width` × `height` picture: `rgba` rows top to bottom, its alpha premultiplied (drawn with
    /// [`LayerEffects::picture_alpha`]). Uploaded once; the driver copies it to the GPU.
    pub fn picture_texture(&self, width: u32, height: u32, rgba: &[u8]) -> Result<GLuint, GlError> {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return Err(err("a picture's pixels do not match its size"));
        }
        let tex = self.create_texture(width, height);
        // SAFETY: the context is current; rgba holds width × height × 4 bytes (checked above), read as tight rows.
        let e = unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 4);
            (self.gl.PixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
            (self.gl.TexSubImage2D)(GL_TEXTURE_2D, 0, 0, 0, width as GLsizei, height as GLsizei, GL_RGBA, GL_UNSIGNED_BYTE, rgba.as_ptr().cast());
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
            (self.gl.GetError)()
        };
        if e != 0 {
            self.delete_texture(tex);
            return Err(err(format!("GL error {e:#x}")));
        }
        Ok(tex)
    }

    /// Writes a new `width` × `height` picture (as [`GlContext::picture_texture`] takes it) into a picture texture of
    /// that size: a picture that changed reuses its texture. The driver copies it before this returns.
    pub fn upload_picture(&self, tex: GLuint, width: u32, height: u32, rgba: &[u8]) -> Result<(), GlError> {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return Err(err("a picture's pixels do not match its size"));
        }
        // SAFETY: the context is current; rgba holds width × height × 4 bytes (checked above), read as tight rows into a
        // texture of that size (the caller's).
        let e = unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 4);
            (self.gl.PixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
            (self.gl.TexSubImage2D)(GL_TEXTURE_2D, 0, 0, 0, width as GLsizei, height as GLsizei, GL_RGBA, GL_UNSIGNED_BYTE, rgba.as_ptr().cast());
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
            (self.gl.GetError)()
        };
        if e != 0 {
            return Err(err(format!("GL error {e:#x}")));
        }
        Ok(())
    }

    pub fn delete_texture(&self, tex: GLuint) {
        // SAFETY: the context is current; tex is one of ours.
        unsafe { (self.gl.DeleteTextures)(1, &tex) };
    }

    /// A new one-channel texture of this size (a person mask, all background until [`GlContext::upload_mask`]),
    /// scaled up smoothly when drawn, its edges its own.
    pub fn create_mask_texture(&self, width: u32, height: u32) -> GLuint {
        let mut tex = 0;
        // SAFETY: the context is current; one name is written and the texture is ours.
        unsafe {
            (self.gl.GenTextures)(1, &mut tex);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.TexStorage2D)(GL_TEXTURE_2D, 1, GL_R8, width as GLsizei, height as GLsizei);
            self.edges_and_filter(GL_LINEAR);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        tex
    }

    /// Writes a `width` × `height` mask (one byte a pixel, rows top to bottom, no padding) into a mask texture of that
    /// size. The driver copies it before this returns.
    pub fn upload_mask(&self, tex: GLuint, width: u32, height: u32, mask: &[u8]) -> Result<(), GlError> {
        if mask.len() != width as usize * height as usize {
            return Err(err("a mask's bytes do not match its size"));
        }
        // SAFETY: the context is current; mask holds width × height bytes (checked above), read as tight rows.
        let e = unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 1);
            (self.gl.PixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
            (self.gl.TexSubImage2D)(GL_TEXTURE_2D, 0, 0, 0, width as GLsizei, height as GLsizei, GL_RED, GL_UNSIGNED_BYTE, mask.as_ptr().cast());
            (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 4);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
            (self.gl.GetError)()
        };
        if e != 0 {
            return Err(err(format!("GL error {e:#x}")));
        }
        Ok(())
    }

    /// Starts shrinking `src` (`src_w` × `src_h`) to `to_w` × `to_h` (halvings, each a box filter, then the last step
    /// to the size; stretched, not letterboxed) and reading it back, without waiting for the GPU: [`GlContext::shrink_take`]
    /// gets the pixels. One at a time (refused while one is under way). The textures and the buffer are made for a
    /// size once, then reused.
    pub fn shrink_start(&mut self, src: GLuint, src_w: u32, src_h: u32, to_w: u32, to_h: u32) -> Result<(), GlError> {
        if src_w == 0 || src_h == 0 || to_w == 0 || to_h == 0 {
            return Err(err("an empty picture cannot be shrunk"));
        }
        if self.shrink.as_ref().is_some_and(|s| s.pending.is_some()) {
            return Err(err("a read back is under way"));
        }
        if self.shrink.as_ref().is_none_or(|s| s.from != (src_w, src_h) || s.to != (to_w, to_h)) {
            self.free_shrink();
            let mut levels = Vec::new();
            let (mut w, mut h) = (src_w, src_h);
            while (w, h) != (to_w, to_h) {
                (w, h) = (if w > 2 * to_w { w / 2 } else { to_w }, if h > 2 * to_h { h / 2 } else { to_h });
                levels.push((self.create_texture(w, h), w, h));
            }
            if levels.is_empty() {
                // already the size: copied once, so the frame's own texture is free again at once
                levels.push((self.create_texture(to_w, to_h), to_w, to_h));
            }
            let mut pbo = 0;
            // SAFETY: the context is current; one name is written and the buffer, sized for the read back, is ours.
            unsafe {
                (self.gl.GenBuffers)(1, &mut pbo);
                (self.gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, pbo);
                (self.gl.BufferData)(GL_PIXEL_PACK_BUFFER, (to_w as usize * to_h as usize * 4) as isize, ptr::null(), GL_STREAM_READ);
                (self.gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, 0);
            }
            self.shrink = Some(Shrink { from: (src_w, src_h), to: (to_w, to_h), levels, pbo, pending: None });
        }
        let Some(sh) = self.shrink.as_ref() else { return Err(err("no shrink")) };
        let (mut from, mut fw, mut fh) = (src, src_w, src_h);
        for &(t, w, h) in &sh.levels {
            self.stretch(from, fw, fh, t, w, h)?;
            (from, fw, fh) = (t, w, h);
        }
        let pbo = sh.pbo;
        // SAFETY: the context is current; the texture, framebuffer and buffer are ours; ReadPixels writes into the
        // buffer (offset 0, which holds to_w × to_h × 4 bytes), not into memory of ours.
        let fence = unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (gl.FramebufferTexture2D)(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, from, 0);
            (gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, pbo);
            (gl.PixelStorei)(GL_PACK_ALIGNMENT, 4);
            (gl.PixelStorei)(GL_PACK_ROW_LENGTH, 0);
            (gl.ReadPixels)(0, 0, to_w as GLsizei, to_h as GLsizei, GL_RGBA, GL_UNSIGNED_BYTE, ptr::null_mut());
            (gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, 0);
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            let f = (gl.FenceSync)(GL_SYNC_GPU_COMMANDS_COMPLETE, 0);
            (gl.Flush)();
            let e = (gl.GetError)();
            if e != 0 {
                (gl.DeleteSync)(f);
                return Err(err(format!("GL error {e:#x}")));
            }
            f
        };
        if let Some(sh) = self.shrink.as_mut() {
            sh.pending = Some(fence);
        }
        Ok(())
    }

    /// Whether a read back of [`GlContext::shrink_start`] is under way.
    pub fn shrink_pending(&self) -> bool {
        self.shrink.as_ref().is_some_and(|s| s.pending.is_some())
    }

    /// The pixels of the read back under way, once the GPU wrote them (waiting at most `wait_ns`): RGBA rows, top to
    /// bottom, `to_w × 4` bytes each, copied into `out` (None: let go). True when done (copied, or let go).
    pub fn shrink_take(&mut self, wait_ns: u64, out: Option<&mut [u8]>) -> Result<bool, GlError> {
        let Some(sh) = self.shrink.as_mut() else { return Ok(false) };
        let Some(fence) = sh.pending else { return Ok(false) };
        let len = sh.to.0 as usize * sh.to.1 as usize * 4;
        if out.as_ref().is_some_and(|o| o.len() != len) {
            return Err(err("the read back's room does not match its size"));
        }
        let flags = if wait_ns > 0 { GL_SYNC_FLUSH_COMMANDS_BIT } else { 0 };
        // SAFETY: the context is current; the fence is ours and live.
        let r = unsafe { (self.gl.ClientWaitSync)(fence, flags, wait_ns) };
        if r != GL_ALREADY_SIGNALED && r != GL_CONDITION_SATISFIED {
            return Ok(false);
        }
        sh.pending = None;
        let pbo = sh.pbo;
        // SAFETY: the context is current; the fence is deleted once (taken out above); the buffer is ours and holds
        // `len` bytes, mapped for reading only while copied, then unmapped.
        unsafe {
            (self.gl.DeleteSync)(fence);
            if let Some(out) = out {
                (self.gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, pbo);
                let p = (self.gl.MapBufferRange)(GL_PIXEL_PACK_BUFFER, 0, len as isize, GL_MAP_READ_BIT);
                if !p.is_null() {
                    out.copy_from_slice(std::slice::from_raw_parts(p.cast::<u8>(), len));
                    (self.gl.UnmapBuffer)(GL_PIXEL_PACK_BUFFER);
                }
                (self.gl.BindBuffer)(GL_PIXEL_PACK_BUFFER, 0);
                if p.is_null() {
                    return Err(err("the read back could not be mapped"));
                }
            }
        }
        Ok(true)
    }

    /// Lets go of the shrink's textures, buffer and fence.
    fn free_shrink(&mut self) {
        let Some(sh) = self.shrink.take() else { return };
        for (t, _, _) in &sh.levels {
            self.delete_texture(*t);
        }
        // SAFETY: the context is current; the buffer and the fence are ours, deleted once.
        unsafe {
            (self.gl.DeleteBuffers)(1, &sh.pbo);
            if let Some(f) = sh.pending {
                (self.gl.DeleteSync)(f);
            }
        }
    }

    /// Copies `src` (`src_w` × `src_h`) stretched over the whole of `dst` (`dst_w` × `dst_h`), filtered.
    fn stretch(&self, src: GLuint, src_w: u32, src_h: u32, dst: GLuint, dst_w: u32, dst_h: u32) -> Result<(), GlError> {
        // SAFETY: the context is current; textures and framebuffers are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (gl.FramebufferTexture2D)(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, src, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst, 0);
            let complete = (gl.CheckFramebufferStatus)(GL_READ_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE
                && (gl.CheckFramebufferStatus)(GL_DRAW_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE;
            if complete {
                (gl.BlitFramebuffer)(
                    0,
                    0,
                    src_w as GLint,
                    src_h as GLint,
                    0,
                    0,
                    dst_w as GLint,
                    dst_h as GLint,
                    GL_COLOR_BUFFER_BIT,
                    GL_LINEAR as GLenum,
                );
            }
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            if !complete {
                return Err(err("incomplete framebuffer"));
            }
        }
        Ok(())
    }

    /// The texture of a DMA-BUF frame (imported on first sight, then reused while the buffer cycles back).
    fn import(&mut self, f: &DmaBufFrame) -> Result<GLuint, GlError> {
        let plane0 = f.planes.first().ok_or_else(|| err("DMA-BUF without planes"))?;
        let ino = inode(plane0.fd);
        if let Some(i) = self
            .imports
            .iter()
            .find(|i| i.fd == plane0.fd && i.inode == ino && i.width == f.width && i.height == f.height && i.modifier == f.modifier)
        {
            return Ok(i.texture);
        }
        let mut attrs: Vec<EGLint> = vec![
            EGL_WIDTH,
            f.width as EGLint,
            EGL_HEIGHT,
            f.height as EGLint,
            EGL_LINUX_DRM_FOURCC_EXT,
            f.fourcc as EGLint,
            EGL_IMAGE_PRESERVED_KHR,
            1,
        ];
        for (p, names) in f.planes.iter().zip(EGL_PLANE_ATTRIBS) {
            attrs.extend_from_slice(&[names[0], p.fd, names[1], p.offset as EGLint, names[2], p.stride as EGLint]);
            if f.modifier != modifier::INVALID {
                attrs.extend_from_slice(&[names[3], (f.modifier & 0xffff_ffff) as u32 as EGLint, names[4], (f.modifier >> 32) as u32 as EGLint]);
            }
        }
        attrs.push(EGL_NONE);
        // SAFETY: the attribute list is NONE-terminated; the fds stay open during the call (the capture owns them).
        let image = unsafe { (self.egl.create_image)(self.display, ptr::null_mut(), EGL_LINUX_DMA_BUF_EXT, ptr::null_mut(), attrs.as_ptr()) };
        if image.is_null() {
            // SAFETY: plain error query.
            return Err(err(format!("eglCreateImage(DMA-BUF): {:#x}", unsafe { (self.egl.get_error)() })));
        }
        let mut tex = 0;
        // SAFETY: the context is current; the image is valid.
        unsafe {
            (self.gl.GenTextures)(1, &mut tex);
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.EGLImageTargetTexture2DOES)(GL_TEXTURE_2D, image);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl.TexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        // PipeWire keeps a small pool; past it, forget the oldest (a renegotiation made new buffers)
        if self.imports.len() >= 16 {
            let old = self.imports.remove(0);
            self.drop_import(old);
        }
        self.imports.push(Import { fd: plane0.fd, inode: ino, width: f.width, height: f.height, modifier: f.modifier, image, texture: tex });
        Ok(tex)
    }

    fn drop_import(&self, i: Import) {
        // SAFETY: the context is current; texture and image are ours.
        unsafe {
            (self.gl.DeleteTextures)(1, &i.texture);
            (self.egl.destroy_image)(self.display, i.image);
        }
    }

    /// Forgets every imported buffer (the capture renegotiated: the old fds are gone).
    pub fn forget_imports(&mut self) {
        for i in std::mem::take(&mut self.imports) {
            self.drop_import(i);
        }
    }

    /// Uploads a shared-memory BGRx/BGRA frame into the upload texture (the driver copies it to the GPU).
    fn upload(&mut self, data: &[u8], width: u32, height: u32, stride: u32, fourcc_code: u32) -> Result<GLuint, GlError> {
        if self.upload.is_none_or(|(_, w, h)| w != width || h != height) {
            if let Some((t, _, _)) = self.upload.take() {
                self.delete_texture(t);
            }
            self.upload = Some((self.create_texture(width, height), width, height));
        }
        let (tex, _, _) = self.upload.unwrap_or_default();
        if (stride as usize) * (height as usize) > data.len() || stride < width * 4 {
            return Err(err("short shared-memory frame"));
        }
        let format = match fourcc_code {
            fourcc::XRGB8888 | fourcc::ARGB8888 => GL_BGRA,
            fourcc::XBGR8888 | fourcc::ABGR8888 => GL_RGBA,
            _ => return Err(err("unsupported pixel format")),
        };
        // SAFETY: the context is current; data holds stride × height bytes (checked above), read with that row length.
        unsafe {
            (self.gl.BindTexture)(GL_TEXTURE_2D, tex);
            (self.gl.PixelStorei)(GL_UNPACK_ALIGNMENT, 4);
            (self.gl.PixelStorei)(GL_UNPACK_ROW_LENGTH, (stride / 4) as GLint);
            (self.gl.TexSubImage2D)(GL_TEXTURE_2D, 0, 0, 0, width as GLsizei, height as GLsizei, format, GL_UNSIGNED_BYTE, data.as_ptr().cast());
            (self.gl.PixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        Ok(tex)
    }

    /// The GL texture of a frame: a DMA-BUF imported in place, or shared memory uploaded.
    pub fn frame_texture(&mut self, frame: &cast_core::VideoFrame) -> Result<(GLuint, u32, u32), GlError> {
        match frame {
            cast_core::VideoFrame::DmaBuf(f) => Ok((self.import(f)?, f.width, f.height)),
            cast_core::VideoFrame::Shm(f) => Ok((self.upload(f.data, f.width, f.height, f.stride, f.fourcc)?, f.width, f.height)),
            // already a texture of this share group (a scene's canvas)
            cast_core::VideoFrame::Texture(f) => Ok((f.id, f.width, f.height)),
        }
    }

    /// Copies `src` (a `src_w` × `src_h` texture), or its `crop` rectangle, scaled into `dst` (`dst_w` × `dst_h`), on
    /// the GPU. GL's origin is bottom-left and the frames' is top-left: both are textures read and written the same
    /// way, so the image is not flipped. A crop with nothing of it on the frame is an error: nothing is copied (never
    /// the whole frame instead of the area the person approved).
    pub fn blit(&self, src: GLuint, src_w: u32, src_h: u32, crop: Option<Rect>, dst: GLuint, dst_w: u32, dst_h: u32) -> Result<(), GlError> {
        let r = match crop {
            Some(c) => c.clipped(src_w, src_h).ok_or_else(|| err("the area is not on the frame"))?,
            None => Rect { x: 0, y: 0, width: src_w, height: src_h },
        };
        // keep the aspect ratio: letterbox inside the destination (a window that changed size)
        let scale = (dst_w as f64 / r.width as f64).min(dst_h as f64 / r.height as f64);
        let (w, h) = ((r.width as f64 * scale).round() as i32, (r.height as f64 * scale).round() as i32);
        let (x0, y0) = ((dst_w as i32 - w) / 2, (dst_h as i32 - h) / 2);
        // SAFETY: the context is current; textures and framebuffers are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (gl.FramebufferTexture2D)(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, src, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst, 0);
            if (gl.CheckFramebufferStatus)(GL_READ_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
                || (gl.CheckFramebufferStatus)(GL_DRAW_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
            {
                return Err(err("incomplete framebuffer"));
            }
            let (sx0, sy0, sx1, sy1) = (r.x as i32, r.y as i32, (r.x + r.width) as i32, (r.y + r.height) as i32);
            let filter = if w == r.width as i32 && h == r.height as i32 { 0x2600 } else { GL_LINEAR as GLenum };
            (gl.BlitFramebuffer)(sx0, sy0, sx1, sy1, x0, y0, x0 + w, y0 + h, GL_COLOR_BUFFER_BIT, filter);
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            let e = (gl.GetError)();
            if e != 0 {
                return Err(err(format!("GL error {e:#x}")));
            }
        }
        Ok(())
    }

    /// Copies the whole of `src` (`src_w` × `src_h`) into the part `at` of `dst`, scaled to it (a scene's format into
    /// its part of the live picture's frame); the rest of `dst` is left as it is.
    pub fn blit_to(&self, src: GLuint, src_w: u32, src_h: u32, dst: GLuint, at: Rect) -> Result<(), GlError> {
        // SAFETY: the context is current; textures and framebuffers are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (gl.FramebufferTexture2D)(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, src, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_DRAW_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst, 0);
            if (gl.CheckFramebufferStatus)(GL_READ_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
                || (gl.CheckFramebufferStatus)(GL_DRAW_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE
            {
                return Err(err("incomplete framebuffer"));
            }
            let (x0, y0, x1, y1) = (at.x as i32, at.y as i32, (at.x + at.width) as i32, (at.y + at.height) as i32);
            (gl.BlitFramebuffer)(0, 0, src_w as i32, src_h as i32, x0, y0, x1, y1, GL_COLOR_BUFFER_BIT, GL_LINEAR as GLenum);
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
            (gl.BindFramebuffer)(GL_DRAW_FRAMEBUFFER, 0);
            let e = (gl.GetError)();
            if e != 0 {
                return Err(err(format!("GL error {e:#x}")));
            }
        }
        Ok(())
    }

    /// Reads a texture back to memory as BGRA rows of `width * 4` bytes (for the software encoder).
    pub fn read_bgra(&self, tex: GLuint, width: u32, height: u32, out: &mut Vec<u8>) {
        out.resize(width as usize * height as usize * 4, 0);
        // SAFETY: the context is current; out has room for width × height × 4 bytes.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (gl.FramebufferTexture2D)(GL_READ_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
            (gl.PixelStorei)(GL_PACK_ALIGNMENT, 4);
            (gl.PixelStorei)(GL_PACK_ROW_LENGTH, 0);
            (gl.ReadPixels)(0, 0, width as GLsizei, height as GLsizei, GL_BGRA, GL_UNSIGNED_BYTE, out.as_mut_ptr().cast());
            (gl.BindFramebuffer)(GL_READ_FRAMEBUFFER, 0);
        }
    }

    /// Submits the queued GL work (the encoder reads the result through its own interop, which waits for it).
    pub fn flush(&self) {
        // SAFETY: the context is current.
        unsafe { (self.gl.Flush)() };
    }

    pub fn finish(&self) {
        // SAFETY: the context is current.
        unsafe { (self.gl.Finish)() };
    }
}

/// How many root contexts use each EGL display. The driver gives every root on the same GPU the very same display,
/// and ending it (`eglTerminate`) ends it for all of them: stopping the preview would break the recording's context.
/// So a display is started once and ended only by its last user; the lock spans the EGL call, so a display is never
/// ended between another root's start and its count.
static DISPLAY_USERS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

fn display_users() -> std::sync::MutexGuard<'static, Vec<(usize, usize)>> {
    DISPLAY_USERS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts `display` (or counts one more user of an already started one).
fn start_display(egl: &Egl, display: EGLDisplay) -> Result<(), GlError> {
    let mut users = display_users();
    if let Some((_, n)) = users.iter_mut().find(|(d, _)| *d == display as usize) {
        *n += 1;
        return Ok(());
    }
    // SAFETY: display is valid; version pointers may be null.
    if unsafe { (egl.initialize)(display, ptr::null_mut(), ptr::null_mut()) } == 0 {
        // SAFETY: eglGetError has no preconditions.
        let e = unsafe { (egl.get_error)() };
        return Err(err(format!("eglInitialize: {e:#x}")));
    }
    users.push((display as usize, 1));
    Ok(())
}

/// One user of `display` is done with it: the last one ends it.
fn end_display(egl: &Egl, display: EGLDisplay) {
    let mut users = display_users();
    let Some(i) = users.iter().position(|(d, _)| *d == display as usize) else { return };
    users[i].1 -= 1;
    if users[i].1 == 0 {
        users.swap_remove(i);
        // SAFETY: the display was started by start_display and no root context uses it any more.
        unsafe { (egl.terminate)(display) };
    }
}

impl Drop for GlContext {
    fn drop(&mut self) {
        self.forget_imports();
        if let Some((t, _, _)) = self.upload.take() {
            self.delete_texture(t);
        }
        if let Some(l) = self.layer.take() {
            // SAFETY: the context is current; the program and vertex array are ours.
            unsafe {
                (self.gl.DeleteProgram)(l.program);
                (self.gl.DeleteVertexArrays)(1, &l.vao);
            }
        }
        if let Some(b) = self.blur.take() {
            // SAFETY: the context is current; the programs and vertex array are ours.
            unsafe {
                (self.gl.DeleteProgram)(b.prep);
                (self.gl.DeleteProgram)(b.pass);
                (self.gl.DeleteVertexArrays)(1, &b.vao);
            }
        }
        for t in std::mem::take(&mut self.blur_targets) {
            self.free_blur_target(t);
        }
        self.free_shrink();
        let _gpu = cast_core::fork::gpu_starting();
        // SAFETY: the framebuffers are this handle's own, in its context, current on this thread.
        unsafe {
            (self.gl.DeleteFramebuffers)(1, &self.read_fbo);
            (self.gl.DeleteFramebuffers)(1, &self.draw_fbo);
        }
        // an alias leaves the context (and its display) to its owner, which is still using it
        if self.alias {
            return;
        }
        // SAFETY: the handles are ours and current on this thread; nothing uses them after this. A shared context
        // leaves the display to its root (ending it would end the root's context too).
        unsafe {
            (self.egl.make_current)(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            (self.egl.destroy_context)(self.display, self.context);
        }
        if self.owns_display {
            end_display(&self.egl, self.display);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn a_layer_shows_its_crop_then_its_trim() {
        // a 640 × 360 source's left half
        assert_eq!(layer_src(640, 360, Some(rect(0, 0, 320, 360)), [0; 4]), Some([0.0, 0.0, 0.5, 1.0]));
        // no crop: the whole source; a crop past the edge is clipped
        assert_eq!(layer_src(200, 100, None, [0; 4]), Some([0.0, 0.0, 1.0, 1.0]));
        assert_eq!(layer_src(200, 100, Some(rect(100, 50, 500, 500)), [0; 4]), Some([0.5, 0.5, 1.0, 1.0]));
        // a crop with nothing of it on the frame (empty, past the edge) shows nothing, never the whole frame
        for off in [rect(0, 0, 0, 0), rect(0, 0, 1, 1), rect(5000, 0, 100, 100), rect(0, 100, 50, 50), rect(200, 100, 10, 10)] {
            assert_eq!(layer_src(200, 100, Some(off), [0; 4]), None, "{off:?}");
        }
        // a trim cuts each side (top, right, bottom, left) of what the crop shows
        assert_eq!(layer_src(200, 100, None, [10, 20, 30, 40]), Some([0.2, 0.1, 0.9, 0.7]));
        assert_eq!(layer_src(200, 100, Some(rect(100, 0, 100, 100)), [0, 0, 50, 50]), Some([0.75, 0.0, 1.0, 0.5]));
        // a trim that leaves nothing of this frame: nothing to draw
        assert_eq!(layer_src(200, 100, None, [0, 100, 0, 100]), None);
        assert_eq!(layer_src(200, 100, None, [60, 0, 40, 0]), None);
        assert_eq!(layer_src(200, 100, None, [0, u32::MAX, 0, u32::MAX]), None, "no overflow");
    }

    #[test]
    fn a_turned_layer_turns_around_its_centre_in_pixels() {
        let close = |a: [[f32; 2]; 4], b: [[f32; 2]; 4]| a.iter().flatten().zip(b.iter().flatten()).all(|(x, y)| (x - y).abs() < 1e-5);
        // unturned: placed as it is, row 0 (the top) is device -1 (nothing flipped)
        let c = layer_corners(1920, 1080, rect(960, 0, 960, 540), 0.0);
        assert!(close(c, [[0.0, -1.0], [1.0, -1.0], [0.0, 0.0], [1.0, 0.0]]), "{c:?}");
        // a 100 × 50 layer on a 200 × 100 canvas, turned 90° clockwise around (50, 25): its top-left corner goes to
        // the top-right, and it is 50 wide and 100 tall in pixels (the canvas's aspect does not skew it)
        let c = layer_corners(200, 100, rect(0, 0, 100, 50), 90.0);
        let px = |x: f32, y: f32| [x / 200.0 * 2.0 - 1.0, y / 100.0 * 2.0 - 1.0];
        assert!(close(c, [px(75.0, -25.0), px(75.0, 75.0), px(25.0, -25.0), px(25.0, 75.0)]), "{c:?}");
        // 45°: a square becomes a diamond whose top corner is straight above the centre
        let c = layer_corners(64, 64, rect(16, 16, 32, 32), 45.0);
        let d = 16.0 * std::f32::consts::SQRT_2;
        let q = |x: f32, y: f32| [x / 32.0 - 1.0, y / 32.0 - 1.0];
        assert!(close(c, [q(32.0, 32.0 - d), q(32.0 + d, 32.0), q(32.0 - d, 32.0), q(32.0, 32.0 + d)]), "{c:?}");
        // -90 undoes 90; 360 is no turn
        assert!(close(layer_corners(64, 64, rect(8, 8, 20, 10), 360.0), layer_corners(64, 64, rect(8, 8, 20, 10), 0.0)));
    }

    #[test]
    fn effects_reach_the_shader_as_neutral_values_when_unset() {
        assert_eq!(grade_uniform(0.0, 0.0), [1.0, 1.0, 1.0], "nothing changes");
        let [r, b, _] = grade_uniform(100.0, 0.0);
        assert!(r > 1.0 && b < 1.0, "warmer: more red, less blue");
        let [r, b, _] = grade_uniform(-100.0, 0.0);
        assert!(r < 1.0 && b > 1.0, "cooler: less red, more blue");
        assert_eq!(grade_uniform(0.0, -100.0)[2], 0.0, "no contrast: flat grey");
        assert_eq!(grade_uniform(0.0, 100.0)[2], 2.0);
        assert_eq!(key_uniform(None)[3], 0.0, "no key");
        assert_eq!(key_uniform(Some(([0, 255, 0], 0.32)))[2..], [0.32, 1.0]);
        // green and red are far apart in chroma, grey sits in the middle
        let (g, r, grey) = (chroma([0, 255, 0]), chroma([255, 0, 0]), chroma([128, 128, 128]));
        let dist = |a: [f32; 2], b: [f32; 2]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
        assert!(dist(g, r) > 0.9 && dist(g, grey) > 0.5 && dist(grey, [0.0, 0.0]) < 1e-3);
        assert_eq!(mask_uniforms(LayerMask::None, 0.0).0[0], 0.0, "no mask");
        assert_eq!(mask_uniforms(LayerMask::None, 180.0).0[0], 0.0, "a right angle keeps pixel rows: no mask");
        assert_eq!(mask_uniforms(LayerMask::None, 30.0).0, [1.0, 0.0, 0.0, 0.0], "a turned layer's edges are smoothed");
        let (m, d) = mask_uniforms(LayerMask::Gradient { angle_deg: 90.0, feather: 0.0 }, 0.0);
        assert_eq!(m[0], 3.0);
        assert!(d[0].abs() < 1e-6 && (d[1] - 1.0).abs() < 1e-6, "90°: toward the bottom (rows go down)");
    }

    /// One pixel of a BGRA read-back, as (b, g, r).
    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> (u8, u8, u8) {
        let i = ((y * w + x) * 4) as usize;
        (buf[i], buf[i + 1], buf[i + 2])
    }

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take((w * h * 4) as usize).collect()
    }

    /// On the GPU (skipped where there is none): an area with nothing of it on the frame (empty, past the edge) is
    /// never copied or drawn as the whole frame: the copy fails and the canvas keeps what it had.
    #[test]
    fn an_area_off_the_frame_copies_and_draws_nothing() {
        let mut g = match GlContext::new(None) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
        };
        let red = solid(64, 32, [0, 0, 255, 255]);
        let frame = cast_core::VideoFrame::Shm(cast_core::ShmFrame { data: &red, width: 64, height: 32, stride: 256, fourcc: fourcc::XRGB8888 });
        let (src, w, h) = g.frame_texture(&frame).unwrap();
        let dst = g.create_texture(32, 16);
        let mut out = Vec::new();
        for off in [rect(0, 0, 1, 1), rect(0, 0, 0, 0), rect(5000, 0, 100, 100), rect(0, 32, 16, 16)] {
            g.clear(dst, 32, 16, [0.0, 0.0, 1.0, 1.0]).unwrap();
            assert!(g.blit(src, w, h, Some(off), dst, 32, 16).is_err(), "{off:?}: the copy fails");
            g.draw_layer(src, w, h, Some(off), dst, 32, 16, rect(0, 0, 32, 16), 1.0, &LayerEffects::NONE).unwrap();
            g.read_bgra(dst, 32, 16, &mut out);
            assert!((0..16).all(|y| (0..32).all(|x| px(&out, 32, x, y) == (255, 0, 0))), "{off:?}: nothing of the frame drawn");
        }
        // an area on the frame still copies
        g.blit(src, w, h, Some(rect(0, 0, 32, 16)), dst, 32, 16).unwrap();
        g.read_bgra(dst, 32, 16, &mut out);
        assert_eq!(px(&out, 32, 4, 4), (0, 0, 255));
    }

    /// On the GPU (skipped where there is none): a layer drawn by another thread's shared context, handed over with
    /// a fence, lands where it was placed, and an opacity mixes it with what is under it.
    #[test]
    fn a_layer_from_another_thread_lands_where_it_was_placed() {
        let mut root = match GlContext::new(None) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
        };
        let canvas = root.create_texture(64, 32);
        root.clear(canvas, 64, 32, [0.0, 0.0, 1.0, 1.0]).unwrap();
        // another thread: a red 16 × 16 picture into a texture of the share group, then a fence
        let (share, node) = (root.share_root(), root.render_node.clone());
        let (tex, fence) = std::thread::spawn(move || {
            let mut g = GlContext::new_shared(share, node).expect("shared context");
            let red = solid(16, 16, [0, 0, 255, 255]);
            let frame = cast_core::VideoFrame::Shm(cast_core::ShmFrame { data: &red, width: 16, height: 16, stride: 64, fourcc: fourcc::XRGB8888 });
            let (src, w, h) = g.frame_texture(&frame).unwrap();
            let mine = g.create_texture(w, h);
            g.blit(src, w, h, None, mine, w, h).unwrap();
            let f = g.fence();
            (mine, f)
        })
        .join()
        .unwrap();
        root.wait(fence);
        // the right half of the canvas, opaque; then a half-transparent copy over the top-left quarter
        let none = LayerEffects::NONE;
        root.draw_layer(tex, 16, 16, None, canvas, 64, 32, rect(32, 0, 32, 32), 1.0, &none).unwrap();
        root.draw_layer(tex, 16, 16, None, canvas, 64, 32, rect(0, 0, 16, 16), 0.5, &none).unwrap();
        let mut out = Vec::new();
        root.read_bgra(canvas, 64, 32, &mut out);
        assert_eq!(px(&out, 64, 48, 16), (0, 0, 255), "the layer: red");
        assert_eq!(px(&out, 64, 20, 24), (255, 0, 0), "outside it: the blue background");
        let (b, _, r) = px(&out, 64, 4, 4);
        assert!((120..=135).contains(&b) && (120..=135).contains(&r), "half red over blue: ({b}, {r})");
        assert_eq!(px(&out, 64, 4, 24), (255, 0, 0), "the half-transparent layer stays in its quarter (top-left, not flipped)");
        root.delete_texture(tex);
        root.delete_texture(canvas);
    }

    /// Two roots on the same GPU get the same EGL display: when one goes (the preview stops), the other (the
    /// recording) keeps working, makes shared contexts and draws.
    #[test]
    fn a_root_that_goes_leaves_the_others_working() {
        let Some(keeps) = gpu() else { return };
        // the other root lives (and goes) on its own thread, as the preview's does
        let other = std::thread::spawn(|| gpu().map(|g| g.display as usize)).join().unwrap();
        assert_eq!(other, Some(keeps.display as usize), "the driver gives both roots the same display");
        let (share, node) = (keeps.share_root(), keeps.render_node.clone());
        let tex = std::thread::spawn(move || {
            let g = GlContext::new_shared(share, node).expect("a shared context after the other root went");
            let t = g.create_texture(8, 8);
            g.clear(t, 8, 8, [0.0, 1.0, 0.0, 1.0]).unwrap();
            let f = g.fence();
            (t, f)
        })
        .join()
        .unwrap();
        keeps.wait(tex.1);
        let mut out = Vec::new();
        keeps.read_bgra(tex.0, 8, 8, &mut out);
        assert_eq!(px(&out, 8, 4, 4), (0, 255, 0), "drawn after the other root went");
        keeps.delete_texture(tex.0);
        // and a new root after both counts starts the display again
        drop(keeps);
        let Some(again) = gpu() else { panic!("a new root after the last one went") };
        drop(again);
    }

    /// A GPU context for the effect tests, or None (skipped) where there is no GPU.
    fn gpu() -> Option<GlContext> {
        match GlContext::new(None) {
            Ok(g) => Some(g),
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                None
            }
        }
    }

    /// A texture of its own holding a `w` × `h` BGRA picture.
    fn picture(g: &mut GlContext, w: u32, h: u32, bgra: &[u8]) -> GLuint {
        let frame = cast_core::VideoFrame::Shm(cast_core::ShmFrame { data: bgra, width: w, height: h, stride: w * 4, fourcc: fourcc::XRGB8888 });
        let (src, sw, sh) = g.frame_texture(&frame).unwrap();
        let mine = g.create_texture(sw, sh);
        g.blit(src, sw, sh, None, mine, sw, sh).unwrap();
        mine
    }

    /// Draws one layer of a `pic` (`pw` × `ph`) over a `cw` × `ch` canvas of `background`, and reads the canvas back.
    #[allow(clippy::too_many_arguments)]
    fn drawn(
        g: &mut GlContext,
        pic: &[u8],
        pw: u32,
        ph: u32,
        cw: u32,
        ch: u32,
        background: [f32; 4],
        place: impl Into<cast_core::Place>,
        fx: &LayerEffects,
    ) -> Vec<u8> {
        let src = picture(g, pw, ph, pic);
        let canvas = g.create_texture(cw, ch);
        g.clear(canvas, cw, ch, background).unwrap();
        g.draw_layer(src, pw, ph, None, canvas, cw, ch, place, 1.0, fx).unwrap();
        let mut out = Vec::new();
        g.read_bgra(canvas, cw, ch, &mut out);
        g.delete_texture(src);
        g.delete_texture(canvas);
        out
    }

    /// On the GPU (skipped where there is none): a layer sticking out of any edge of the canvas — past the left and the
    /// top as past the right and the bottom — shows the part of it on the canvas, where it falls; the canvas cuts the
    /// rest (nothing wraps round to the other side, nothing falls back to the whole layer elsewhere).
    #[test]
    fn a_layer_off_any_edge_is_cut_by_the_canvas_never_wrapped() {
        let mut g = match GlContext::new(None) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
        };
        // a 16 × 16 picture (BGRA): its left half red, its right half green; its top two rows white
        let mut pic = Vec::new();
        for y in 0..16 {
            for x in 0..16 {
                pic.extend_from_slice(if y < 2 {
                    &[255, 255, 255, 255]
                } else if x < 8 {
                    &[0, 0, 255, 255]
                } else {
                    &[0, 255, 0, 255]
                });
            }
        }
        let place = |x, y| cast_core::Place { x, y, width: 16, height: 16 };
        let green = (0, 255, 0);
        let red = (0, 0, 255);
        // half off the left: only its green half shows, at the canvas' left edge; nothing at the right edge
        let out = drawn(&mut g, &pic, 16, 16, 32, 32, BLUE, place(-8, 8), &LayerEffects::NONE);
        assert_eq!(px(&out, 32, 2, 16), green);
        assert_eq!(px(&out, 32, 10, 16), ON_BLUE, "past its right edge");
        assert_eq!(px(&out, 32, 30, 16), ON_BLUE, "nothing wrapped to the right");
        // half off the right: its red half at the canvas' right edge, nothing at the left
        let out = drawn(&mut g, &pic, 16, 16, 32, 32, BLUE, place(24, 8), &LayerEffects::NONE);
        assert_eq!(px(&out, 32, 29, 16), red);
        assert_eq!(px(&out, 32, 1, 16), ON_BLUE, "nothing wrapped to the left");
        // off the top: its white rows are cut, the rest shows from the canvas' top
        let out = drawn(&mut g, &pic, 16, 16, 32, 32, BLUE, place(8, -4), &LayerEffects::NONE);
        assert_eq!(px(&out, 32, 10, 0), red, "its third row on the canvas' first");
        assert_eq!(px(&out, 32, 10, 30), ON_BLUE, "nothing wrapped to the bottom");
        // off the bottom: its top shows at the canvas' bottom
        let out = drawn(&mut g, &pic, 16, 16, 32, 32, BLUE, place(8, 30), &LayerEffects::NONE);
        assert_eq!(px(&out, 32, 10, 30), (255, 255, 255));
        assert_eq!(px(&out, 32, 10, 1), ON_BLUE, "nothing wrapped to the top");
        // off a corner, turned: what is on the canvas is drawn, nothing elsewhere
        let mut turned = LayerEffects::NONE;
        turned.rotation_deg = 90.0;
        let out = drawn(&mut g, &pic, 16, 16, 32, 32, BLUE, place(-8, -8), &turned);
        assert_ne!(px(&out, 32, 2, 2), ON_BLUE);
        assert_eq!(px(&out, 32, 30, 30), ON_BLUE);
    }

    const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
    const RED: (u8, u8, u8) = (0, 0, 255);
    const ON_BLUE: (u8, u8, u8) = (255, 0, 0);

    #[test]
    fn a_turned_layer_covers_the_turned_area() {
        let Some(mut g) = gpu() else { return };
        let red = solid(16, 16, [0, 0, 255, 255]);
        // a wide strip on a wide canvas, turned 90°: tall, as many pixels tall as it was wide (the canvas's aspect
        // does not squash it)
        let turned = LayerEffects { rotation_deg: 90.0, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 128, 64, BLUE, rect(40, 24, 48, 16), &turned);
        assert_eq!(px(&out, 128, 64, 32), RED, "the centre stays");
        assert_eq!(px(&out, 128, 64, 10), RED, "it reaches up 24 px from the centre");
        assert_eq!(px(&out, 128, 64, 54), RED, "and down");
        assert_eq!(px(&out, 128, 44, 32), ON_BLUE, "where it was, sideways, is empty now");
        assert_eq!(px(&out, 128, 84, 32), ON_BLUE);
        // a square turned 45°: a diamond, past the square's top but not in its corners
        let diamond = LayerEffects { rotation_deg: 45.0, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 64, 64, BLUE, rect(16, 16, 32, 32), &diamond);
        assert_eq!(px(&out, 64, 32, 32), RED);
        assert_eq!(px(&out, 64, 32, 12), RED, "above the square, under the diamond's top corner");
        assert_eq!(px(&out, 64, 17, 17), ON_BLUE, "the square's corner is out of the diamond");
        assert_eq!(px(&out, 64, 46, 46), ON_BLUE);
    }

    #[test]
    fn masks_cut_the_layer_to_their_shape() {
        let Some(mut g) = gpu() else { return };
        let red = solid(16, 16, [0, 0, 255, 255]);
        let whole = rect(0, 0, 64, 64);
        let ellipse = LayerEffects { mask: LayerMask::Ellipse { feather: 0.0 }, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 64, 64, BLUE, whole, &ellipse);
        assert_eq!(px(&out, 64, 32, 32), RED, "the middle shows");
        assert_eq!(px(&out, 64, 32, 2), RED, "the top of the ellipse shows");
        for (x, y) in [(2, 2), (61, 2), (2, 61), (61, 61)] {
            assert_eq!(px(&out, 64, x, y), ON_BLUE, "the corner ({x}, {y}) is transparent");
        }
        let rounded = LayerEffects { mask: LayerMask::Rect { radius: 16.0, feather: 0.0 }, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 64, 64, BLUE, whole, &rounded);
        assert_eq!(px(&out, 64, 1, 1), ON_BLUE, "a rounded corner is cut");
        assert_eq!(px(&out, 64, 1, 32), RED, "the edge between the corners is not");
        assert_eq!(px(&out, 64, 8, 8), RED, "inside the corner's arc");
        // a gradient toward the bottom: opaque at the top, gone at the bottom, half way in the middle
        let fade = LayerEffects { mask: LayerMask::Gradient { angle_deg: 90.0, feather: 0.0 }, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 64, 64, BLUE, whole, &fade);
        let (b, _, r) = px(&out, 64, 32, 0);
        assert!(r > 245 && b < 10, "top: ({b}, {r})");
        let (b, _, r) = px(&out, 64, 32, 63);
        assert!(r < 10 && b > 245, "bottom: ({b}, {r})");
        let (b, _, r) = px(&out, 64, 32, 32);
        assert!((110..=145).contains(&r) && (110..=145).contains(&b), "middle: ({b}, {r})");
        // feathered over the last 16 px: opaque until then
        let short = LayerEffects { mask: LayerMask::Gradient { angle_deg: 90.0, feather: 16.0 }, ..LayerEffects::NONE };
        let out = drawn(&mut g, &red, 16, 16, 64, 64, BLUE, whole, &short);
        assert_eq!(px(&out, 64, 32, 40), RED);
        let (b, _, r) = px(&out, 64, 32, 56);
        assert!(r < 140 && b > 115, "within the fade: ({b}, {r})");
    }

    #[test]
    fn a_chroma_key_removes_green_and_keeps_red() {
        let Some(mut g) = gpu() else { return };
        // left half green, right half red
        let mut pic = Vec::new();
        for _ in 0..16 {
            for x in 0..32 {
                pic.extend_from_slice(if x < 16 { &[0, 255, 0, 255] } else { &[0, 0, 255, 255] });
            }
        }
        let keyed = LayerEffects { chroma_key: Some(([0, 255, 0], 0.32)), ..LayerEffects::NONE };
        let out = drawn(&mut g, &pic, 32, 16, 64, 32, BLUE, rect(0, 0, 64, 32), &keyed);
        assert_eq!(px(&out, 64, 12, 16), ON_BLUE, "the green is gone: the background shows");
        assert_eq!(px(&out, 64, 52, 16), RED, "the red stays as it was");
        // without the key, the green is there
        let out = drawn(&mut g, &pic, 32, 16, 64, 32, BLUE, rect(0, 0, 64, 32), &LayerEffects::NONE);
        assert_eq!(px(&out, 64, 12, 16), (0, 255, 0));
    }

    #[test]
    fn the_blur_runs_small_whatever_the_size_and_grows_with_its_strength() {
        // halved until at most 300 rows: the same work for 720p, 1080p and 4K
        assert_eq!(blur_size(1920, 1080), (480, 270, 4));
        assert_eq!(blur_size(3840, 2160), (480, 270, 8));
        assert_eq!(blur_size(1280, 720), (320, 180, 4));
        assert_eq!(blur_size(640, 480), (320, 240, 2));
        assert_eq!(blur_size(1, 1), (1, 1, 2), "never empty");
        let (soft, r_soft) = blur_gaussian(0.2, 1080, 4);
        let (strong, r_strong) = blur_gaussian(1.0, 1080, 4);
        assert!(strong > 4.0 * soft && r_strong > r_soft, "{soft} {strong}");
        assert!((strong * 4.0 - 0.03 * 1080.0).abs() < 0.01, "the strongest: 3 % of the height");
        assert_eq!(blur_gaussian(1.0, 100_000, 2).1, BLUR_RADIUS_MAX, "the widest is bounded");
        assert!(blur_gaussian(0.0, 1080, 4).0 > 0.0, "a sigma is never 0 (the shader divides by it)");
    }

    /// The variance of the grey levels of a region of a BGRA read back (how much detail it holds).
    fn variance(buf: &[u8], w: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> f64 {
        let mut v = Vec::new();
        for y in y0..y1 {
            for x in x0..x1 {
                let (b, g, r) = px(buf, w, x, y);
                v.push((f64::from(b) + f64::from(g) + f64::from(r)) / 3.0);
            }
        }
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64
    }

    /// On the GPU: with a person mask (its left half), the left of the layer stays as it was (sharp) and the right
    /// loses its detail (a fine checkerboard becomes its mean grey), and the person's colour does not bleed into the
    /// blurred background next to it (no halo). Without a mask the whole layer is blurred; without the effect nothing.
    #[test]
    fn the_background_blurs_around_the_person_and_the_person_stays_sharp() {
        let Some(mut g) = gpu() else { return };
        let (w, h) = (1024u32, 512u32);
        // left half: the "person", red with a fine checker of its own; right half: a black and white checker
        let mut pic = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let on = (x / 2 + y / 2) % 2 == 0;
                pic.extend_from_slice(match (x < w / 2, on) {
                    (true, true) => &[0u8, 0, 255, 255],
                    (true, false) => &[0, 0, 160, 255],
                    (false, true) => &[255, 255, 255, 255],
                    (false, false) => &[0, 0, 0, 255],
                });
            }
        }
        let src = picture(&mut g, w, h, &pic);
        // the mask is smaller than the frame (16 px a mask pixel), as the model's is
        let mask: Vec<u8> = (0..64 * 32).map(|i| if i % 64 < 32 { 255 } else { 0 }).collect();
        let person = g.create_mask_texture(64, 32);
        g.upload_mask(person, 64, 32, &mask).unwrap();
        assert!(g.upload_mask(person, 64, 32, &mask[1..]).is_err(), "a mask of the wrong size is refused");
        let canvas = g.create_texture(w, h);
        let mut out = Vec::new();
        let mut draw = |g: &mut GlContext, fx: &LayerEffects, person: Option<GLuint>| {
            g.clear(canvas, w, h, [0.0, 1.0, 0.0, 1.0]).unwrap();
            g.draw_layer_with_person(src, w, h, None, canvas, w, h, rect(0, 0, w, h), 1.0, fx, person).unwrap();
            g.read_bgra(canvas, w, h, &mut out);
            out.clone()
        };
        let sharp = draw(&mut g, &LayerEffects::NONE, None);
        let fx = LayerEffects { background_blur: Some(1.0), ..LayerEffects::NONE };
        let blurred = draw(&mut g, &fx, Some(person));
        let person_region = |b: &[u8]| variance(b, w, 16, 16, 480, 496);
        let background_region = |b: &[u8]| variance(b, w, 544, 16, 1008, 496);
        let (person_sharp, person_blur) = (person_region(&sharp), person_region(&blurred));
        let (bg_sharp, bg_blur) = (background_region(&sharp), background_region(&blurred));
        assert!(person_blur > 0.95 * person_sharp, "the person keeps its detail: {person_sharp} → {person_blur}");
        assert!(bg_blur < 0.02 * bg_sharp, "the background loses its detail: {bg_sharp} → {bg_blur}");
        let (b, gr, r) = px(&blurred, w, 800, 256);
        assert!((100..=155).contains(&b) && b.abs_diff(gr) <= 6 && b.abs_diff(r) <= 6, "the checker's mean grey: ({b}, {gr}, {r})");
        // 16 px right of the person's edge (about one sigma of the blur) the background is still grey, not reddened by
        // the person next to it
        let (b, _, r) = px(&blurred, w, 528, 256);
        assert!(r <= b + 8, "no red halo beside the person: ({b}, {r})");
        // no mask: all of it is background
        let all = draw(&mut g, &fx, None);
        assert!(person_region(&all) < 0.05 * person_sharp, "without a mask the person is blurred too");
        // a weaker blur keeps more of the background's detail than the strongest
        let weak = draw(&mut g, &LayerEffects { background_blur: Some(0.1), ..LayerEffects::NONE }, Some(person));
        assert!(background_region(&weak) > bg_blur, "strength matters");
        // a strength of 0 is no blur at all
        assert_eq!(draw(&mut g, &LayerEffects { background_blur: Some(0.0), ..LayerEffects::NONE }, Some(person)), sharp);
        for t in [src, person, canvas] {
            g.delete_texture(t);
        }
    }

    /// On the GPU: a frame shrunk and read back without waiting gives its picture at the small size, and the next one
    /// can start only once it is taken.
    #[test]
    fn a_frame_shrinks_and_reads_back_without_waiting() {
        let Some(mut g) = gpu() else { return };
        // four quadrants: red, green on top; blue, white below (BGRA)
        let mut pic = Vec::new();
        for y in 0..72 {
            for x in 0..128 {
                pic.extend_from_slice(match (x < 64, y < 36) {
                    (true, true) => &[0u8, 0, 255, 255],
                    (false, true) => &[0, 255, 0, 255],
                    (true, false) => &[255, 0, 0, 255],
                    (false, false) => &[255, 255, 255, 255],
                });
            }
        }
        let src = picture(&mut g, 128, 72, &pic);
        assert!(!g.shrink_pending());
        g.shrink_start(src, 128, 72, 16, 9).unwrap();
        assert!(g.shrink_pending());
        assert!(g.shrink_start(src, 128, 72, 16, 9).is_err(), "one at a time");
        let mut out = vec![0u8; 16 * 9 * 4];
        let t = std::time::Instant::now();
        while !g.shrink_take(1_000_000, Some(&mut out)).unwrap() {
            assert!(t.elapsed() < std::time::Duration::from_secs(5), "the GPU never finished");
        }
        assert!(!g.shrink_pending());
        // RGBA, rows top to bottom
        let at = |x: usize, y: usize| [out[(y * 16 + x) * 4], out[(y * 16 + x) * 4 + 1], out[(y * 16 + x) * 4 + 2]];
        assert_eq!(at(2, 1), [255, 0, 0], "red at the top-left");
        assert_eq!(at(13, 1), [0, 255, 0], "green at the top-right");
        assert_eq!(at(2, 7), [0, 0, 255], "blue at the bottom-left");
        assert_eq!(at(13, 7), [255, 255, 255], "white at the bottom-right");
        // a room of the wrong size is refused; one let go needs none
        g.shrink_start(src, 128, 72, 16, 9).unwrap();
        assert!(g.shrink_take(0, Some(&mut out[4..])).is_err());
        let t = std::time::Instant::now();
        while !g.shrink_take(1_000_000, None).unwrap() {
            assert!(t.elapsed() < std::time::Duration::from_secs(5));
        }
        assert!(!g.shrink_pending());
        g.delete_texture(src);
    }

    #[test]
    fn colour_adjustments_move_the_pixel_the_right_way() {
        let Some(mut g) = gpu() else { return };
        let grey = solid(8, 8, [128, 128, 128, 255]);
        let black = [0.0, 0.0, 0.0, 1.0];
        let one = |g: &mut GlContext, pic: &[u8], fx: LayerEffects| {
            let out = drawn(g, pic, 8, 8, 8, 8, black, rect(0, 0, 8, 8), &fx);
            px(&out, 8, 4, 4)
        };
        let (b, gr, r) = one(&mut g, &grey, LayerEffects { temperature: 60.0, ..LayerEffects::NONE });
        assert!(r > 140 && b < 116 && (126..=130).contains(&gr), "warmer: ({b}, {gr}, {r})");
        let (b, gr, r) = one(&mut g, &grey, LayerEffects { temperature: -60.0, ..LayerEffects::NONE });
        assert!(r < 116 && b > 140 && (126..=130).contains(&gr), "cooler: ({b}, {gr}, {r})");
        let light = solid(8, 8, [176, 176, 176, 255]);
        let (b, _, _) = one(&mut g, &light, LayerEffects { contrast: 50.0, ..LayerEffects::NONE });
        assert!(b > 195, "more contrast: lighter than light ({b})");
        let (b, _, _) = one(&mut g, &light, LayerEffects { contrast: -50.0, ..LayerEffects::NONE });
        assert!((140..=160).contains(&b), "less contrast: toward mid-grey ({b})");
        let dark = solid(8, 8, [64, 64, 64, 255]);
        let (b, _, _) = one(&mut g, &dark, LayerEffects { contrast: 50.0, ..LayerEffects::NONE });
        assert!(b < 40, "more contrast: darker than dark ({b})");
        assert_eq!(one(&mut g, &grey, LayerEffects::NONE), (128, 128, 128), "no adjustment, no change");
    }

    #[test]
    fn a_trim_shows_only_its_part() {
        let Some(mut g) = gpu() else { return };
        // four quadrants: red, green on top; blue, white below
        let mut pic = Vec::new();
        for y in 0..32 {
            for x in 0..32 {
                pic.extend_from_slice(match (x < 16, y < 16) {
                    (true, true) => &[0, 0, 255, 255],
                    (false, true) => &[0, 255, 0, 255],
                    (true, false) => &[255, 0, 0, 255],
                    (false, false) => &[255, 255, 255, 255],
                });
            }
        }
        let black = [0.0, 0.0, 0.0, 1.0];
        // the top and left cut off: only the white quadrant, stretched over the whole place
        let fx = LayerEffects { trim: [16, 0, 0, 16], ..LayerEffects::NONE };
        let out = drawn(&mut g, &pic, 32, 32, 64, 64, black, rect(0, 0, 64, 64), &fx);
        for (x, y) in [(4, 4), (60, 4), (4, 60), (32, 32), (60, 60)] {
            assert_eq!(px(&out, 64, x, y), (255, 255, 255), "({x}, {y}) is of the white quadrant");
        }
        // the top cut off: the bottom half (blue, white) fills it
        let fx = LayerEffects { trim: [16, 0, 0, 0], ..LayerEffects::NONE };
        let out = drawn(&mut g, &pic, 32, 32, 64, 64, black, rect(0, 0, 64, 64), &fx);
        assert_eq!(px(&out, 64, 8, 4), (255, 0, 0), "blue at the top-left");
        assert_eq!(px(&out, 64, 56, 60), (255, 255, 255), "white at the bottom-right");
        // a trim that leaves nothing of the frame draws nothing
        let fx = LayerEffects { trim: [0, 16, 0, 16], ..LayerEffects::NONE };
        let out = drawn(&mut g, &pic, 32, 32, 64, 64, black, rect(0, 0, 64, 64), &fx);
        assert_eq!(px(&out, 64, 32, 32), (0, 0, 0));
    }

    /// On the GPU: a picture's transparency shows what is under it (straight alpha in the file, premultiplied in the
    /// texture, blended as such), with no dark edge where it is stretched, while a frame of the screen stays opaque
    /// whatever its padding byte holds.
    #[test]
    fn a_picture_shows_what_its_transparent_parts_leave_under_it() {
        let Some(mut g) = gpu() else { return };
        let canvas = g.create_texture(32, 32);
        let under = |g: &mut GlContext| {
            g.clear(canvas, 32, 32, [0.0, 0.0, 0.0, 1.0]).unwrap();
            // red, as a frame of the screen comes: its fourth byte is padding (0 here), yet it covers what is under it
            let red = picture(g, 8, 8, &solid(8, 8, [0, 0, 255, 0]));
            g.draw_layer(red, 8, 8, None, canvas, 32, 32, rect(0, 0, 32, 32), 1.0, &LayerEffects::NONE).unwrap();
            g.delete_texture(red);
        };
        // a 32 × 32 picture (RGBA, straight alpha) of four quadrants: opaque blue, blue at half, a green fully transparent,
        // white at a quarter
        let mut pic = Vec::new();
        for y in 0..32 {
            for x in 0..32 {
                pic.extend_from_slice(match (x < 16, y < 16) {
                    (true, true) => &[0u8, 0, 255, 255],
                    (false, true) => &[0, 0, 255, 128],
                    (true, false) => &[0, 255, 0, 0],
                    (false, false) => &[255, 255, 255, 64],
                });
            }
        }
        cast_core::picture::premultiply(&mut pic);
        let tex = g.picture_texture(32, 32, &pic).unwrap();
        let alpha = LayerEffects { picture_alpha: true, ..LayerEffects::NONE };
        under(&mut g);
        g.draw_layer(tex, 32, 32, None, canvas, 32, 32, rect(0, 0, 32, 32), 1.0, &alpha).unwrap();
        let mut out = Vec::new();
        g.read_bgra(canvas, 32, 32, &mut out);
        let near = |(b, gr, r): (u8, u8, u8), (eb, eg, er): (u8, u8, u8)| b.abs_diff(eb) <= 2 && gr.abs_diff(eg) <= 2 && r.abs_diff(er) <= 2;
        assert_eq!(px(&out, 32, 8, 8), (255, 0, 0), "opaque blue covers the red");
        assert!(near(px(&out, 32, 24, 8), (128, 0, 127)), "blue at half over red: {:?}", px(&out, 32, 24, 8));
        assert_eq!(px(&out, 32, 8, 24), (0, 0, 255), "a transparent pixel shows the red under it");
        assert!(near(px(&out, 32, 24, 24), (64, 64, 255)), "white at a quarter over red: {:?}", px(&out, 32, 24, 24));
        // the layer's opacity joins the picture's: blue at half, the layer at half, is blue at a quarter
        under(&mut g);
        g.draw_layer(tex, 32, 32, None, canvas, 32, 32, rect(0, 0, 32, 32), 0.5, &alpha).unwrap();
        g.read_bgra(canvas, 32, 32, &mut out);
        assert!(near(px(&out, 32, 24, 8), (64, 0, 191)), "blue at a quarter over red: {:?}", px(&out, 32, 24, 8));
        g.delete_texture(tex);
        // stretched: between an opaque white texel and a transparent black one, white at half (no grey edge)
        let mut edge = vec![255, 255, 255, 255, 0, 0, 0, 0];
        cast_core::picture::premultiply(&mut edge);
        let tex = g.picture_texture(2, 1, &edge).unwrap();
        under(&mut g);
        g.draw_layer(tex, 2, 1, None, canvas, 32, 32, rect(0, 0, 32, 32), 1.0, &alpha).unwrap();
        g.read_bgra(canvas, 32, 32, &mut out);
        let (b, gr, r) = px(&out, 32, 16, 16);
        assert!(r >= 250 && (110..=145).contains(&b) && (110..=145).contains(&gr), "the edge is white over red, not grey: ({b}, {gr}, {r})");
        // its edges are its own: the transparent right side does not wrap round to the white left one
        assert_eq!(px(&out, 32, 31, 16), (0, 0, 255), "the right edge shows the red under it");
        assert_eq!(px(&out, 32, 0, 16), (255, 255, 255), "the left edge is white");
        // a picture drawn as a frame (no picture alpha) is opaque, as frames are
        let opaque = g.picture_texture(2, 1, &[0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        under(&mut g);
        g.draw_layer(opaque, 2, 1, None, canvas, 32, 32, rect(0, 0, 32, 32), 1.0, &LayerEffects::NONE).unwrap();
        g.read_bgra(canvas, 32, 32, &mut out);
        assert_eq!(px(&out, 32, 16, 16), (0, 0, 0));
        // pixels that do not match the size are refused
        assert!(g.picture_texture(2, 2, &edge).is_err());
        for t in [tex, opaque, canvas] {
            g.delete_texture(t);
        }
    }

    /// On the GPU, by hand (`cargo test --release -p cast-encode layer_cost -- --ignored --nocapture`): what eight
    /// layers of 1920 × 1080 over a 1920 × 1080 canvas cost per frame, as the compositor draws them: plain, then with
    /// every effect on (turned, masked, keyed, adjusted, trimmed).
    #[test]
    #[ignore]
    fn layer_cost() {
        let Some(mut g) = gpu() else { return };
        let (w, h) = (1920, 1080);
        let src = g.create_texture(w, h);
        let canvas = g.create_texture(w, h);
        let whole = rect(0, 0, w, h);
        let all = LayerEffects {
            trim: [24, 8, 8, 8],
            rotation_deg: 7.0,
            mask: LayerMask::Ellipse { feather: 4.0 },
            chroma_key: Some(([0, 255, 0], 0.32)),
            temperature: -4.0,
            contrast: 6.0,
            picture_alpha: false,
            background_blur: None,
        };
        let picture = LayerEffects { picture_alpha: true, ..LayerEffects::NONE };
        let blur = LayerEffects { background_blur: Some(0.6), ..LayerEffects::NONE };
        let strongest = LayerEffects { background_blur: Some(1.0), ..LayerEffects::NONE };
        let person = g.create_mask_texture(256, 144);
        let half: Vec<u8> = (0..256 * 144).map(|i| if i % 256 < 128 { 255 } else { 0 }).collect();
        g.upload_mask(person, 256, 144, &half).unwrap();
        for (what, fx, layers) in [
            ("plain", LayerEffects::NONE, 8),
            ("every effect", all, 8),
            ("a picture", picture, 8),
            ("background blur 0.6, 1 layer", blur, 1),
            ("background blur 0.6", blur, 8),
            ("background blur 1.0", strongest, 8),
            ("plain", LayerEffects::NONE, 8),
            ("every effect", all, 8),
            ("a picture", picture, 8),
            ("background blur 0.6, 1 layer", blur, 1),
            ("background blur 0.6", blur, 8),
            ("background blur 1.0", strongest, 8),
        ] {
            let frame = |g: &mut GlContext| {
                g.clear(canvas, w, h, [0.0, 0.0, 0.0, 1.0]).unwrap();
                for _ in 0..layers {
                    g.draw_layer_with_person(src, w, h, None, canvas, w, h, whole, 0.9, &fx, Some(person)).unwrap();
                }
            };
            for _ in 0..30 {
                frame(&mut g);
            }
            g.finish();
            let n = 600;
            let t = std::time::Instant::now();
            for _ in 0..n {
                frame(&mut g);
            }
            g.finish();
            eprintln!("{layers} layer(s), 1080p, {what}: {:.3} ms per frame", t.elapsed().as_secs_f64() * 1e3 / f64::from(n));
        }
        g.delete_texture(person);
    }

    /// On the GPU, by hand (`cargo test --release -p cast-encode readback_cost -- --ignored --nocapture`): reading a
    /// 640 × 360 picture back after a shared-memory frame was uploaded, in a fresh context (the single-source live
    /// picture's path). Without [`GlContext::prime_readback`] this took 48–160 ms per read on the NVIDIA driver.
    #[test]
    #[ignore]
    fn readback_cost() {
        let (w, h) = (640u32, 360u32);
        let px: Vec<u8> = vec![7; (w * h * 4) as usize];
        for _ in 0..3 {
            let Some(mut g) = gpu() else { return };
            let tex = g.create_texture(w, h);
            let mut out = Vec::new();
            let mut times = Vec::new();
            for _ in 0..6 {
                let src = g.upload(&px, w, h, w * 4, fourcc::XRGB8888).unwrap();
                g.blit(src, w, h, None, tex, w, h).unwrap();
                g.finish();
                let t = std::time::Instant::now();
                g.read_bgra(tex, w, h, &mut out);
                times.push(t.elapsed().as_micros());
            }
            eprintln!("read back 640 × 360 after an upload, fresh context: {times:?} µs");
            g.delete_texture(tex);
        }
    }
}

#[cfg(test)]
mod area_tests {
    use super::*;

    /// On the GPU (skipped where there is none): an area with nothing of it on the frame (empty, past the edge) is never
    /// copied as the whole frame: the copy fails and the target keeps what it had; an area on the frame is copied.
    #[test]
    fn an_area_off_the_frame_copies_nothing() {
        let mut g = match GlContext::new(None) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("no GPU here ({e}): skipped");
                return;
            }
        };
        // a 64 × 32 frame: left half red, right half blue (BGRA)
        let mut px = Vec::new();
        for _y in 0..32 {
            for x in 0..64 {
                px.extend_from_slice(if x < 32 { &[0, 0, 255, 255] } else { &[255, 0, 0, 255] });
            }
        }
        let frame = cast_core::VideoFrame::Shm(cast_core::ShmFrame { data: &px, width: 64, height: 32, stride: 256, fourcc: fourcc::XRGB8888 });
        let (src, w, h) = g.frame_texture(&frame).unwrap();
        let dst = g.create_texture(32, 32);
        let rect = |x, y, width, height| Rect { x, y, width, height };
        for off in [rect(0, 0, 0, 0), rect(0, 0, 1, 1), rect(5000, 0, 100, 100), rect(0, 32, 16, 16), rect(64, 0, 32, 32)] {
            assert!(g.blit(src, w, h, Some(off), dst, 32, 32).is_err(), "{off:?}: the copy fails");
        }
        // the right half only: blue everywhere, nothing of the red half
        g.blit(src, w, h, Some(rect(32, 0, 32, 32)), dst, 32, 32).unwrap();
        let mut out = Vec::new();
        g.read_bgra(dst, 32, 32, &mut out);
        assert!(out.chunks(4).all(|p| p[..3] == [255, 0, 0]), "only the area");
    }
}
