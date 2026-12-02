//! The still pictures a scene shows (a picture the person picks, a name tag the app draws), written as the engine
//! reads them: a private raw file (`KCI1`, width and height as little-endian u32, then RGBA with straight alpha, rows
//! top to bottom). Each file is named after what it shows (the picture's path, size and change time; the name
//! tag's texts), so a scene previewed again and again decodes or draws it once.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cast_core::{tr, trf};
use gtk::prelude::*;
use gtk::{cairo, gdk};

/// The largest picture the engine takes.
const MAX: (u32, u32) = (7680, 4320);
/// A name tag's size on the 1920 × 1080 canvas (the design's 245 × 43 on the 760 px stage).
pub const TAG: (u32, u32) = (620, 110);

/// Where the files are kept (tests keep theirs in a folder of their own, never in the person's home).
fn dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("kalango-cast-camadas-{}", std::process::id()));
    }
    gtk::glib::user_data_dir().join("kalango").join("cast").join("camadas")
}

fn named(key: impl Hash, ext: &str) -> PathBuf {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    dir().join(format!("{:016x}.{ext}", h.finish()))
}

/// Writes a picture in the engine's raw format at `path` (privately: written aside, then put in place).
pub fn write_kci(path: &Path, width: u32, height: u32, rgba: &[u8]) -> std::io::Result<()> {
    if rgba.len() != width as usize * height as usize * 4 {
        return Err(std::io::Error::other("wrong length"));
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(b"KCI1")?;
    f.write_all(&width.to_le_bytes())?;
    f.write_all(&height.to_le_bytes())?;
    f.write_all(rgba)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// The engine's file for the picture at `path` (decoded the first time, kept for the next ones).
pub fn picture(path: &Path) -> Result<PathBuf, String> {
    let meta = std::fs::metadata(path).map_err(|e| trf("{file}: {why}", &[("file", path.display().to_string()), ("why", e.to_string())]))?;
    let changed = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos());
    let out = named(("picture", path, meta.len(), changed), "kci");
    if out.is_file() {
        return Ok(out);
    }
    let tex = gdk::Texture::from_filename(path)
        .map_err(|e| trf("{file} is not a picture: {why}", &[("file", path.display().to_string()), ("why", e.to_string())]))?;
    let (w, h) = (tex.width() as u32, tex.height() as u32);
    if w == 0 || h == 0 || w > MAX.0 || h > MAX.1 {
        return Err(trf("A picture can be at most {w} × {h}", &[("w", MAX.0.to_string()), ("h", MAX.1.to_string())]));
    }
    let mut d = gdk::TextureDownloader::new(&tex);
    d.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = d.download_bytes();
    let row = w as usize * 4;
    let mut rgba = Vec::with_capacity(row * h as usize);
    for y in 0..h as usize {
        rgba.extend_from_slice(&bytes[y * stride..y * stride + row]);
    }
    write_kci(&out, w, h, &rgba).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The engine's file for a name tag (drawn the first time): a dark band with the accent's bar, the name and, under
/// it, the subtitle — the design's "Rodapé com nome".
pub fn name_tag(title: &str, subtitle: &str) -> Result<PathBuf, String> {
    let out = named(("name-tag", 2, title, subtitle), "kci");
    if out.is_file() {
        return Ok(out);
    }
    let rgba = draw_name_tag(title, subtitle).map_err(|e| e.to_string())?;
    write_kci(&out, TAG.0, TAG.1, &rgba).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The name tag's pixels (RGBA, straight alpha).
pub fn draw_name_tag(title: &str, subtitle: &str) -> Result<Vec<u8>, cairo::Error> {
    let (w, h) = (TAG.0 as i32, TAG.1 as i32);
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h)?;
    {
        let cr = cairo::Context::new(&surface)?;
        // the band (#1c1d23, slightly see-through) with rounded corners
        let r = 10.0;
        let (fw, fh) = (f64::from(w), f64::from(h));
        let pi = std::f64::consts::PI;
        cr.new_sub_path();
        cr.arc(fw - r, r, r, -pi / 2.0, 0.0);
        cr.arc(fw - r, fh - r, r, 0.0, pi / 2.0);
        cr.arc(r, fh - r, r, pi / 2.0, pi);
        cr.arc(r, r, r, pi, 1.5 * pi);
        cr.close_path();
        cr.set_source_rgba(0.110, 0.114, 0.137, 0.92);
        cr.fill()?;
        // the accent's bar
        cr.rectangle(14.0, 16.0, 6.0, fh - 32.0);
        cr.set_source_rgb(0.647, 0.631, 0.886);
        cr.fill()?;
        // a long text gets smaller until it fits the band
        let room = fw - 36.0 - 20.0;
        let fit = |cr: &cairo::Context, text: &str, size: f64| {
            cr.set_font_size(size);
            let wide = cr.text_extents(text).map(|e| e.x_advance()).unwrap_or(0.0);
            if wide > room {
                cr.set_font_size((size * room / wide).max(8.0));
            }
        };
        cr.select_font_face("Inter", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
        fit(&cr, title, 32.0);
        cr.set_source_rgb(0.886, 0.886, 0.902);
        cr.move_to(36.0, 48.0);
        cr.show_text(title)?;
        cr.select_font_face("Inter", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        fit(&cr, subtitle, 24.0);
        cr.set_source_rgb(0.557, 0.561, 0.600);
        cr.move_to(36.0, 86.0);
        cr.show_text(subtitle)?;
    }
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.data().map_err(|_| cairo::Error::SurfaceFinished)?;
    Ok(straight_rgba(&data, stride, TAG.0, TAG.1))
}

/// Cairo's pixels (premultiplied, native-endian ARGB) as RGBA with straight alpha.
pub fn straight_rgba(data: &[u8], stride: usize, width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height as usize {
        for x in 0..width as usize {
            let p = u32::from_ne_bytes(data[y * stride + x * 4..y * stride + x * 4 + 4].try_into().unwrap_or([0; 4]));
            let (a, r, g, b) = ((p >> 24) & 0xff, (p >> 16) & 0xff, (p >> 8) & 0xff, p & 0xff);
            let un = |c: u32| (c * 255 + a / 2).checked_div(a).map_or(0, |v| v.min(255) as u8);
            out.extend_from_slice(&[un(r), un(g), un(b), a as u8]);
        }
    }
    out
}

/// What the person reads for a picture's file.
pub fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| tr("Picture").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raw_picture_is_the_header_and_the_pixels_privately() {
        let dir = std::env::temp_dir().join(format!("kci-test-{}", std::process::id()));
        let p = dir.join("a.kci");
        write_kci(&p, 2, 1, &[255, 0, 0, 255, 0, 0, 255, 128]).unwrap();
        let b = std::fs::read(&p).unwrap();
        assert_eq!(&b[..4], b"KCI1");
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(b[8..12].try_into().unwrap()), 1);
        assert_eq!(&b[12..], &[255, 0, 0, 255, 0, 0, 255, 128]);
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(write_kci(&p, 2, 2, &[0; 8]).is_err(), "the pixels must be width × height");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn premultiplied_pixels_come_back_straight() {
        // half-transparent pure red, premultiplied: a = 128, r = 128
        let p: u32 = (128 << 24) | (128 << 16);
        let rgba = straight_rgba(&p.to_ne_bytes(), 4, 1, 1);
        assert_eq!(rgba, vec![255, 0, 0, 128]);
        assert_eq!(straight_rgba(&0u32.to_ne_bytes(), 4, 1, 1), vec![0, 0, 0, 0]);
    }

    #[test]
    fn a_name_tag_is_a_band_with_its_texts_and_clear_corners() {
        let rgba = draw_name_tag("Marina Duarte", "Oficina de Rust · episódio 42").unwrap();
        assert_eq!(rgba.len(), (TAG.0 * TAG.1 * 4) as usize);
        let at = |x: u32, y: u32| &rgba[((y * TAG.0 + x) * 4) as usize..((y * TAG.0 + x) * 4 + 4) as usize];
        assert_eq!(at(0, 0)[3], 0, "the rounded corner is clear");
        assert!(at(300, 100)[3] > 200, "the band is (almost) opaque");
        assert!(at(16, 55)[2] > 200, "the accent's bar");
        // the name's letters are lighter than the band
        let light = (36..400).any(|x| at(x, 36)[0] > 200);
        assert!(light, "the name is drawn");
    }
}
