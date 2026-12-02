//! Binary PPM (P6, 8 bits) frames for the photo check and the `mask` example: the one picture format that needs no
//! decoder (any image tool writes it, e.g. `convert photo.jpg frame.ppm` or Pillow's `Image.save("frame.ppm")`).

use std::path::Path;

/// An RGBA frame (alpha 255) read from a PPM file.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Reads a P6 PPM with a maximum value of 255.
pub fn read(path: &Path) -> Result<Frame, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut fields = Vec::new();
    let mut at = 0;
    // magic, width, height, maximum value; `#` comments allowed between them
    while fields.len() < 4 {
        while at < data.len() && data[at].is_ascii_whitespace() {
            at += 1;
        }
        if data.get(at) == Some(&b'#') {
            while at < data.len() && data[at] != b'\n' {
                at += 1;
            }
            continue;
        }
        let start = at;
        while at < data.len() && !data[at].is_ascii_whitespace() {
            at += 1;
        }
        if start == at {
            return Err(format!("{}: truncated PPM header", path.display()));
        }
        fields.push(String::from_utf8_lossy(&data[start..at]).into_owned());
    }
    let number = |text: &str| text.parse::<u32>().map_err(|e| format!("{}: {text}: {e}", path.display()));
    let (width, height) = (number(&fields[1])?, number(&fields[2])?);
    if fields[0] != "P6" || fields[3] != "255" {
        return Err(format!("{}: only 8-bit binary PPM (P6, 255) is read", path.display()));
    }
    let pixels = &data[at + 1..];
    let count = width as usize * height as usize;
    if pixels.len() < count * 3 {
        return Err(format!("{}: {} bytes of pixels, {} expected", path.display(), pixels.len(), count * 3));
    }
    let mut rgba = Vec::with_capacity(count * 4);
    for rgb in pixels[..count * 3].as_chunks::<3>().0 {
        rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    Ok(Frame { width, height, rgba })
}
