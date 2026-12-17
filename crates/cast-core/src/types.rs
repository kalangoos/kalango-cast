//! Types shared by the capture, encode, mux and engine crates.

use std::os::fd::RawFd;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// What to record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A whole monitor, by connector name (`DP-1`, `winit`).
    Monitor { connector: String },
    /// One window, by the compositor's window id.
    Window { id: u64 },
    /// A rectangle of a monitor (in the monitor's physical pixels); recorded as the monitor's stream, cropped on the
    /// GPU before encoding.
    Area { connector: String, x: u32, y: u32, width: u32, height: u32 },
    /// A camera, or any video source PipeWire offers (a virtual camera), by its PipeWire `node.name`: found by that
    /// name when its capture starts (gone: an error, never another camera). It always needs the person's approval.
    Camera { node: String },
    /// A still picture the app made (a background, a name tag): a [`crate::picture`] file at an absolute path, read
    /// once when the scene starts (a changed picture is a new file). Only a scene's layer: it is the person's own
    /// file, so it needs no approval of its own, and the approval of the scene names it.
    Image { path: PathBuf },
    /// A video or sound file of the person's (an absolute path), decoded while the scene runs, from its start again at
    /// its end when `looped`; its sound goes on a track of its own. Only a scene's layer, like a picture: it needs no
    /// approval of its own, the scene's names it.
    Media {
        path: PathBuf,
        #[serde(default)]
        looped: bool,
    },
}

impl Source {
    /// Whether showing it needs the person's approval: everything but a picture of their own (the screen, a window).
    pub fn needs_consent(&self) -> bool {
        !matches!(self, Source::Image { .. } | Source::Media { .. })
    }

    /// Whether it is the person's own file (a picture, a media file): shown only as a layer of a scene.
    pub fn is_file(&self) -> bool {
        matches!(self, Source::Image { .. } | Source::Media { .. })
    }

    pub fn crop(&self) -> Option<Rect> {
        match self {
            Source::Area { x, y, width, height, .. } => Some(Rect { x: *x, y: *y, width: *width, height: *height }),
            _ => None,
        }
    }

    /// Whether an area is one that can be shown as asked: at least [`MIN_AREA_SIDE`] pixels each way and with its far
    /// corner a pixel position (no overflow). Whether it is on its monitor is known only with the monitor's size
    /// ([`Rect::inside`]). Every other source passes. An area that does not pass is refused, never shown as the whole
    /// monitor.
    pub fn check_area(&self) -> Result<(), String> {
        let Some(r) = self.crop() else { return Ok(()) };
        if r.width < MIN_AREA_SIDE || r.height < MIN_AREA_SIDE {
            return Err(crate::i18n::trf(
                "An area of the screen is at least {n}×{n} pixels (this one is {w}×{h})",
                &[("n", MIN_AREA_SIDE.to_string()), ("w", r.width.to_string()), ("h", r.height.to_string())],
            ));
        }
        if r.x.checked_add(r.width).is_none_or(|e| e > MAX_AREA_EDGE) || r.y.checked_add(r.height).is_none_or(|e| e > MAX_AREA_EDGE) {
            return Err(crate::i18n::tr("The area is not on the screen").into());
        }
        Ok(())
    }
}

/// The smallest side of an area of the screen, pixels (a smaller one is refused: a pixel blown up shows nothing).
pub const MIN_AREA_SIDE: u32 = 16;
/// The farthest an area's edge may be, pixels (no screen is wider).
pub const MAX_AREA_EDGE: u32 = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The rectangle clipped to a `width` × `height` frame, with even sizes (4:2:0 video needs them); None if
    /// nothing is left.
    pub fn clipped(&self, width: u32, height: u32) -> Option<Rect> {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let w = self.width.min(width - x) & !1;
        let h = self.height.min(height - y) & !1;
        (w > 0 && h > 0).then_some(Rect { x, y, width: w, height: h })
    }

    /// Whether the rectangle lies wholly on a `width` × `height` frame.
    pub fn inside(&self, width: u32, height: u32) -> bool {
        u64::from(self.x) + u64::from(self.width) <= u64::from(width) && u64::from(self.y) + u64::from(self.height) <= u64::from(height)
    }
}

/// Where a layer goes on a canvas, in its pixels: its corner may be off the canvas on any side (left and top as right
/// and bottom: the canvas cuts what sticks out). Its JSON is a [`Rect`]'s, so every place written before reads the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Place {
    /// Its right edge (one past its last column).
    pub fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    /// Its bottom edge (one past its last row).
    pub fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }
}

impl From<Rect> for Place {
    fn from(r: Rect) -> Place {
        let i = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
        Place { x: i(r.x), y: i(r.y), width: r.width, height: r.height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
}

/// The encoder families, in the order they are preferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderKind {
    /// NVIDIA's hardware encoder (libnvidia-encode, loaded at run time).
    Nvenc,
    /// VA-API hardware encoders (AMD, Intel; libva, loaded at run time).
    Vaapi,
    /// Cisco's OpenH264 binary, downloaded on demand: software, the last resort.
    Openh264,
}

impl EncoderKind {
    pub fn name(&self) -> &'static str {
        match self {
            EncoderKind::Nvenc => "nvenc",
            EncoderKind::Vaapi => "vaapi",
            EncoderKind::Openh264 => "openh264",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "nvenc" => Some(EncoderKind::Nvenc),
            "vaapi" => Some(EncoderKind::Vaapi),
            "openh264" => Some(EncoderKind::Openh264),
            _ => None,
        }
    }
}

/// DRM fourcc codes (linux/drm_fourcc.h) of the formats screencasts come in.
pub mod fourcc {
    const fn code(a: u8, b: u8, c: u8, d: u8) -> u32 {
        a as u32 | (b as u32) << 8 | (c as u32) << 16 | (d as u32) << 24
    }
    /// `[31:0] x:R:G:B 8:8:8:8` little endian: bytes B, G, R, x in memory (PipeWire's BGRx).
    pub const XRGB8888: u32 = code(b'X', b'R', b'2', b'4');
    /// Like XRGB8888 with alpha (PipeWire's BGRA).
    pub const ARGB8888: u32 = code(b'A', b'R', b'2', b'4');
    /// Bytes R, G, B, x (PipeWire's RGBx).
    pub const XBGR8888: u32 = code(b'X', b'B', b'2', b'4');
    pub const ABGR8888: u32 = code(b'A', b'B', b'2', b'4');
    /// Packed 4:2:2, bytes Y0, U, Y1, V (PipeWire's YUY2): what cameras send; turned into XRGB8888 when captured.
    pub const YUYV: u32 = code(b'Y', b'U', b'Y', b'V');
}

/// DRM format modifiers (linux/drm_fourcc.h).
pub mod modifier {
    pub const LINEAR: u64 = 0;
    /// "The producer picks" (implicit modifier).
    pub const INVALID: u64 = 0x00ff_ffff_ffff_ffff;
}

/// One plane of a DMA-BUF frame; the fd belongs to the capture (PipeWire's buffer) and is valid during the call.
#[derive(Clone, Copy, Debug)]
pub struct DmaBufPlane {
    pub fd: RawFd,
    pub offset: u32,
    pub stride: u32,
}

/// A frame that stays in GPU memory: the encoder imports it, no CPU copy.
#[derive(Clone, Copy, Debug)]
pub struct DmaBufFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: &'a [DmaBufPlane],
}

/// A frame in shared memory (the fallback when the compositor cannot give DMA-BUFs).
#[derive(Clone, Copy, Debug)]
pub struct ShmFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub fourcc: u32,
    pub data: &'a [u8],
}

/// A frame that already is a GL texture (a scene's canvas): it means something only in the GL context, or share
/// group, that drew it.
#[derive(Clone, Copy, Debug)]
pub struct TextureFrame {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug)]
pub enum VideoFrame<'a> {
    DmaBuf(DmaBufFrame<'a>),
    Shm(ShmFrame<'a>),
    Texture(TextureFrame),
}

impl VideoFrame<'_> {
    pub fn size(&self) -> (u32, u32) {
        match self {
            VideoFrame::DmaBuf(f) => (f.width, f.height),
            VideoFrame::Shm(f) => (f.width, f.height),
            VideoFrame::Texture(f) => (f.width, f.height),
        }
    }

    pub fn fourcc(&self) -> u32 {
        match self {
            VideoFrame::DmaBuf(f) => f.fourcc,
            VideoFrame::Shm(f) => f.fourcc,
            // the canvas is RGBA8, read as the encoders read BGRx (the GL path samples it, never its bytes)
            VideoFrame::Texture(_) => crate::fourcc::XRGB8888,
        }
    }

    pub fn is_dmabuf(&self) -> bool {
        matches!(self, VideoFrame::DmaBuf(_))
    }
}

/// The two kinds of sound a recording takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioSource {
    /// What the computer plays (the default output's monitor).
    Desktop,
    /// The microphone (the default input).
    Mic,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_are_clipped_to_even_sizes_inside_the_frame() {
        let r = Rect { x: 100, y: 50, width: 801, height: 601 };
        assert_eq!(r.clipped(1920, 1080), Some(Rect { x: 100, y: 50, width: 800, height: 600 }));
        let out = Rect { x: 1900, y: 1000, width: 400, height: 400 };
        assert_eq!(out.clipped(1920, 1080), Some(Rect { x: 1900, y: 1000, width: 20, height: 80 }));
        assert_eq!(Rect { x: 1920, y: 0, width: 10, height: 10 }.clipped(1920, 1080), None);
        assert!(r.inside(1920, 1080) && !out.inside(1920, 1080));
        assert!(Rect { x: 0, y: 0, width: 1920, height: 1080 }.inside(1920, 1080));
        assert!(!Rect { x: u32::MAX, y: 0, width: u32::MAX, height: 1 }.inside(1920, 1080), "no overflow");
    }

    /// An area too small to show anything, or past any screen, is refused with a reason (it is never shown as the
    /// whole monitor); other sources always pass.
    #[test]
    fn an_area_is_refused_when_empty_tiny_or_past_any_screen() {
        let area = |x, y, width, height| Source::Area { connector: "DP-1".into(), x, y, width, height };
        assert_eq!(area(0, 0, 16, 16).check_area(), Ok(()));
        assert_eq!(area(100, 50, 800, 600).check_area(), Ok(()));
        for bad in [area(0, 0, 0, 0), area(0, 0, 1, 1), area(0, 0, 15, 900), area(0, 0, 900, 15)] {
            let e = bad.check_area().unwrap_err();
            assert!(e.contains("16×16"), "{e}");
        }
        for bad in [area(u32::MAX, 0, 16, 16), area(0, u32::MAX - 4, 16, 16), area(70_000, 0, 16, 16)] {
            assert!(bad.check_area().is_err(), "{bad:?}");
        }
        assert_eq!(Source::Monitor { connector: "DP-1".into() }.check_area(), Ok(()));
        assert_eq!(Source::Window { id: 1 }.check_area(), Ok(()));
    }

    #[test]
    fn sources_round_trip_as_json() {
        let s = Source::Area { connector: "DP-1".into(), x: 1, y: 2, width: 3, height: 4 };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(j, r#"{"kind":"area","connector":"DP-1","x":1,"y":2,"width":3,"height":4}"#);
        assert_eq!(serde_json::from_str::<Source>(&j).unwrap(), s);
        assert_eq!(serde_json::from_str::<Source>(r#"{"kind":"window","id":7}"#).unwrap(), Source::Window { id: 7 });
        // a picture: its path as it came
        let image = Source::Image { path: "/home/me/.cache/kalango-cast/tag.kci".into() };
        let j = serde_json::to_string(&image).unwrap();
        assert_eq!(j, r#"{"kind":"image","path":"/home/me/.cache/kalango-cast/tag.kci"}"#);
        assert_eq!(serde_json::from_str::<Source>(&j).unwrap(), image);
        assert!(serde_json::from_str::<Source>(r#"{"kind":"image"}"#).is_err(), "a picture needs its path");
        assert!(!image.needs_consent() && Source::Window { id: 7 }.needs_consent() && s.needs_consent());
        assert_eq!(image.crop(), None);
        // a camera: by its PipeWire node's name, always approved by the person
        let camera = Source::Camera { node: "v4l2_input.pci-0000_30_00.4-usb-0_2.3.1_1.0".into() };
        let j = serde_json::to_string(&camera).unwrap();
        assert_eq!(j, r#"{"kind":"camera","node":"v4l2_input.pci-0000_30_00.4-usb-0_2.3.1_1.0"}"#);
        assert_eq!(serde_json::from_str::<Source>(&j).unwrap(), camera);
        assert!(serde_json::from_str::<Source>(r#"{"kind":"camera","id":3}"#).is_err(), "a camera is named by its node");
        assert!(camera.needs_consent());
        assert_eq!(camera.crop(), None);
    }

    #[test]
    fn fourcc_codes_match_drm() {
        assert_eq!(fourcc::XRGB8888, 0x3432_5258);
        assert_eq!(fourcc::ARGB8888, 0x3432_5241);
        assert_eq!(fourcc::YUYV, 0x5659_5559);
    }
}
