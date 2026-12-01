//! A headless OpenGL context on the GPU (EGL device platform, no window, no display server) and the few GL calls
//! the video path needs: importing a DMA-BUF as a texture (no copy: the texture *is* the compositor's buffer),
//! uploading a shared-memory frame, scaling/cropping one texture into another on the GPU, and, for scenes, contexts
//! that share textures with another one (each source's capture thread has its own), fences that hand a texture from
//! one thread to another, and drawing a layer (placed, cropped, with an opacity) onto a canvas.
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

/// Loads a function pointer type from a library by name; None if missing.
macro_rules! sym {
    ($lib:expr, $name:literal) => {{
        // SAFETY: the symbol is looked up with the exact C signature declared by the field it is assigned to.
        unsafe { $lib.get(concat!($name, "\0").as_bytes()).ok().map(|s: libloading::Symbol<_>| *s) }
    }};
}

struct Egl {
    _lib: Library,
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

/// The program that draws a layer: a quad placed in normalized device coordinates, sampling a rectangle of a texture,
/// with an opacity.
struct LayerProgram {
    program: GLuint,
    vao: GLuint,
    dst: GLint,
    src: GLint,
    alpha: GLint,
    tex: GLint,
}

const LAYER_VS: &str = "#version 450 core
uniform vec4 dst;
uniform vec4 src;
out vec2 uv;
void main() {
    vec2 p = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    gl_Position = vec4(mix(dst.xy, dst.zw, p), 0.0, 1.0);
    uv = mix(src.xy, src.zw, p);
}
\0";

const LAYER_FS: &str = "#version 450 core
uniform sampler2D tex;
uniform float alpha;
in vec2 uv;
out vec4 color;
void main() {
    color = vec4(texture(tex, uv).rgb, alpha);
}
\0";

/// Where a layer goes on a canvas of `canvas_w` × `canvas_h` and what of its source it shows, as the layer program
/// takes them: (dst x0, y0, x1, y1 in normalized device coordinates; src u0, v0, u1, v1). Frames and canvases are
/// textures whose row 0 is the picture's top, and both are read and written the same way, so nothing is flipped:
/// pixel row `y` is device `-1 + 2y/h`.
pub fn layer_coords(canvas_w: u32, canvas_h: u32, place: Rect, src_w: u32, src_h: u32, crop: Option<Rect>) -> ([f32; 4], [f32; 4]) {
    let c = crop.and_then(|c| c.clipped(src_w, src_h)).unwrap_or(Rect { x: 0, y: 0, width: src_w, height: src_h });
    let nx = |x: f64| (-1.0 + 2.0 * x / canvas_w as f64) as f32;
    let ny = |y: f64| (-1.0 + 2.0 * y / canvas_h as f64) as f32;
    let dst = [nx(place.x as f64), ny(place.y as f64), nx((place.x + place.width) as f64), ny((place.y + place.height) as f64)];
    let (sw, sh) = (src_w.max(1) as f64, src_h.max(1) as f64);
    let src = [(c.x as f64 / sw) as f32, (c.y as f64 / sh) as f32, ((c.x + c.width) as f64 / sw) as f32, ((c.y + c.height) as f64 / sh) as f32];
    (dst, src)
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
    /// This context made the display and ends it; a shared one leaves it to the root.
    owns_display: bool,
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
        // SAFETY: loading libEGL runs its initialisers, which are designed to be loaded this way (glvnd).
        let lib = unsafe { Library::new("libEGL.so.1") }.map_err(|e| err(format!("libEGL: {e}")))?;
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
        // SAFETY: display is valid; version pointers may be null.
        if unsafe { (egl.initialize)(display, ptr::null_mut(), ptr::null_mut()) } == 0 {
            // SAFETY: eglGetError has no preconditions.
            let e = unsafe { (egl.get_error)() };
            return Err(err(format!("eglInitialize: {e:#x}")));
        }
        // SAFETY: display is initialised.
        let exts = cstr(unsafe { (egl.query_string)(display, EGL_EXTENSIONS) });
        for needed in ["EGL_KHR_surfaceless_context", "EGL_EXT_image_dma_buf_import"] {
            if !exts.split(' ').any(|e| e == needed) {
                // SAFETY: display is initialised.
                unsafe { (egl.terminate)(display) };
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
            // SAFETY: display is initialised and not used again.
            unsafe { (egl.terminate)(display) };
            return Err(err(format!("eglCreateContext: {e:#x}")));
        }
        // SAFETY: surfaceless make-current (EGL_KHR_surfaceless_context, checked above).
        if unsafe { (egl.make_current)(display, ptr::null_mut(), ptr::null_mut(), context) } == 0 {
            // SAFETY: both handles are valid.
            unsafe {
                (egl.destroy_context)(display, context);
                (egl.terminate)(display);
            }
            return Err(err("eglMakeCurrent"));
        }
        let gl = Gl::load(&egl)?;
        // SAFETY: the context is current; GetString returns a static string.
        let renderer = cstr(unsafe { (gl.GetString)(GL_RENDERER) }.cast());
        let (mut read_fbo, mut draw_fbo) = (0, 0);
        // SAFETY: the context is current; each call writes one name.
        unsafe {
            (gl.GenFramebuffers)(1, &mut read_fbo);
            (gl.GenFramebuffers)(1, &mut draw_fbo);
        }
        Ok(GlContext {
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
            owns_display: true,
        })
    }

    /// What another thread needs to make a context sharing this one's textures ([`GlContext::new_shared`]).
    pub fn share_root(&self) -> ShareRoot {
        ShareRoot { display: self.display, context: self.context }
    }

    /// A new context on the root's GPU that shares its textures and fences, made current on this thread. It leaves
    /// the display to the root: drop every shared context before the root.
    pub fn new_shared(root: ShareRoot, render_node: String) -> Result<GlContext, GlError> {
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
        Ok(GlContext {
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
            owns_display: false,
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

    fn layer_program(&mut self) -> Result<&LayerProgram, GlError> {
        if self.layer.is_none() {
            let gl = &self.gl;
            // SAFETY: the context is current; the sources are NUL-terminated; every object made here is checked or
            // deleted on failure.
            let made = unsafe {
                let compile = |kind: GLenum, src: &str| -> Result<GLuint, GlError> {
                    let sh = (gl.CreateShader)(kind);
                    let p = src.as_ptr().cast::<c_char>();
                    (gl.ShaderSource)(sh, 1, &p, ptr::null());
                    (gl.CompileShader)(sh);
                    let mut ok = 0;
                    (gl.GetShaderiv)(sh, GL_COMPILE_STATUS, &mut ok);
                    if ok == 0 {
                        (gl.DeleteShader)(sh);
                        return Err(err("the layer shader did not compile"));
                    }
                    Ok(sh)
                };
                let vs = compile(GL_VERTEX_SHADER, LAYER_VS)?;
                let fs = match compile(GL_FRAGMENT_SHADER, LAYER_FS) {
                    Ok(f) => f,
                    Err(e) => {
                        (gl.DeleteShader)(vs);
                        return Err(e);
                    }
                };
                let program = (gl.CreateProgram)();
                (gl.AttachShader)(program, vs);
                (gl.AttachShader)(program, fs);
                (gl.LinkProgram)(program);
                (gl.DeleteShader)(vs);
                (gl.DeleteShader)(fs);
                let mut ok = 0;
                (gl.GetProgramiv)(program, GL_LINK_STATUS, &mut ok);
                if ok == 0 {
                    (gl.DeleteProgram)(program);
                    return Err(err("the layer program did not link"));
                }
                let mut vao = 0;
                (gl.GenVertexArrays)(1, &mut vao);
                let loc = |n: &str| (gl.GetUniformLocation)(program, n.as_ptr().cast());
                LayerProgram { program, vao, dst: loc("dst\0"), src: loc("src\0"), alpha: loc("alpha\0"), tex: loc("tex\0") }
            };
            self.layer = Some(made);
        }
        self.layer.as_ref().ok_or_else(|| err("no layer program"))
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
    /// `dst_w` × `dst_h` canvas), stretched to it, with `opacity` (0…1) over what is there.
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
        place: Rect,
        opacity: f32,
    ) -> Result<(), GlError> {
        let (d, s) = layer_coords(dst_w, dst_h, place, src_w, src_h, crop);
        let (program, vao, ud, us, ua, ut) = {
            let p = self.layer_program()?;
            (p.program, p.vao, p.dst, p.src, p.alpha, p.tex)
        };
        // SAFETY: the context is current; the textures, framebuffer, program and vertex array are ours.
        unsafe {
            let gl = &self.gl;
            (gl.BindFramebuffer)(GL_FRAMEBUFFER, self.draw_fbo);
            (gl.FramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, dst, 0);
            if (gl.CheckFramebufferStatus)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                (gl.BindFramebuffer)(GL_FRAMEBUFFER, 0);
                return Err(err("incomplete framebuffer"));
            }
            (gl.Viewport)(0, 0, dst_w as GLsizei, dst_h as GLsizei);
            (gl.UseProgram)(program);
            (gl.Uniform4f)(ud, d[0], d[1], d[2], d[3]);
            (gl.Uniform4f)(us, s[0], s[1], s[2], s[3]);
            (gl.Uniform1f)(ua, opacity.clamp(0.0, 1.0));
            (gl.Uniform1i)(ut, 0);
            (gl.ActiveTexture)(GL_TEXTURE0);
            (gl.BindTexture)(GL_TEXTURE_2D, src);
            (gl.Enable)(GL_BLEND);
            (gl.BlendFuncSeparate)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            (gl.BindVertexArray)(vao);
            (gl.DrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
            (gl.BindVertexArray)(0);
            (gl.Disable)(GL_BLEND);
            (gl.BindTexture)(GL_TEXTURE_2D, 0);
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
            (self.gl.BindTexture)(GL_TEXTURE_2D, 0);
        }
        tex
    }

    pub fn delete_texture(&self, tex: GLuint) {
        // SAFETY: the context is current; tex is one of ours.
        unsafe { (self.gl.DeleteTextures)(1, &tex) };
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
    /// way, so the image is not flipped.
    pub fn blit(&self, src: GLuint, src_w: u32, src_h: u32, crop: Option<Rect>, dst: GLuint, dst_w: u32, dst_h: u32) -> Result<(), GlError> {
        let r = crop.and_then(|c| c.clipped(src_w, src_h)).unwrap_or(Rect { x: 0, y: 0, width: src_w, height: src_h });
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
        // SAFETY: the handles are ours and current on this thread; nothing uses them after this. A shared context
        // leaves the display to its root (ending it would end the root's context too).
        unsafe {
            (self.gl.DeleteFramebuffers)(1, &self.read_fbo);
            (self.gl.DeleteFramebuffers)(1, &self.draw_fbo);
            (self.egl.make_current)(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            (self.egl.destroy_context)(self.display, self.context);
            if self.owns_display {
                (self.egl.terminate)(self.display);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_are_placed_in_device_coordinates_without_flipping() {
        // a 1920 × 1080 canvas, a layer in its right half from a 640 × 360 source's left half
        let (d, s) =
            layer_coords(1920, 1080, Rect { x: 960, y: 0, width: 960, height: 540 }, 640, 360, Some(Rect { x: 0, y: 0, width: 320, height: 360 }));
        assert_eq!(d, [0.0, -1.0, 1.0, 0.0], "row 0 (the top) is device -1: nothing is flipped");
        assert_eq!(s, [0.0, 0.0, 0.5, 1.0]);
        // no crop: the whole source; a crop past the edge is clipped
        let (_, s) = layer_coords(100, 100, Rect { x: 0, y: 0, width: 100, height: 100 }, 200, 100, None);
        assert_eq!(s, [0.0, 0.0, 1.0, 1.0]);
        let (_, s) =
            layer_coords(100, 100, Rect { x: 0, y: 0, width: 100, height: 100 }, 200, 100, Some(Rect { x: 100, y: 50, width: 500, height: 500 }));
        assert_eq!(s, [0.5, 0.5, 1.0, 1.0]);
    }

    /// One pixel of a BGRA read-back, as (b, g, r).
    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> (u8, u8, u8) {
        let i = ((y * w + x) * 4) as usize;
        (buf[i], buf[i + 1], buf[i + 2])
    }

    fn solid(w: u32, h: u32, bgra: [u8; 4]) -> Vec<u8> {
        bgra.iter().copied().cycle().take((w * h * 4) as usize).collect()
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
        root.draw_layer(tex, 16, 16, None, canvas, 64, 32, Rect { x: 32, y: 0, width: 32, height: 32 }, 1.0).unwrap();
        root.draw_layer(tex, 16, 16, None, canvas, 64, 32, Rect { x: 0, y: 0, width: 16, height: 16 }, 0.5).unwrap();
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
}
