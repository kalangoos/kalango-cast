//! The still pictures a scene shows (a picture the person picks, a name tag the app draws), written as the engine
//! reads them: a private raw file (`KCI1`, width and height as little-endian u32, then RGBA with straight alpha, rows
//! top to bottom). Each file is named after what it shows (the picture's path, size and change time; the name
//! tag's texts), so a scene previewed again and again decodes or draws it once.
//!
//! A picture the person picks is read off the window's thread ([`prepare`]): its size is read from the file's header
//! first, so one too large is refused, with its size, before anything is decoded; a file that cannot be shown is
//! remembered (as long as it does not change) and never read again.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cast_core::clock::Spoken;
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
    write_picture(path, &cast_core::picture::encode(width, height, &[]), rgba)
}

/// A picture's file: its header and its pixels, private and put in place whole.
fn write_picture(path: &Path, header: &[u8], rgba: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
    f.write_all(header)?;
    f.write_all(rgba)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// A picture file as it is now: its path, length and change time (a changed file is another picture).
type FileKey = (PathBuf, u64, Option<u128>);

/// The pictures that could not be shown, by file as it was, and why (read once: a bad or huge file is not read again).
static REFUSED: std::sync::Mutex<Vec<(FileKey, String)>> = std::sync::Mutex::new(Vec::new());

fn refused() -> std::sync::MutexGuard<'static, Vec<(FileKey, String)>> {
    REFUSED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The picture at `path` as it is now, and where its engine file goes (or why it cannot be read: a missing file).
fn file_key(path: &Path) -> Result<(FileKey, PathBuf), String> {
    let meta = std::fs::metadata(path).map_err(|e| trf("{file}: {why}", &[("file", path.display().to_string()), ("why", e.to_string())]))?;
    let changed = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos());
    let out = named(("picture", path, meta.len(), changed), "kci");
    Ok(((path.to_path_buf(), meta.len(), changed), out))
}

/// The file's name in quotes, as an error says it (its folders are long and say nothing of what is wrong).
fn quoted_name(path: &Path) -> String {
    format!("“{}”", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string()))
}

/// Whether the picture at `path` can be decoded: its size, read from its header (nothing decoded), is in the engine's
/// bounds. A file whose header says no size is not a picture this app reads.
fn check_header(path: &Path) -> Result<(), String> {
    let file = quoted_name(path);
    let Some((_, w, h)) = gtk::gdk_pixbuf::Pixbuf::file_info(path) else {
        return Err(trf("{file} is not a picture this app can read", &[("file", file)]));
    };
    if w <= 0 || h <= 0 || w as u32 > MAX.0 || h as u32 > MAX.1 {
        return Err(trf(
            "{file} is {pw} × {ph} pixels: a picture can be at most {w} × {h}",
            &[("file", file), ("pw", w.to_string()), ("ph", h.to_string()), ("w", MAX.0.to_string()), ("h", MAX.1.to_string())],
        ));
    }
    Ok(())
}

/// The engine's file for the picture at `path` now, without waiting: Some once it is decoded, None while it still has
/// to be ([`prepare`]), or why it cannot be shown (remembered, or what its header says).
pub fn picture_ready(path: &Path) -> Result<Option<PathBuf>, String> {
    let (key, out) = file_key(path)?;
    if let Some((_, why)) = refused().iter().find(|(k, _)| *k == key) {
        return Err(why.clone());
    }
    if out.is_file() {
        return Ok(Some(out));
    }
    if let Err(why) = check_header(path) {
        refused().push((key, why.clone()));
        return Err(why);
    }
    Ok(None)
}

thread_local! {
    /// The pictures being decoded now (each once however often it is asked for), and who is told when one is done.
    static PREPARING: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    static ON_READY: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// Who is told, on the window's thread, each time a picture read by [`prepare_in_background`] is done.
pub fn on_ready(f: impl Fn() + 'static) {
    ON_READY.with(|r| *r.borrow_mut() = Some(Box::new(f)));
}

/// Whether a picture is being read now.
pub fn preparing() -> bool {
    PREPARING.with(|p| !p.borrow().is_empty())
}

/// Reads the picture at `path` into its engine file on a thread of its own (the window never waits for a decode);
/// `done` gets the outcome on the window's thread.
pub fn prepare(path: PathBuf, done: impl FnOnce(Result<PathBuf, String>) + 'static) {
    let (tx, rx) = async_channel::bounded(1);
    let p = path.clone();
    let spawned = std::thread::Builder::new().name("cast-picture".into()).spawn(move || {
        let _ = tx.send_blocking(picture(&p));
    });
    if let Err(e) = spawned {
        done(Err(e.to_string()));
        return;
    }
    gtk::glib::MainContext::default().spawn_local(async move {
        let r = rx.recv().await.unwrap_or_else(|_| Err(tr("The picture could not be read").to_string()));
        done(r);
    });
}

/// As [`prepare`] for a picture a scene needs now and that is not decoded yet: read once however often it is asked
/// for; [`on_ready`]'s hook is told when it is done.
pub fn prepare_in_background(path: &Path) {
    let new = PREPARING.with(|p| {
        let mut p = p.borrow_mut();
        let new = !p.iter().any(|q| q == path);
        if new {
            p.push(path.to_path_buf());
        }
        new
    });
    if !new {
        return;
    }
    let p = path.to_path_buf();
    prepare(path.to_path_buf(), move |_| {
        PREPARING.with(|list| list.borrow_mut().retain(|q| *q != p));
        ON_READY.with(|r| {
            if let Some(f) = r.borrow().as_ref() {
                f();
            }
        });
    });
}

/// The engine's file for the picture at `path` (decoded the first time, kept for the next ones). Its size is checked
/// from its header before anything is decoded; a file that cannot be shown is remembered. It blocks while it decodes:
/// the window calls [`prepare`] instead.
pub fn picture(path: &Path) -> Result<PathBuf, String> {
    let (key, out) = file_key(path)?;
    match picture_ready(path) {
        Ok(Some(out)) => return Ok(out),
        Ok(None) => {}
        Err(why) => return Err(why),
    }
    let decoded = decode(path, &out);
    if let Err(why) = &decoded {
        refused().push((key, why.clone()));
    }
    decoded
}

/// Decodes the picture at `path` (its header already checked) into the engine's file `out`.
fn decode(path: &Path, out: &Path) -> Result<PathBuf, String> {
    let tex = gdk::Texture::from_filename(path)
        .map_err(|e| trf("{file} is not a picture: {why}", &[("file", quoted_name(path)), ("why", e.to_string())]))?;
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
    write_kci(out, w, h, &rgba).map_err(|e| e.to_string())?;
    Ok(out.to_path_buf())
}

/// The side of a colour layer's picture: tiny (stretched to the layer's place on the GPU, a solid colour stays solid),
/// so a colour costs 256 bytes and one upload, whatever its size on the canvas.
pub const COLOUR_SIDE: u32 = 8;

/// The engine's file for a solid colour (written the first time): [`COLOUR_SIDE`] square, every pixel `rgba`.
pub fn colour(rgba: [u8; 4]) -> Result<PathBuf, String> {
    let out = named(("colour", 1, rgba), "kci");
    if out.is_file() {
        return Ok(out);
    }
    let pixels: Vec<u8> = rgba.iter().copied().cycle().take((COLOUR_SIDE * COLOUR_SIDE * 4) as usize).collect();
    write_kci(&out, COLOUR_SIDE, COLOUR_SIDE, &pixels).map_err(|e| e.to_string())?;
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

/// The captions' lines: what `text` takes, wrapped at spaces to lines at most `width` wide as `measure` says (a word
/// wider than a line cut where it must). When it takes more than `max_lines`, its end is kept (what was said last),
/// after "…".
pub fn wrap_tail(text: &str, width: f64, max_lines: usize, measure: impl Fn(&str) -> f64) -> Vec<String> {
    let max_lines = max_lines.max(1);
    // the words, a word wider than a line cut into pieces that fit
    let mut words: Vec<String> = Vec::new();
    for w in text.split_whitespace() {
        let mut piece = String::new();
        for c in w.chars() {
            piece.push(c);
            if measure(&piece) > width && piece.chars().count() > 1 {
                piece.pop();
                words.push(std::mem::take(&mut piece));
                piece.push(c);
            }
        }
        if !piece.is_empty() {
            words.push(piece);
        }
    }
    let join = |ws: &[String]| ws.join(" ");
    // from the start: all of it, when it fits
    let mut lines: Vec<String> = Vec::new();
    let mut start = 0;
    for i in 1..=words.len() {
        if i - start > 1 && measure(&join(&words[start..i])) > width {
            lines.push(join(&words[start..i - 1]));
            start = i - 1;
        }
    }
    if start < words.len() {
        lines.push(join(&words[start..]));
    }
    if lines.len() <= max_lines {
        return lines;
    }
    // from the end: the last lines full, the first one after "…"
    let mut back: Vec<String> = Vec::new();
    let mut end = words.len();
    while back.len() < max_lines && end > 0 {
        let mut first = end - 1;
        while first > 0 {
            let candidate = join(&words[first - 1..end]);
            let shown = if back.len() + 1 == max_lines { format!("…{candidate}") } else { candidate };
            if measure(&shown) > width {
                break;
            }
            first -= 1;
        }
        back.push(join(&words[first..end]));
        end = first;
    }
    back.reverse();
    if end > 0 {
        if let Some(l) = back.first_mut() {
            *l = format!("…{l}");
        }
    }
    back
}

/// The captions' text size (px), lines and band for a `width` × `height` picture at `size` px: at most two lines, as
/// many as its height holds; a picture too low for one line at that size gets a smaller text.
pub fn caption_metrics(height: f64, size: f64) -> (f64, usize) {
    // line height 1.25, the band 0.42 of the size above and under the text
    let fits = |f: f64| ((height - 0.84 * f) / (1.25 * f)).floor();
    if fits(size) >= 1.0 {
        (size, fits(size).min(2.0) as usize)
    } else {
        ((height / 2.09).max(4.0), 1)
    }
}

/// The captions as the engine shows them in a layer's place: `lines` (already wrapped, none: nothing) at `size` px,
/// centred in a `width` × `height` picture, white (Inter Medium) on the design's dark band (#0b0c10) or outlined, at
/// its bottom (at its top: [`CaptionStyle::Top`]); word by word, the last word on the design's accent (#a5a1e2, the
/// newest one said); the rest transparent. RGBA, straight alpha.
///
/// [`CaptionStyle::Top`]: crate::scenes::CaptionStyle::Top
pub fn draw_captions(lines: &[String], width: u32, height: u32, size: f64, style: crate::scenes::CaptionStyle) -> Result<Vec<u8>, cairo::Error> {
    use crate::scenes::CaptionStyle;
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, width as i32, height as i32)?;
    if !lines.is_empty() {
        let cr = cairo::Context::new(&surface)?;
        cr.select_font_face("Inter Medium", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
        cr.set_font_size(size);
        let (fw, fh) = (f64::from(width), f64::from(height));
        let (line_h, pad_v, pad_h) = (1.25 * size, 0.42 * size, 0.8 * size);
        let widths: Vec<f64> = lines.iter().map(|l| cr.text_extents(l).map(|e| e.x_advance()).unwrap_or(0.0)).collect();
        let wide = widths.iter().copied().fold(0.0, f64::max);
        let block_h = lines.len() as f64 * line_h + 2.0 * pad_v;
        // the block at the bottom of the place, or at its top
        let (top, bottom) = if style == CaptionStyle::Top { (0.0, block_h.min(fh)) } else { ((fh - block_h).max(0.0), fh) };
        let band_w = (wide + 2.0 * pad_h).min(fw);
        if style != CaptionStyle::Outline {
            cr.rectangle(((fw - band_w) / 2.0).round(), top.round(), band_w.round(), (bottom - top).round());
            cr.set_source_rgb(0.043, 0.047, 0.063);
            cr.fill()?;
        }
        // word by word: the newest word (the last one shown) on the accent, as the design's sample marks it
        if style == CaptionStyle::WordByWord {
            if let (Some(last), Some(w)) = (lines.last(), widths.last()) {
                let word = last.rsplit(' ').next().unwrap_or(last);
                let before = &last[..last.len() - word.len()];
                let x0 = ((fw - w) / 2.0).max(0.0) + cr.text_extents(before).map(|e| e.x_advance()).unwrap_or(0.0);
                let ww = cr.text_extents(word).map(|e| e.x_advance()).unwrap_or(0.0);
                let y0 = top + pad_v + (lines.len() - 1) as f64 * line_h;
                let r = 0.12 * size;
                let (x, y, w, h) = (x0 - 0.2 * size, y0 + 0.04 * size, ww + 0.4 * size, line_h - 0.08 * size);
                cr.new_sub_path();
                cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
                cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
                cr.arc(x + r, y + h - r, r, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
                cr.arc(x + r, y + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
                cr.close_path();
                cr.set_source_rgb(0.647, 0.631, 0.886);
                cr.fill()?;
            }
        }
        // each line centred, its baseline where the font's ascent puts it in its line
        let ascent = cr.font_extents().map(|e| e.ascent()).unwrap_or(size * 0.9);
        let descent = cr.font_extents().map(|e| e.descent()).unwrap_or(size * 0.25);
        let lead = (line_h - ascent - descent) / 2.0;
        for (k, (l, w)) in lines.iter().zip(&widths).enumerate() {
            let x = ((fw - w) / 2.0).max(0.0);
            let y = top + pad_v + k as f64 * line_h + lead + ascent;
            cr.move_to(x, y);
            if style == crate::scenes::CaptionStyle::Outline {
                cr.text_path(l);
                cr.set_source_rgb(0.043, 0.047, 0.063);
                cr.set_line_width(0.16 * size);
                cr.set_line_join(cairo::LineJoin::Round);
                cr.stroke_preserve()?;
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.fill()?;
            } else if style == CaptionStyle::WordByWord && k + 1 == lines.len() {
                // the newest word dark on its accent
                let word = l.rsplit(' ').next().unwrap_or(l);
                let before = &l[..l.len() - word.len()];
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.show_text(before)?;
                cr.set_source_rgb(0.110, 0.114, 0.141);
                cr.show_text(word)?;
            } else {
                cr.set_source_rgb(1.0, 1.0, 1.0);
                cr.show_text(l)?;
            }
        }
    }
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.data().map_err(|_| cairo::Error::SurfaceFinished)?;
    Ok(straight_rgba(&data, stride, width, height))
}

/// The captions `text` (None: nothing) drawn for a `width` × `height` picture at `size` px in `style` and written where
/// the engine reads it, `path` (privately, put in place whole).
/// With the words goes when they were said, in the same file (what may go out is told by it).
pub fn write_captions(
    path: &Path,
    words: Option<(&str, Spoken)>,
    width: u32,
    height: u32,
    size: f64,
    style: crate::scenes::CaptionStyle,
) -> Result<(), String> {
    let (rgba, shows) = caption_picture(words.map(|(t, _)| t), width, height, size, style)?;
    let spoken = words.filter(|_| shows).map(|(_, spoken)| spoken);
    write_picture(path, &cast_core::picture::captions_header(width, height, spoken), &rgba).map_err(|e| e.to_string())
}

/// The captions' picture [`write_captions`] writes for `text` (None: nothing), and whether it shows any words: wrapped to
/// the picture's width, at most the lines its height holds ([`caption_metrics`]).
pub fn caption_picture(
    text: Option<&str>,
    width: u32,
    height: u32,
    size: f64,
    style: crate::scenes::CaptionStyle,
) -> Result<(Vec<u8>, bool), String> {
    let (font, max_lines) = caption_metrics(f64::from(height), size);
    let lines = match text {
        Some(t) => {
            let measure =
                cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).and_then(|s| cairo::Context::new(&s)).map_err(|e| e.to_string())?;
            measure.select_font_face("Inter Medium", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
            measure.set_font_size(font);
            let room = f64::from(width) - 1.6 * font;
            wrap_tail(t, room.max(font), max_lines, |s| measure.text_extents(s).map(|e| e.x_advance()).unwrap_or(0.0))
        }
        None => Vec::new(),
    };
    let rgba = draw_captions(&lines, width, height, font, style).map_err(|e| e.to_string())?;
    Ok((rgba, !lines.is_empty()))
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

    fn crc32(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }

    /// A PNG's signature and header only (no pixels): what its size says is all that is read of it.
    fn png_header(w: u32, h: u32) -> Vec<u8> {
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        // the start of its pixels (a reader learns the size when it gets there), then the end
        for (kind, data) in [(&b"IDAT"[..], &[0x78u8, 0x9c, 0x03, 0x00][..]), (&b"IEND"[..], &[][..])] {
            let mut chunk = kind.to_vec();
            chunk.extend_from_slice(data);
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&crc32(&chunk).to_be_bytes());
        }
        out
    }

    /// The critic's 12000 × 9000 picture froze the window ~1 s and took 220 MB to be refused with no word of its size:
    /// now its header is read (nothing decoded), it is refused with its size, and the refusal is remembered while the
    /// file does not change; one in bounds is read; a file that is no picture says so.
    #[test]
    fn a_huge_picture_is_refused_from_its_header_with_its_size_and_remembered() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-huge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let huge = dir.join("enorme.png");
        std::fs::write(&huge, png_header(12000, 9000)).unwrap();
        let t = std::time::Instant::now();
        let e = picture_ready(&huge).unwrap_err();
        assert!(t.elapsed() < std::time::Duration::from_millis(200), "only the header read: {:?}", t.elapsed());
        let want = trf(
            "{file} is {pw} × {ph} pixels: a picture can be at most {w} × {h}",
            &[("file", "“enorme.png”".to_string()), ("pw", "12000".into()), ("ph", "9000".into()), ("w", "7680".into()), ("h", "4320".into())],
        );
        assert_eq!(e, want);
        assert_eq!(picture(&huge).unwrap_err(), want, "the same, without decoding");
        assert!(refused().iter().any(|((p, _, _), _)| *p == huge), "remembered");
        // a picture in bounds (a real one, 4 × 2): not decoded yet, then read into the engine's file
        let small = dir.join("small.png");
        let pb = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 4, 2).unwrap();
        pb.fill(0xff00_00ff);
        pb.savev(&small, "png", &[]).unwrap();
        assert_eq!(picture_ready(&small), Ok(None), "to be read");
        let kci = picture(&small).unwrap();
        assert_eq!(picture_ready(&small), Ok(Some(kci)), "read once, then ready");
        // a file that is no picture
        let text = dir.join("nota.png");
        std::fs::write(&text, "not a picture").unwrap();
        assert!(picture_ready(&text).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
    fn captions_wrap_to_two_lines_and_keep_what_was_said_last() {
        // a character is 1 wide here
        let m = |s: &str| s.chars().count() as f64;
        assert_eq!(wrap_tail("e o borrow checker", 40.0, 2, m), ["e o borrow checker"]);
        assert_eq!(wrap_tail("e o borrow checker garante isso", 20.0, 2, m), ["e o borrow checker", "garante isso"]);
        // more than two lines: the end, after "…", every line within the width
        let long = "então o compilador sabe quanto tempo cada referência vive e o borrow checker garante isso";
        let lines = wrap_tail(long, 30.0, 2, m);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with('…') && lines[1].ends_with("garante isso"), "{lines:?}");
        assert!(lines.iter().all(|l| m(l) <= 30.0), "{lines:?}");
        // a word wider than a line is cut where it must
        assert_eq!(wrap_tail("abcdefghij", 4.0, 3, m), ["abcd", "efgh", "ij"]);
        assert!(wrap_tail("   ", 10.0, 2, m).is_empty());
        // two lines when the place holds them; one, smaller, in a low one
        assert_eq!(caption_metrics(180.0, 36.0), (36.0, 2));
        assert_eq!(caption_metrics(80.0, 36.0), (36.0, 1));
        let (f, n) = caption_metrics(40.0, 36.0);
        assert!(n == 1 && f < 20.0, "{f}");
    }

    #[test]
    fn captions_are_white_on_the_dark_band_at_the_bottom_and_clear_elsewhere() {
        let (w, h) = (800u32, 180u32);
        let lines = vec!["e o borrow checker".to_string()];
        let rgba = draw_captions(&lines, w, h, 36.0, crate::scenes::CaptionStyle::Band).unwrap();
        let at = |x: u32, y: u32| &rgba[((y * w + x) * 4) as usize..((y * w + x) * 4 + 4) as usize];
        assert_eq!(at(400, 10)[3], 0, "over the band: clear (the video shows)");
        assert_eq!(at(400, 175), [11, 12, 16, 255], "the band, #0b0c10, opaque");
        assert_eq!(at(5, 175)[3], 0, "the band is as wide as the text, centred");
        let white = (0..w).any(|x| (130..170).any(|y| at(x, y)[..3] == [255, 255, 255]));
        assert!(white, "the text is white");
        // nothing to say: all clear; outlined: no band
        assert!(draw_captions(&[], w, h, 36.0, crate::scenes::CaptionStyle::Band).unwrap().chunks(4).all(|p| p[3] == 0));
        let outlined = draw_captions(&lines, w, h, 36.0, crate::scenes::CaptionStyle::Outline).unwrap();
        assert_eq!(outlined[((175 * w + 400) * 4 + 3) as usize], 0, "no band under an outline");
    }

    /// At the top: the band at the top of the place, clear under it. Word by word: the band, and the newest word (the
    /// last one) on the accent with dark letters; the words before it white.
    #[test]
    fn captions_at_the_top_and_word_by_word() {
        let (w, h) = (800u32, 180u32);
        let lines = vec!["e o borrow checker".to_string()];
        let top = draw_captions(&lines, w, h, 36.0, crate::scenes::CaptionStyle::Top).unwrap();
        let at = |rgba: &[u8], x: u32, y: u32| [0, 1, 2, 3].map(|k| rgba[((y * w + x) * 4 + k) as usize]);
        assert_eq!(at(&top, 400, 4), [11, 12, 16, 255], "the band at the top");
        assert_eq!(at(&top, 400, 175)[3], 0, "clear at the bottom");
        let words = draw_captions(&lines, w, h, 36.0, crate::scenes::CaptionStyle::WordByWord).unwrap();
        assert_eq!(at(&words, 400, 175), [11, 12, 16, 255], "on the band, at the bottom");
        let accent = (0..w).filter(|x| (120..178).any(|y| at(&words, *x, y) == [165, 161, 226, 255])).collect::<Vec<_>>();
        let (first, last) = (*accent.first().expect("the accent"), *accent.last().unwrap());
        assert!(first > 400 && last < 640, "the accent is on the last word, right of the middle: {first}..{last}");
        let white_left = (0..first).any(|x| (120..178).any(|y| at(&words, x, y)[..3] == [255, 255, 255]));
        assert!(white_left, "the words before it are white");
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
