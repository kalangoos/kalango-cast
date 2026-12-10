//! Captions burned into a recording's pictures ("Burn into the video"): where each one was drawn, in each format's
//! canvas, and when, in media time. They are kept next to the recording, in `<file>.legendas-na-imagem.json`, so that a
//! clip cut out of it (the highlights in 9:16) knows them: it covers them where it cuts them, and draws its own, or keeps
//! them where they are whole in it; never two captions at once.
//!
//! The file is JSON lines, appended as the recording goes (a crash keeps what was shown until then). The first line is
//! the recording's: `{"ino": <its file's inode>}` (a file at that name made for another recording is not this one's).
//! Each next line is a change of what a format's canvas shows from then on:
//! `{"t": <media s>, "formato": "16:9", "tela": [w, h], "caixas": [[x, y, w, h], …]}`, boxes in that canvas's pixels
//! (none: no caption from then on). A recording without the file (made before the Cast kept it) says nothing of its
//! captions: a clip cannot know where they are.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Format, Place, Rect};

/// A file bigger than this is not one of ours.
const MAX_FILE: u64 = 64 << 20;

/// A box: x, y, width, height (pixels).
pub type Boxed = [i32; 4];

/// What a format's canvas shows from `t` on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    /// Media time, s.
    pub t: f64,
    #[serde(rename = "formato")]
    pub format: Format,
    /// The canvas's size.
    #[serde(rename = "tela")]
    pub canvas: (u32, u32),
    /// The captions' words, each a box of the canvas (none: no caption).
    #[serde(rename = "caixas")]
    pub boxes: Vec<Boxed>,
}

/// The first line: whose it is.
#[derive(Serialize, Deserialize)]
struct Head {
    ino: u64,
}

/// `<file>.legendas-na-imagem.json` next to the recording.
pub fn sidecar(recording: &Path) -> PathBuf {
    let mut name = recording.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".legendas-na-imagem.json");
    recording.with_file_name(name)
}

/// The first line of the file of the recording whose file is inode `ino`.
pub fn head_line(ino: u64) -> String {
    let mut s = serde_json::to_string(&Head { ino }).unwrap_or_default();
    s.push('\n');
    s
}

/// A change's line.
pub fn line(shown: &Shown) -> String {
    let mut s = serde_json::to_string(shown).unwrap_or_default();
    s.push('\n');
    s
}

/// The box of a picture's pixels that are not clear (RGBA, alpha the 4th byte, straight or premultiplied): x, y, width,
/// height; None when it is all clear.
pub fn words_box(rgba: &[u8], width: u32, height: u32) -> Option<[u32; 4]> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let row_used = |y: usize| rgba[y * w * 4..(y + 1) * w * 4].iter().skip(3).step_by(4).any(|a| *a != 0);
    let top = (0..h).find(|&y| row_used(y))?;
    let bottom = (top..h).rev().find(|&y| row_used(y)).unwrap_or(top);
    let (mut left, mut right) = (w, 0);
    for y in top..=bottom {
        let row = &rgba[y * w * 4..(y + 1) * w * 4];
        // (only what is outside the columns already found is looked at)
        if let Some(x) = (0..left).find(|&x| row[x * 4 + 3] != 0) {
            left = x;
        }
        if let Some(x) = (right.max(left)..w).rev().find(|&x| row[x * 4 + 3] != 0) {
            right = right.max(x);
        }
    }
    Some([left as u32, top as u32, (right + 1 - left) as u32, (bottom + 1 - top) as u32])
}

/// Where `words` (a box of a `picture`-sized picture) lands on a `canvas`-sized canvas when the picture's `crop` (the
/// whole when none) is stretched to `place`, turned by `rotation_deg` around its centre: the box of what it covers
/// there (a turned one: the box around it), cut to the canvas; None when nothing of it is on the canvas.
pub fn on_canvas(words: [u32; 4], picture: (u32, u32), crop: Option<Rect>, place: Place, rotation_deg: f32, canvas: (u32, u32)) -> Option<Boxed> {
    let crop = crop.unwrap_or(Rect { x: 0, y: 0, width: picture.0, height: picture.1 });
    let (cx0, cy0) = (f64::from(crop.x), f64::from(crop.y));
    let (cx1, cy1) = (cx0 + f64::from(crop.width), cy0 + f64::from(crop.height));
    // the words inside what is shown
    let x0 = f64::from(words[0]).max(cx0);
    let y0 = f64::from(words[1]).max(cy0);
    let x1 = f64::from(words[0] + words[2]).min(cx1);
    let y1 = f64::from(words[1] + words[3]).min(cy1);
    if x1 <= x0 || y1 <= y0 || crop.width == 0 || crop.height == 0 {
        return None;
    }
    let sx = f64::from(place.width) / f64::from(crop.width);
    let sy = f64::from(place.height) / f64::from(crop.height);
    let at = |x: f64, y: f64| (f64::from(place.x) + (x - cx0) * sx, f64::from(place.y) + (y - cy0) * sy);
    let corners = [at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1)];
    let corners = if rotation_deg != 0.0 {
        let (mx, my) = (f64::from(place.x) + f64::from(place.width) / 2.0, f64::from(place.y) + f64::from(place.height) / 2.0);
        let (s, c) = f64::from(rotation_deg).to_radians().sin_cos();
        corners.map(|(x, y)| (mx + (x - mx) * c - (y - my) * s, my + (x - mx) * s + (y - my) * c))
    } else {
        corners
    };
    let (mut l, mut t, mut r, mut b) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for (x, y) in corners {
        (l, t, r, b) = (l.min(x), t.min(y), r.max(x), b.max(y));
    }
    // (a turn's rounding never makes a pixel more)
    let (l, t) = ((l + 1e-6).floor().max(0.0), (t + 1e-6).floor().max(0.0));
    let (r, b) = ((r - 1e-6).ceil().min(f64::from(canvas.0)), (b - 1e-6).ceil().min(f64::from(canvas.1)));
    (r > l && b > t).then_some([l as i32, t as i32, (r - l) as i32, (b - t) as i32])
}

/// What a recording's file says of the captions burned into it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    /// Each change, in the order it came.
    pub shown: Vec<Shown>,
}

/// One caption shown: from, to (media s; to is infinite for one shown at the end), the canvas's size, its box.
pub type Span = (f64, f64, (u32, u32), Boxed);

impl Log {
    /// Each caption box `format`'s canvas showed, with when.
    pub fn spans(&self, format: Format) -> Vec<Span> {
        let changes: Vec<&Shown> = self.shown.iter().filter(|s| s.format == format).collect();
        let mut out = Vec::new();
        for (k, s) in changes.iter().enumerate() {
            let until = changes.get(k + 1).map_or(f64::INFINITY, |n| n.t);
            out.extend(s.boxes.iter().filter(|_| until > s.t).map(|b| (s.t, until, s.canvas, *b)));
        }
        out
    }
}

/// The captions burned into `recording`, from its file; None when it has none (a recording made before the Cast kept
/// them), or one that is not this recording's (another inode), not a regular file or not ours. A line cut short (a
/// crash in the middle of it) is left out.
pub fn read(recording: &Path) -> Option<Log> {
    let ino = std::fs::metadata(recording).ok()?.ino();
    let mut f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(sidecar(recording)).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let mut text = String::new();
    f.read_to_string(&mut text).ok()?;
    let mut lines = text.lines();
    let head: Head = serde_json::from_str(lines.next()?).ok()?;
    if head.ino != ino {
        return None;
    }
    Some(Log { shown: lines.filter_map(|l| serde_json::from_str(l).ok()).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The box of what is not clear, in a picture with words in two places; none in a clear one.
    #[test]
    fn the_words_box_holds_every_pixel_that_is_not_clear() {
        let (w, h) = (40u32, 10u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        assert_eq!(words_box(&px, w, h), None);
        for (x, y) in [(5usize, 2usize), (30, 7), (12, 4)] {
            px[(y * w as usize + x) * 4 + 3] = 9;
        }
        assert_eq!(words_box(&px, w, h), Some([5, 2, 26, 6]));
        px[3] = 1;
        assert_eq!(words_box(&px, w, h), Some([0, 0, 31, 8]));
        assert_eq!(words_box(&px[..10], w, h), None, "a picture shorter than its size");
    }

    /// The box lands where the picture is stretched, cut to what of the picture is shown and to the canvas.
    #[test]
    fn a_box_lands_where_its_picture_is_stretched() {
        let place = Place { x: 100, y: 800, width: 1600, height: 180 };
        // a 800 × 90 picture drawn twice as big
        assert_eq!(on_canvas([100, 40, 200, 30], (800, 90), None, place, 0.0, (1920, 1080)), Some([300, 880, 400, 60]));
        // only the right half of the picture shown: what was left of it is not on the canvas
        let half = Some(Rect { x: 400, y: 0, width: 400, height: 90 });
        assert_eq!(on_canvas([100, 40, 200, 30], (800, 90), half, place, 0.0, (1920, 1080)), None);
        assert_eq!(on_canvas([300, 40, 200, 30], (800, 90), half, place, 0.0, (1920, 1080)), Some([100, 880, 400, 60]));
        // sticking out of the canvas: cut to it
        let low = Place { y: 1000, ..place };
        assert_eq!(on_canvas([0, 0, 800, 90], (800, 90), None, low, 0.0, (1920, 1080)), Some([100, 1000, 1600, 80]));
        // turned a quarter: the box around it
        let sq = Place { x: 0, y: 0, width: 100, height: 100 };
        assert_eq!(on_canvas([0, 0, 100, 10], (100, 100), None, sq, 90.0, (1920, 1080)), Some([90, 0, 10, 100]));
    }

    /// Each box with when it was shown, its format's only; the file's lines read back, a torn last one left out, and
    /// another recording's file never taken for this one's.
    #[test]
    fn the_file_is_read_back_for_its_own_recording_only() {
        let d = crate::testing::path("cast-burned");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("a.mp4");
        std::fs::write(&rec, "x").unwrap();
        assert_eq!(read(&rec), None, "no file: nothing known");
        let s = |t: f64, format: Format, boxes: Vec<Boxed>| Shown { t, format, canvas: (1920, 1080), boxes };
        let shown = [
            s(1.0, Format::Landscape, vec![[10, 900, 500, 80]]),
            s(1.0, Format::Vertical, vec![[60, 1500, 900, 200]]),
            s(3.5, Format::Landscape, vec![]),
            s(5.0, Format::Landscape, vec![[20, 900, 400, 80], [20, 20, 100, 40]]),
        ];
        let mut text = head_line(std::fs::metadata(&rec).unwrap().ino());
        shown.iter().for_each(|x| text.push_str(&line(x)));
        text.push_str("{\"t\": 9.0, \"formato\"");
        std::fs::write(sidecar(&rec), &text).unwrap();
        let log = read(&rec).unwrap();
        assert_eq!(log.shown, shown);
        let spans = log.spans(Format::Landscape);
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[0].0, spans[0].1, spans[0].3), (1.0, 3.5, [10, 900, 500, 80]));
        assert!(spans[1..].iter().all(|s| s.0 == 5.0 && s.1.is_infinite()));
        assert_eq!(log.spans(Format::Vertical).len(), 1);
        assert!(log.spans(Format::Square).is_empty());
        // the same name, another recording
        std::fs::remove_file(&rec).unwrap();
        std::fs::write(&rec, "y").unwrap();
        let other = d.join("b");
        std::fs::write(&other, "z").unwrap();
        if std::fs::metadata(&rec).unwrap().ino() != std::fs::metadata(&other).unwrap().ino() {
            std::fs::write(sidecar(&rec), head_line(std::fs::metadata(&other).unwrap().ino())).unwrap();
            assert_eq!(read(&rec), None);
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
