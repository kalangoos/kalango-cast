//! FLV, what RTMP carries (Kalango Cast's live output): the bodies of the video (H.264) and audio (AAC) tags, which go as
//! RTMP messages as they are, and a small file writer (`FlvFile`) to check them with ordinary players. The video
//! samples are the MP4 ones the writer already makes (length-prefixed NAL units, [`crate::avc`]); the sequence header is
//! the same `avcC`.

use std::io::{self, Write};

/// RTMP/FLV message types.
pub const TAG_AUDIO: u8 = 8;
pub const TAG_VIDEO: u8 = 9;
pub const TAG_SCRIPT: u8 = 18;

/// The video sequence header (AVCDecoderConfigurationRecord), sent before any frame.
pub fn video_header(avcc: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(5 + avcc.len());
    b.extend_from_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
    b.extend_from_slice(avcc);
    b
}

/// A video frame: an MP4 sample (length-prefixed NAL units); `composition_ms` is pts − dts.
pub fn video_frame(sample: &[u8], key: bool, composition_ms: i32) -> Vec<u8> {
    let mut b = Vec::with_capacity(5 + sample.len());
    b.push(if key { 0x17 } else { 0x27 });
    b.push(0x01);
    let c = composition_ms.clamp(-(1 << 23), (1 << 23) - 1) as u32 & 0x00ff_ffff;
    b.extend_from_slice(&c.to_be_bytes()[1..]);
    b.extend_from_slice(sample);
    b
}

/// The first byte of every AAC audio tag: AAC, "44 kHz" (the real rate is in the AudioSpecificConfig), 16-bit, stereo.
const AAC_FLAGS: u8 = 0xAF;

/// The audio sequence header (AudioSpecificConfig), sent before any frame.
pub fn audio_header(asc: &[u8]) -> Vec<u8> {
    let mut b = vec![AAC_FLAGS, 0x00];
    b.extend_from_slice(asc);
    b
}

/// A raw AAC frame.
pub fn audio_frame(aac: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(2 + aac.len());
    audio_frame_into(aac, &mut b);
    b
}

/// [`audio_frame`] into `out` (cleared first; reused, it costs no allocation per frame).
pub fn audio_frame_into(aac: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(&[AAC_FLAGS, 0x01]);
    out.extend_from_slice(aac);
}

/// The AudioSpecificConfig of AAC-LC at `rate` Hz with `channels`.
pub fn aac_lc_config(rate: u32, channels: u8) -> [u8; 2] {
    let index: u8 = match rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        _ => 3,
    };
    // audioObjectType 2 (LC): 5 bits; frequency index: 4 bits; channel configuration: 4 bits; 3 bits of zeros
    let v: u16 = (2u16 << 11) | (u16::from(index) << 7) | (u16::from(channels & 0x0f) << 3);
    v.to_be_bytes()
}

/// AMF0, enough for the commands and the metadata: numbers, strings, booleans, null, objects.
pub mod amf0 {
    #[derive(Clone, Debug, PartialEq)]
    pub enum Value {
        Number(f64),
        Bool(bool),
        String(String),
        Object(Vec<(String, Value)>),
        Null,
    }

    fn short_string(out: &mut Vec<u8>, s: &str) {
        let b = s.as_bytes();
        let n = b.len().min(u16::MAX as usize);
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out.extend_from_slice(&b[..n]);
    }

    pub fn write(out: &mut Vec<u8>, v: &Value) {
        match v {
            Value::Number(n) => {
                out.push(0x00);
                out.extend_from_slice(&n.to_be_bytes());
            }
            Value::Bool(b) => {
                out.push(0x01);
                out.push(u8::from(*b));
            }
            Value::String(s) => {
                out.push(0x02);
                short_string(out, s);
            }
            Value::Object(fields) => {
                out.push(0x03);
                for (k, v) in fields {
                    short_string(out, k);
                    write(out, v);
                }
                out.extend_from_slice(&[0x00, 0x00, 0x09]);
            }
            Value::Null => out.push(0x05),
        }
    }

    pub fn encode(values: &[Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for v in values {
            write(&mut out, v);
        }
        out
    }

    /// Reads values until the end (what a server answers: `_result`, `onStatus`…); stops at anything unknown.
    pub fn decode(mut b: &[u8]) -> Vec<Value> {
        fn string(b: &mut &[u8]) -> Option<String> {
            let n = u16::from_be_bytes(b.get(..2)?.try_into().ok()?) as usize;
            let s = String::from_utf8_lossy(b.get(2..2 + n)?).into_owned();
            *b = &b[2 + n..];
            Some(s)
        }
        fn one(b: &mut &[u8], depth: u8) -> Option<Value> {
            if depth > 8 {
                return None;
            }
            let t = *b.first()?;
            *b = &b[1..];
            match t {
                0x00 => {
                    let n = f64::from_be_bytes(b.get(..8)?.try_into().ok()?);
                    *b = &b[8..];
                    Some(Value::Number(n))
                }
                0x01 => {
                    let v = *b.first()? != 0;
                    *b = &b[1..];
                    Some(Value::Bool(v))
                }
                0x02 => string(b).map(Value::String),
                0x03 | 0x08 => {
                    if t == 0x08 {
                        *b = b.get(4..)?;
                    }
                    let mut fields = Vec::new();
                    loop {
                        if b.get(..3)? == [0x00, 0x00, 0x09] {
                            *b = &b[3..];
                            break;
                        }
                        let k = string(b)?;
                        let v = one(b, depth + 1)?;
                        fields.push((k, v));
                    }
                    Some(Value::Object(fields))
                }
                0x05 | 0x06 => Some(Value::Null),
                _ => None,
            }
        }
        let mut out = Vec::new();
        while !b.is_empty() {
            match one(&mut b, 0) {
                Some(v) => out.push(v),
                None => break,
            }
        }
        out
    }
}

/// `onMetaData`, what players read first.
pub fn metadata(width: u32, height: u32, fps: f64, video_kbps: f64, audio: bool) -> Vec<u8> {
    use amf0::Value::*;
    let mut fields = vec![
        ("width".into(), Number(f64::from(width))),
        ("height".into(), Number(f64::from(height))),
        ("framerate".into(), Number(fps)),
        ("videocodecid".into(), Number(7.0)),
        ("videodatarate".into(), Number(video_kbps)),
    ];
    if audio {
        fields.push(("audiocodecid".into(), Number(10.0)));
        fields.push(("audiosamplerate".into(), Number(48_000.0)));
        fields.push(("stereo".into(), Bool(true)));
    }
    amf0::encode(&[String("onMetaData".into()), Object(fields)])
}

/// An FLV file: the header, then tags, each followed by its size.
pub struct FlvFile<W: Write> {
    out: W,
}

impl<W: Write> FlvFile<W> {
    pub fn new(mut out: W, audio: bool) -> io::Result<Self> {
        let flags = if audio { 0x05 } else { 0x01 };
        out.write_all(&[b'F', b'L', b'V', 0x01, flags, 0, 0, 0, 9, 0, 0, 0, 0])?;
        Ok(FlvFile { out })
    }

    pub fn tag(&mut self, kind: u8, ms: u32, body: &[u8]) -> io::Result<()> {
        let n = body.len() as u32;
        let mut h = [0u8; 11];
        h[0] = kind;
        h[1..4].copy_from_slice(&n.to_be_bytes()[1..]);
        h[4..7].copy_from_slice(&ms.to_be_bytes()[1..]);
        h[7] = (ms >> 24) as u8;
        self.out.write_all(&h)?;
        self.out.write_all(body)?;
        self.out.write_all(&(11 + n).to_be_bytes())
    }

    pub fn into_inner(self) -> W {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_aac_config_is_lc_48k_stereo() {
        // 00010 0011 0010 000 = 0x11 0x90
        assert_eq!(aac_lc_config(48_000, 2), [0x11, 0x90]);
        assert_eq!(aac_lc_config(44_100, 2), [0x12, 0x10]);
    }

    #[test]
    fn amf0_round_trips() {
        use amf0::Value::*;
        let v = vec![String("connect".into()), Number(1.0), Object(vec![("app".into(), String("live".into())), ("fpad".into(), Bool(false))]), Null];
        assert_eq!(amf0::decode(&amf0::encode(&v)), v);
        assert!(amf0::decode(&[0x02, 0x00]).is_empty(), "a cut string stops, never panics");
    }

    #[test]
    fn tags_carry_the_flv_fields() {
        let f = video_frame(&[0, 0, 0, 2, 0x65, 1], true, 40);
        assert_eq!(&f[..5], &[0x17, 0x01, 0x00, 0x00, 40]);
        assert_eq!(video_header(&[1, 2])[..5], [0x17, 0, 0, 0, 0]);
        assert_eq!(&audio_frame(&[9])[..], &[0xAF, 0x01, 9]);
        let mut reused = vec![1, 2, 3, 4, 5];
        audio_frame_into(&[7, 8], &mut reused);
        assert_eq!(reused, [0xAF, 0x01, 7, 8], "cleared first");
        let mut file = FlvFile::new(Vec::new(), false).unwrap();
        file.tag(TAG_VIDEO, 0x0102_0304, &[7, 7]).unwrap();
        let b = file.into_inner();
        assert_eq!(&b[..4], b"FLV\x01");
        // tag: type, size 2, timestamp 0x020304 + extended 0x01, stream id 0, body, previous size 13
        assert_eq!(&b[13..], &[9, 0, 0, 2, 2, 3, 4, 1, 0, 0, 0, 7, 7, 0, 0, 0, 13]);
    }
}
