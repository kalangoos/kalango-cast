//! Short vertical clips (9:16) cut out of a finished recording: each stretch is read back ([`cast_capture::clip`]), from the
//! recording's own 9:16 file when it has one (else the middle of the picture, or all of it between bars), its captions
//! drawn on it, and encoded again by the encoder the recordings use, to a file of its own next to the recording.
//!
//! A clip has one caption at a time, never two ([`burned_in`]): the captions burned into the recording's picture, which
//! the recording notes ([`cast_core::burned`]), stay its captions where each is whole in the clip's picture (none is
//! drawn over them); where any of them is cut (its middle, a crop), they are covered, each while it shows, and the clip's
//! own are drawn. A recording that does not note them (made before) is cut as it is.
//!
//! A clip is written under a hidden name and takes its own only once whole; stopped or failed, nothing of it stays. All of
//! it on the thread that asks (never the GTK one).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use cast_capture::clip::Fit;
use cast_capture::clip::{self, Stopped};
use cast_core::burned::Log;
use cast_core::formats::VERTICAL_CANVAS;
use cast_core::{fourcc, tr, EncoderKind, Format, ShmFrame, VideoCodec, VideoFrame};
use cast_encode::opus::{OpusEncoder, FRAME_SAMPLES};
use cast_encode::{EncodedFrame, GlContext, Settings, VideoEncoder};
use cast_mux::{avc, AudioTrack, Config, VideoTrack, Writer};

use crate::captions::Cue;
use crate::layer_images;
use crate::scenes::CaptionStyle;

/// The recording's own 9:16 file, when it was recorded in that shape too.
pub fn vertical_file(recording: &Path) -> Option<PathBuf> {
    let stem = recording.file_stem()?.to_str()?;
    let p = recording.with_file_name(format!("{stem} · {}.mp4", cast_core::Format::Vertical.file_tag()));
    std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()).then_some(p)
}

/// One clip: what of which recording, how, and what it is called.
#[derive(Clone, Debug)]
pub struct Clip {
    /// The recording (its main file).
    pub recording: PathBuf,
    pub from: f64,
    pub to: f64,
    pub title: String,
    pub fit: Fit,
    /// What was said in the recording, to be drawn on the clip (none: nothing is).
    pub captions: Vec<Cue>,
}

/// Where a clip of `recording` called `title` goes: "<name> · <title>.mp4" next to it, with a number when that is taken.
pub fn target(recording: &Path, title: &str) -> PathBuf {
    let stem = recording.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let title = crate::recap::file_title(title);
    let title = if title.is_empty() { tr("highlight").to_string() } else { title };
    let named = |n: u32| match n {
        1 => recording.with_file_name(format!("{stem} · {title}.mp4")),
        n => recording.with_file_name(format!("{stem} · {title} ({n}).mp4")),
    };
    (1..1000).map(named).find(|p| std::fs::symlink_metadata(p).is_err()).unwrap_or_else(|| named(1000))
}

/// A picture over the clip's, for a while: (from, to) in ns of the clip, and its pixels (RGBA, [`BAND`]'s size).
struct Band {
    from: u64,
    to: u64,
    rgba: Vec<u8>,
}

/// Where the captions go on the clip (x, y, width, height) and their size: above what Shorts and Reels put at the bottom.
const BAND: (usize, usize, usize, usize) = (50, 1240, 980, 260);
const TEXT: f64 = 54.0;
/// At most this many lines at a time.
const LINES: usize = 2;

/// The captions of a clip from `from` to `to` (s): each line of the recording's, two lines at a time, each two for their
/// share of it.
fn bands(captions: &[Cue], from: f64, to: f64) -> Result<Vec<Band>, String> {
    let (_, _, w, h) = BAND;
    let surface = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, 1, 1).map_err(|e| e.to_string())?;
    let cr = gtk::cairo::Context::new(&surface).map_err(|e| e.to_string())?;
    cr.select_font_face("Inter Medium", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);
    cr.set_font_size(TEXT);
    let room = w as f64 - 1.6 * TEXT;
    let mut out = Vec::new();
    for (a, b, lines) in
        steps(captions, from, to, |t| layer_images::wrap_tail(t, room, usize::MAX, |s| cr.text_extents(s).map_or(0.0, |e| e.x_advance())))
    {
        let rgba = layer_images::draw_captions(&lines, w as u32, h as u32, TEXT, CaptionStyle::default()).map_err(|e| e.to_string())?;
        out.push(Band { from: (a * 1e9) as u64, to: (b * 1e9) as u64, rgba });
    }
    Ok(out)
}

/// What is shown of `captions` from `from` to `to`, and when (s of the clip): each cue wrapped (`wrap`), [`LINES`] lines at
/// a time, each for its share of the cue by its letters; nothing over another.
fn steps(captions: &[Cue], from: f64, to: f64, wrap: impl Fn(&str) -> Vec<String>) -> Vec<(f64, f64, Vec<String>)> {
    let mut out: Vec<(f64, f64, Vec<String>)> = Vec::new();
    for c in captions.iter().filter(|c| c.start < to && c.end > from) {
        let lines = wrap(&c.text);
        let letters = |l: &[String]| l.iter().map(|x| x.chars().count()).sum::<usize>().max(1) as f64;
        let all = letters(&lines);
        let mut at = c.start;
        for two in lines.chunks(LINES) {
            let end = at + (c.end - c.start) * letters(two) / all;
            let (a, b) = ((at - from).max(0.0), (end - from).min(to - from));
            // (two cues over each other: the later one takes the earlier one's place)
            if let Some(last) = out.last_mut().filter(|l| l.1 > a) {
                last.1 = a;
            }
            if b > a {
                out.push((a, b, two.to_vec()));
            }
            at = end;
        }
    }
    out.retain(|(a, b, _)| b > a);
    out
}

/// What a clip does with the captions burned into the picture it is cut from ([`cast_core::burned`]).
#[derive(Clone, Debug, PartialEq)]
pub enum Burned {
    /// The recording says nothing of them (made before the Cast noted them): nothing is covered.
    Unknown,
    /// Each one is whole in the clip's picture: they stay its captions, and none is drawn over them.
    Whole,
    /// These boxes of the clip's picture are covered while they show (none: nothing was burned in that stretch).
    Cover(Vec<Cover>),
}

/// A box of the clip's picture covered from, to (ns of the clip): x, y, width, height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cover {
    pub from: u64,
    pub to: u64,
    pub rect: [usize; 4],
}

/// How long before and after a burned caption shows it is covered (the frame it came in, and some).
const COVER_SLACK_S: f64 = 0.1;

/// What a clip of `size` read with `fit` from a `video`-sized picture of `format` (its canvas's captions in `log`; none:
/// a recording that does not note them) does with the captions burned in it from `from` to `to` (s): each one whole in
/// the clip's picture, they stay; else every one is covered (a little more than its words), while it shows.
pub fn burned_in(log: Option<&Log>, format: Format, video: (u32, u32), fit: Fit, size: (u32, u32), from: f64, to: f64) -> Burned {
    let Some(log) = log else { return Burned::Unknown };
    let k = clip::placed(video, size, fit);
    let (w, h) = (f64::from(size.0), f64::from(size.1));
    let (mut whole, mut covers) = (true, Vec::new());
    for (t0, t1, canvas, b) in log.spans(format) {
        if t1 + COVER_SLACK_S <= from || t0 - COVER_SLACK_S >= to {
            continue;
        }
        // the canvas's box, in the file's picture, in the clip's
        let (cx, cy) = (f64::from(video.0) / f64::from(canvas.0.max(1)), f64::from(video.1) / f64::from(canvas.1.max(1)));
        let (x0, y0) = (f64::from(b[0]) * cx * k.0 + k.2, f64::from(b[1]) * cy * k.1 + k.3);
        let (x1, y1) = (f64::from(b[0] + b[2]) * cx * k.0 + k.2, f64::from(b[1] + b[3]) * cy * k.1 + k.3);
        whole &= x0 >= -1.0 && y0 >= -1.0 && x1 <= w + 1.0 && y1 <= h + 1.0;
        // (the scaling's rounding and an outline's edge covered too)
        let pad = ((y1 - y0) * 0.15).max(6.0);
        let (l, t, r, bottom) = ((x0 - pad).max(0.0).floor(), (y0 - pad).max(0.0).floor(), (x1 + pad).min(w).ceil(), (y1 + pad).min(h).ceil());
        if r > l && bottom > t {
            let ns = |s: f64| ((s - from).clamp(0.0, to - from) * 1e9) as u64;
            let rect = [l as usize, t as usize, (r - l) as usize, (bottom - t) as usize];
            covers.push(Cover { from: ns(t0 - COVER_SLACK_S), to: ns(t1 + COVER_SLACK_S), rect });
        }
    }
    if whole && !covers.is_empty() {
        Burned::Whole
    } else {
        Burned::Cover(covers)
    }
}

/// Blurs `rect` of a BGRx picture `width` wide so that no word in it can be read: each pixel shaded between the means of
/// the blocks around it, blocks of a third of its height (at least 8 px). `means`: kept from one picture to the next.
fn blur(px: &mut [u8], width: usize, rect: [usize; 4], means: &mut Vec<[f32; 3]>) {
    let height = px.len() / 4 / width.max(1);
    let [x, y, w, h] = rect;
    let (w, h) = (w.min(width.saturating_sub(x)), h.min(height.saturating_sub(y)));
    if w == 0 || h == 0 {
        return;
    }
    let block = (h / 3).max(8);
    let (gw, gh) = (w.div_ceil(block), h.div_ceil(block));
    means.clear();
    means.resize(gw * gh, [0.0; 3]);
    for row in 0..h {
        let line = &px[((y + row) * width + x) * 4..((y + row) * width + x + w) * 4];
        for (col, p) in line.as_chunks::<4>().0.iter().enumerate() {
            let m = &mut means[(row / block) * gw + col / block];
            for c in 0..3 {
                m[c] += f32::from(p[c]);
            }
        }
    }
    for (i, m) in means.iter_mut().enumerate() {
        let (bx, by) = (i % gw, i / gw);
        let n = (block.min(w - bx * block) * block.min(h - by * block)) as f32;
        m.iter_mut().for_each(|v| *v /= n);
    }
    // between the blocks' centres, smoothly
    let at = |v: usize, n: usize| {
        let f = ((v as f32 + 0.5) / block as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let a = f.floor() as usize;
        (a, (a + 1).min(n - 1), f - a as f32)
    };
    for row in 0..h {
        let (y0, y1, ay) = at(row, gh);
        let line = &mut px[((y + row) * width + x) * 4..((y + row) * width + x + w) * 4];
        for (col, p) in line.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x0, x1, ax) = at(col, gw);
            for c in 0..3 {
                let top = means[y0 * gw + x0][c] * (1.0 - ax) + means[y0 * gw + x1][c] * ax;
                let low = means[y1 * gw + x0][c] * (1.0 - ax) + means[y1 * gw + x1][c] * ax;
                p[c] = (top * (1.0 - ay) + low * ay).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Draws `rgba` (straight alpha, [`BAND`]'s size) on a BGRx picture `width` wide.
fn draw(rgba: &[u8], bgrx: &mut [u8], width: usize) {
    let (x, y, w, h) = BAND;
    for row in 0..h {
        let Some(src) = rgba.get(row * w * 4..(row + 1) * w * 4) else { return };
        let at = ((y + row) * width + x) * 4;
        let Some(dst) = bgrx.get_mut(at..at + w * 4) else { return };
        for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
            let a = u32::from(s[3]);
            if a == 0 {
                continue;
            }
            for (k, v) in [(0, s[2]), (1, s[1]), (2, s[0])] {
                d[k] = ((u32::from(v) * a + u32::from(d[k]) * (255 - a) + 127) / 255) as u8;
            }
        }
    }
}

/// The encoder for a clip: the one a recording would use, with its GPU context when it needs one.
fn encoder(fps: u32) -> Result<(Box<dyn VideoEncoder>, VideoTrack), String> {
    let (width, height) = VERTICAL_CANVAS;
    let caps = cast_encode::probe();
    let settings = Settings { codec: VideoCodec::H264, width, height, fps, bitrate_kbps: 0, keyframe_interval_s: 2 };
    let mut why = Vec::new();
    for kind in caps.iter().filter(|c| c.available && c.codecs.contains(&VideoCodec::H264) && c.kind != EncoderKind::Vaapi).map(|c| c.kind) {
        let gl = match kind {
            EncoderKind::Nvenc => match GlContext::new(None) {
                Ok(g) => Some(g),
                Err(e) => {
                    why.push(e.0);
                    continue;
                }
            },
            _ => None,
        };
        match cast_encode::open(kind, &settings, gl) {
            Ok(enc) => match avc::codec_config(VideoCodec::H264, enc.parameter_sets()) {
                Some(config) => return Ok((enc, VideoTrack { codec: VideoCodec::H264, width, height, config })),
                None => why.push(tr("The encoder gave no parameter sets").to_string()),
            },
            Err(e) => why.push(e.0),
        }
    }
    why.extend(caps.iter().filter_map(|c| c.reason.clone()));
    Err(format!("{} ({})", tr("No encoder available for this codec"), why.join("; ")))
}

/// A file being written under a hidden name, gone when dropped.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Removes what a clip being cut left in `dir` when its process ended in the middle (a hidden `.parte` of a process gone).
fn sweep(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name.to_str().and_then(|n| n.strip_prefix('.')?.strip_suffix(".parte")?.rsplit_once(".mp4.")?.1.parse::<u32>().ok());
        if pid.is_some_and(|p| !Path::new(&format!("/proc/{p}")).exists()) && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Cuts `clip` (see the module); `progress` is told how far it is (0 to 1). Where it was saved.
pub fn cut(clip: &Clip, cancel: &AtomicBool, progress: &dyn Fn(f64)) -> Result<PathBuf, Stopped> {
    let failed = |e: String| Stopped::Failed(e);
    let io = |e: std::io::Error| Stopped::Failed(cast_core::text::humane(&e.to_string()));
    let info = cast_mux::inspect::inspect_file(&clip.recording).map_err(io)?;
    let to = clip.to.min(info.duration_s());
    let from = clip.from.max(0.0);
    if !from.is_finite() || !to.is_finite() || to - from < 1.0 {
        return Err(failed(tr("The recording does not have that stretch.").into()));
    }
    let own = vertical_file(&clip.recording);
    let (source, fit, format) = match &own {
        Some(p) => (p.as_path(), Fit::Bars, Format::Vertical),
        None => (clip.recording.as_path(), clip.fit, Format::Landscape),
    };
    if info.video().is_none() && own.is_none() {
        return Err(failed(tr("The recording has no picture.").into()));
    }
    let video = match &own {
        Some(p) => cast_mux::inspect::inspect_file(p).map_err(io)?.video().map(|v| (v.width, v.height)),
        None => info.video().map(|v| (v.width, v.height)),
    };
    // the captions burned into it: kept where they are whole, else covered and the clip's own drawn
    let burned =
        burned_in(cast_core::burned::read(&clip.recording).as_ref(), format, video.unwrap_or(VERTICAL_CANVAS), fit, VERTICAL_CANVAS, from, to);
    let (covers, draw_own) = match burned {
        Burned::Whole => (Vec::new(), false),
        Burned::Cover(c) => (c, true),
        Burned::Unknown => (Vec::new(), true),
    };
    let fps = info.video().map_or(60, |v| crate::project_export::nominal_fps(v.usual_frame_ms(), v.samples, v.duration_s()));
    let span = (Duration::from_secs_f64(from), Duration::from_secs_f64(to));
    let length = span.1.saturating_sub(span.0).as_nanos() as u64;
    // the sound first (quick to read): it goes in between the pictures
    // (a recording's mix, which has every sound: its other tracks are the same sounds apart)
    let sound = clip::read_sound(&clip.recording, span, info.mix().map(|t| t.id), cancel)?;
    let bands = if draw_own { bands(&clip.captions, from, to).map_err(failed)? } else { Vec::new() };
    let (mut enc, track) = encoder(fps).map_err(failed)?;
    let mut opus = match sound.is_empty() {
        true => None,
        false => Some(OpusEncoder::new(2, 160_000).map_err(|e| failed(e.0))?),
    };
    let audio =
        opus.iter().map(|o| AudioTrack { channels: 2, pre_skip: o.pre_skip, input_sample_rate: 48_000, name: tr("Sound").to_string() }).collect();
    let at = target(&clip.recording, &clip.title);
    let name = at.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if let Some(dir) = at.parent() {
        sweep(dir);
    }
    let hidden = Unfinished(at.with_file_name(format!(".{name}.{}.parte", std::process::id())));
    let config = Config { video: Some(track), audio, fragment_ns: 2_000_000_000, sync: false };
    let mut writer = Writer::create(&hidden.0, &config, true).map_err(io)?;
    let (mut out, mut sample, mut packet) = (EncodedFrame::default(), Vec::new(), Vec::new());
    let mut pieces = sound.as_chunks::<{ FRAME_SAMPLES * 2 }>().0.iter().enumerate();
    let mut next = pieces.next();
    // the sound up to `until` (ns)
    let mut write_sound = |writer: &mut Writer, until: u64| -> Result<(), String> {
        let Some(opus) = opus.as_mut() else { return Ok(()) };
        while let Some((k, pcm)) = next.filter(|(k, _)| *k as u64 * 20_000_000 <= until) {
            opus.encode_frame(pcm, &mut packet).map_err(|e| e.0)?;
            writer.write_audio(0, &packet, k as u64 * 20_000_000, FRAME_SAMPLES as u32).map_err(|e| cast_core::text::humane(&e.to_string()))?;
            next = pieces.next();
        }
        Ok(())
    };
    let (w, h) = VERTICAL_CANVAS;
    let (mut last_key, mut shown): (Option<u64>, f64) = (None, -1.0);
    let (mut band, mut means) = (0, Vec::new());
    let n = clip::read_pictures(source, span, (w, h), fit, cancel, |pts, px| {
        for c in covers.iter().filter(|c| c.from <= pts && pts < c.to) {
            blur(px, w as usize, c.rect, &mut means);
        }
        while bands.get(band).is_some_and(|b| b.to <= pts) {
            band += 1;
        }
        if let Some(b) = bands.get(band).filter(|b| b.from <= pts) {
            draw(&b.rgba, px, w as usize);
        }
        if last_key.is_none_or(|k| pts >= k + 2_000_000_000) {
            enc.force_keyframe();
            last_key = Some(pts);
        }
        let frame = VideoFrame::Shm(ShmFrame { data: px, width: w, height: h, stride: w * 4, fourcc: fourcc::XRGB8888 });
        enc.encode(&frame, None, pts, &mut out).map_err(|e| e.0)?;
        if !out.data.is_empty() {
            let key = avc::annexb_to_sample(VideoCodec::H264, &out.data, &mut sample) || out.keyframe;
            writer.write_video(&sample, pts, key).map_err(|e| cast_core::text::humane(&e.to_string()))?;
        }
        write_sound(&mut writer, pts)?;
        let done = pts as f64 / length.max(1) as f64;
        if done - shown >= 0.01 {
            shown = done;
            progress(done.clamp(0.0, 1.0));
        }
        Ok(())
    })?;
    if n == 0 {
        return Err(failed(tr("The recording has no picture there.").into()));
    }
    write_sound(&mut writer, length).map_err(failed)?;
    writer.end_at(length);
    writer.finish().map_err(io)?;
    // whole, on the disk, and only then under its name (never over another file: one that took it meanwhile keeps it)
    std::fs::File::open(&hidden.0).and_then(|f| f.sync_all()).map_err(io)?;
    let mut at = at;
    for _ in 0..8 {
        match crate::recap::rename_new(&hidden.0, &at) {
            Ok(()) => return Ok(at),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => at = target(&clip.recording, &clip.title),
            Err(e) => return Err(io(e)),
        }
    }
    Err(failed(tr("The clip could not be saved under its name.").into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: f64, end: f64, text: &str) -> Cue {
        Cue { start, end, text: text.into() }
    }

    /// Each caption two lines at a time, for its share; inside the clip, none over another, none of its words left out.
    #[test]
    fn captions_are_shown_whole_two_lines_at_a_time() {
        let wrap = |t: &str| t.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let c = [cue(8.0, 12.0, "um dois três quatro cinco"), cue(12.0, 14.0, "seis"), cue(13.0, 16.0, "sete"), cue(40.0, 44.0, "fora")];
        let s = steps(&c, 10.0, 15.0, wrap);
        let words: Vec<String> = s.iter().flat_map(|x| x.2.clone()).collect();
        assert_eq!(words, ["três", "quatro", "cinco", "seis", "sete"], "what was said before it is not in it");
        assert!(s.iter().all(|(a, b, l)| a < b && *a >= 0.0 && *b <= 5.0 && l.len() <= LINES), "{s:?}");
        assert!(s.windows(2).all(|w| w[0].1 <= w[1].0 + 1e-9), "{s:?}");
        assert!(steps(&c, 20.0, 30.0, wrap).is_empty());
    }

    #[test]
    fn a_clips_name_is_safe_and_never_anothers() {
        let d = cast_core::testing::path("cast-vertical-names");
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("Aula 1.mp4");
        assert_eq!(target(&rec, "Olha/isso"), d.join("Aula 1 · Olha-isso.mp4"));
        std::fs::write(d.join("Aula 1 · Olha-isso.mp4"), "x").unwrap();
        assert_eq!(target(&rec, "Olha/isso"), d.join("Aula 1 · Olha-isso (2).mp4"));
        assert_eq!(target(&rec, "  "), d.join(format!("Aula 1 · {}.mp4", tr("highlight"))));
        assert_eq!(vertical_file(&rec), None);
        std::fs::write(d.join("Aula 1 · 9x16.mp4"), "x").unwrap();
        assert_eq!(vertical_file(&rec), Some(d.join("Aula 1 · 9x16.mp4")));
        // what a process gone left half cut goes; one being cut now, and anybody's file, stay
        let (gone, now, others) = (".a.mp4.4294967.parte".to_string(), format!(".b.mp4.{}.parte", std::process::id()), ".c.parte".to_string());
        for n in [&gone, &now, &others] {
            std::fs::write(d.join(n), "x").unwrap();
        }
        sweep(&d);
        assert!(!d.join(gone).exists() && d.join(now).exists() && d.join(others).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_captions_are_drawn_in_their_place_only() {
        let (x, y, w, h) = BAND;
        let (cw, ch) = (VERTICAL_CANVAS.0 as usize, VERTICAL_CANVAS.1 as usize);
        assert!(x + w <= cw && y + h <= ch);
        let mut px = vec![100u8; cw * ch * 4];
        let mut rgba = vec![0u8; w * h * 4];
        rgba[..4].copy_from_slice(&[10, 20, 30, 255]);
        rgba[4..8].copy_from_slice(&[200, 0, 0, 128]);
        draw(&rgba, &mut px, cw);
        let at = (y * cw + x) * 4;
        assert_eq!(px[at..at + 3], [30, 20, 10]);
        assert_eq!(px[at + 4..at + 7], [50, 50, 150]);
        assert_eq!(px.iter().filter(|b| **b != 100).count(), 6);
    }

    /// A BGRx picture `w` × `h`: a smooth gradient (no sharp edge anywhere).
    fn backdrop(w: usize, h: usize) -> Vec<u8> {
        (0..w * h).flat_map(|i| [(40 + i % w * 120 / w) as u8, (60 + i / w * 100 / h) as u8, 90, 255]).collect()
    }

    /// Draws `rgba` (straight alpha, `size`) stretched to `place` on a BGRx picture `w` × `h`, as the compositor does.
    fn burn(px: &mut [u8], (w, h): (usize, usize), rgba: &[u8], size: (u32, u32), place: cast_core::Place) {
        for y in 0..place.height as usize {
            for x in 0..place.width as usize {
                let (cx, cy) = (place.x as i64 + x as i64, place.y as i64 + y as i64);
                if cx < 0 || cy < 0 || cx >= w as i64 || cy >= h as i64 {
                    continue;
                }
                let (sx, sy) = (x * size.0 as usize / place.width as usize, y * size.1 as usize / place.height as usize);
                let s = &rgba[(sy * size.0 as usize + sx) * 4..][..4];
                let d = &mut px[(cy as usize * w + cx as usize) * 4..][..4];
                let a = u32::from(s[3]);
                for (k, v) in [(0, s[2]), (1, s[1]), (2, s[0])] {
                    d[k] = ((u32::from(v) * a + u32::from(d[k]) * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    }

    /// The `size` picture a clip reads of the BGRx `src` (`whole`) with `fit` (nearest pixel; black in the bars).
    fn read_as(src: &[u8], whole: (u32, u32), size: (u32, u32), fit: Fit) -> Vec<u8> {
        let k = clip::placed(whole, size, fit);
        let mut out = vec![0u8; size.0 as usize * size.1 as usize * 4];
        for y in 0..size.1 as usize {
            for x in 0..size.0 as usize {
                let (sx, sy) = (((x as f64 + 0.5 - k.2) / k.0).floor(), ((y as f64 + 0.5 - k.3) / k.1).floor());
                if sx >= 0.0 && sy >= 0.0 && sx < f64::from(whole.0) && sy < f64::from(whole.1) {
                    let i = (sy as usize * whole.0 as usize + sx as usize) * 4;
                    out[(y * size.0 as usize + x) * 4..][..4].copy_from_slice(&src[i..i + 4]);
                }
            }
        }
        out
    }

    /// The sharp edges in a box of a BGRx picture `w` wide (cut to it): neighbours whose brightness differs by more than
    /// 64 (words have them; a gradient, or what is blurred, has none).
    fn edges(px: &[u8], w: usize, [x, y, bw, bh]: [usize; 4]) -> usize {
        let h = px.len() / 4 / w;
        let lum = |i: usize| (u32::from(px[i * 4]) + 2 * u32::from(px[i * 4 + 1]) + u32::from(px[i * 4 + 2])) / 4;
        let mut n = 0;
        for yy in y..(y + bh).min(h) {
            for xx in x..(x + bw).min(w).saturating_sub(1) {
                n += usize::from(lum(yy * w + xx).abs_diff(lum(yy * w + xx + 1)) > 64);
            }
        }
        n
    }

    /// The box of the pixels where two BGRx pictures `w` wide differ (None: nowhere).
    fn changed(a: &[u8], b: &[u8], w: usize) -> Option<[usize; 4]> {
        let at: Vec<usize> = (0..a.len() / 4).filter(|&i| a[i * 4..i * 4 + 3] != b[i * 4..i * 4 + 3]).collect();
        let (x0, x1) = (at.iter().map(|i| i % w).min()?, at.iter().map(|i| i % w).max()?);
        let (y0, y1) = (at.iter().map(|i| i / w).min()?, at.iter().map(|i| i / w).max()?);
        Some([x0, y0, x1 + 1 - x0, y1 + 1 - y0])
    }

    /// The class (every caption style × the main picture's middle, all of it between bars, the recording's own 9:16 file
    /// × the text's size × the place's margins × a short and a long line): a clip has exactly one caption that can be
    /// read, while one was burned: the recording's, untouched, where it is whole in the clip's picture (and no other
    /// drawn); else the clip's own, every word of the burned one blurred away, only where and while it showed; nothing
    /// else of the picture changed.
    #[test]
    fn a_clip_has_one_caption_whatever_was_burned_into_the_recording() {
        use crate::scenes::{canvas_of, CaptionStyle};
        use cast_core::burned::{Log, Shown};
        use cast_core::Place;
        let (wide, places) = crate::scenes::caption_places();
        let tall = places.vertical.unwrap();
        let (main, vertical) = (canvas_of(Format::Landscape), canvas_of(Format::Vertical));
        // the design's margins; wide ones at the sides; none at the bottom; high up
        let margins = [
            (wide, tall),
            (Place { x: 480, width: 960, ..wide }, Place { x: 200, width: 680, ..tall }),
            (Place { y: (main.1 - wide.height) as i32, ..wide }, Place { y: (vertical.1 - tall.height) as i32, ..tall }),
            (Place { y: 40, ..wide }, Place { y: 120, ..tall }),
        ];
        let texts = ["Oi.", "Então a gente solda tudo na placa e no final testa cada tecla do teclado"];
        let ours = [cue(1.0, 3.0, "uma legenda nova da pós-gravação")];
        let our_bands = bands(&ours, 0.0, 4.0).unwrap();
        let (bx, by, bw, bh) = BAND;
        let size = VERTICAL_CANVAS;
        let (cw, ch) = (size.0 as usize, size.1 as usize);
        let (mut kept, mut covered, mut means) = (0, 0, Vec::new());
        for style in CaptionStyle::ALL {
            for text_size in [16u32, 36, 96] {
                for (m, (wide_place, tall_place)) in margins.iter().enumerate() {
                    for text in texts {
                        for (format, fit) in [(Format::Landscape, Fit::Crop), (Format::Landscape, Fit::Bars), (Format::Vertical, Fit::Bars)] {
                            let what = format!("{style:?} {text_size} px, margins {m}, {format:?} {fit:?}, {text:?}");
                            let (canvas, place) = if format == Format::Vertical { (vertical, *tall_place) } else { (main, *wide_place) };
                            let (pw, ph) = (place.width, place.height);
                            let (rgba, shows) = layer_images::caption_picture(Some(text), pw, ph, f64::from(text_size), style).unwrap();
                            assert!(shows, "{what}");
                            // as the engine notes it: the words' box, where the compositor puts the picture, 1 s to 3 s
                            let words = cast_core::burned::words_box(&rgba, pw, ph).unwrap();
                            let b = cast_core::burned::on_canvas(words, (pw, ph), None, place, 0.0, canvas).unwrap();
                            let shown = |t: f64, boxes: Vec<[i32; 4]>| Shown { t, format, canvas, boxes };
                            let log = Log { shown: vec![shown(1.0, vec![b]), shown(3.0, vec![])] };
                            let (w, h) = (canvas.0 as usize, canvas.1 as usize);
                            let clean = backdrop(w, h);
                            let mut src = clean.clone();
                            burn(&mut src, (w, h), &rgba, (pw, ph), place);
                            let (clean, src) = (read_as(&clean, canvas, size, fit), read_as(&src, canvas, size, fit));
                            // where the burned caption is in the clip, and whether it is whole there (every pixel of it)
                            let at = changed(&src, &clean, cw).unwrap();
                            let visible = |p: (u32, u32)| -> bool {
                                let k = clip::placed(canvas, size, fit);
                                let (x, y) = (f64::from(p.0) * k.0 + k.2, f64::from(p.1) * k.1 + k.3);
                                x >= -0.5 && y >= -0.5 && x <= size.0 as f64 + 0.5 && y <= size.1 as f64 + 0.5
                            };
                            let (x0, y0) =
                                ((place.x.max(0) as u32) + words[0] * place.width / pw, (place.y.max(0) as u32) + words[1] * place.height / ph);
                            let whole = visible((x0, y0)) && visible((x0 + words[2] * place.width / pw, y0 + words[3] * place.height / ph));
                            let plan = burned_in(Some(&log), format, canvas, fit, size, 0.0, 4.0);
                            // the clip's picture at 2 s, as the cut makes it
                            let mut px = src.clone();
                            let draw_own = match &plan {
                                Burned::Whole => false,
                                Burned::Cover(c) => {
                                    assert!(!c.is_empty(), "{what}: a caption was there");
                                    for c in c {
                                        assert!(
                                            c.from <= 900_000_000 && c.to >= 3_100_000_000 && c.to <= 3_200_000_000,
                                            "{what}: while it shows: {c:?}"
                                        );
                                        blur(&mut px, cw, c.rect, &mut means);
                                    }
                                    true
                                }
                                Burned::Unknown => panic!("{what}: the recording says where they are"),
                            };
                            if draw_own {
                                draw(&our_bands[0].rgba, &mut px, cw);
                            }
                            let band = [bx, by, bw, bh];
                            let words_in_band = edges(&px, cw, band) > edges(&src, cw, band) + 20;
                            if whole {
                                kept += 1;
                                assert_eq!(plan, Burned::Whole, "{what}: whole in the clip, it stays its caption");
                                assert_eq!(px, src, "{what}: untouched, and nothing drawn over it");
                                assert!(edges(&px, cw, at) > 10, "{what}: the recording's caption can be read");
                            } else {
                                covered += 1;
                                assert!(draw_own && words_in_band, "{what}: the clip's own caption");
                                // no word of the burned one left, outside the clip's own band
                                let rows: Vec<usize> = (at[1]..at[1] + at[3]).filter(|y| !(by..by + bh).contains(y)).collect();
                                let left: usize = rows.iter().map(|&y| edges(&px, cw, [at[0], y, at[2], 1])).sum();
                                assert_eq!(left, 0, "{what}: the burned one can still be read ({left} edges) at {at:?}");
                                // nothing else changed: only the covered boxes and the band
                                let Burned::Cover(c) = &plan else { unreachable!() };
                                let inside = |i: usize| {
                                    let (x, y) = (i % cw, i / cw);
                                    c.iter()
                                        .any(|c| (c.rect[0]..c.rect[0] + c.rect[2]).contains(&x) && (c.rect[1]..c.rect[1] + c.rect[3]).contains(&y))
                                        || ((bx..bx + bw).contains(&x) && (by..by + bh).contains(&y))
                                };
                                assert!(
                                    (0..cw * ch).filter(|&i| !inside(i)).all(|i| px[i * 4..i * 4 + 3] == src[i * 4..i * 4 + 3]),
                                    "{what}: only the caption's box"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(kept > 0 && covered > 0, "both cases seen: {kept} kept, {covered} covered");
        // nothing burned in the stretch: the clip draws its own, nothing covered; a recording that does not say: unknown
        let log = Log { shown: vec![Shown { t: 9.0, format: Format::Landscape, canvas: main, boxes: vec![[0, 900, 1920, 100]] }] };
        assert_eq!(burned_in(Some(&log), Format::Landscape, main, Fit::Crop, size, 0.0, 4.0), Burned::Cover(Vec::new()));
        assert_eq!(burned_in(Some(&log), Format::Vertical, main, Fit::Crop, size, 8.0, 12.0), Burned::Cover(Vec::new()), "another format's");
        assert_eq!(burned_in(None, Format::Landscape, main, Fit::Crop, size, 0.0, 4.0), Burned::Unknown);
    }

    /// The real thing, on this machine's encoder (skipped where there is none, or no GStreamer to make the recording with):
    /// a landscape recording becomes a vertical clip of the stretch asked, with its sound and captions; stopped, nothing of
    /// it stays; a second one never takes the first one's name.
    #[test]
    fn a_stretch_of_a_recording_becomes_a_vertical_clip() {
        let d = cast_core::testing::path("cast-vertical-cut");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("Aula.mp4");
        if let Err(why) = recording(&rec) {
            eprintln!("skipped: {why}");
            return;
        }
        let clip = Clip {
            recording: rec.clone(),
            from: 2.0,
            to: 7.0,
            title: "Um momento".into(),
            fit: Fit::Crop,
            captions: vec![cue(3.0, 5.0, "isto é uma legenda")],
        };
        let files = || {
            let mut v: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            v.sort();
            v
        };
        // stopped half way
        let cancel = AtomicBool::new(false);
        let r = cut(&clip, &cancel, &|p| cancel.store(p > 0.3, std::sync::atomic::Ordering::Release));
        assert_eq!(r, Err(Stopped::Cancelled));
        assert_eq!(files(), ["Aula.mp4"], "nothing of it stays");
        let told = std::cell::Cell::new(0.0);
        let p = cut(&clip, &AtomicBool::new(false), &|p| told.set(p)).unwrap();
        assert!(told.get() > 0.9);
        let i = cast_mux::inspect::inspect_file(&p).unwrap();
        let v = i.video().unwrap();
        assert_eq!((v.width, v.height), (1080, 1920));
        assert!((4.8..=5.2).contains(&i.duration_s()), "{}", i.duration_s());
        assert_eq!(i.audio().count(), 1, "one sound: the recording's mix");
        // the mix alone (0.3), never it and its sources summed again (0.6)
        let sound = clip::read_sound(&p, (Duration::from_secs(1), Duration::from_secs(4)), None, &AtomicBool::new(false)).unwrap();
        let peak = sound.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((0.25..0.4).contains(&peak), "the mix's level: {peak}");
        assert!(i.is_ours() && !i.is_unfinished() && v.sync_samples >= 3, "{v:?}");
        let again = cut(&clip, &AtomicBool::new(false), &|_| {}).unwrap();
        assert_ne!(again, p);
        assert_eq!(files(), ["Aula · Um momento (2).mp4", "Aula · Um momento.mp4", "Aula.mp4"]);
        // a stretch it does not have
        assert!(matches!(cut(&Clip { from: 50.0, to: 60.0, ..clip }, &AtomicBool::new(false), &|_| {}), Err(Stopped::Failed(_))));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The real thing (skipped where there is no encoder): a recording with a long caption burned into its bottom from 1 s
    /// to 3 s, noted as the engine notes it. Its middle cut to 9:16 cuts the caption: the clip shows its own, and nothing
    /// of the burned one can be read; all of it between bars has the burned one whole: it stays, and no other is drawn.
    #[test]
    fn a_cut_clip_never_shows_two_captions() {
        use std::os::unix::fs::MetadataExt;
        let d = cast_core::testing::path("cast-vertical-burned");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("Aula.mp4");
        let place = crate::scenes::caption_places().0;
        let text = "Então a gente solda tudo na placa e no final testa cada tecla do teclado";
        let (rgba, _) = layer_images::caption_picture(Some(text), place.width, place.height, 48.0, crate::scenes::CaptionStyle::Band).unwrap();
        let words = cast_core::burned::words_box(&rgba, place.width, place.height).unwrap();
        let b = cast_core::burned::on_canvas(words, (place.width, place.height), None, place, 0.0, (1920, 1080)).unwrap();
        let (clean, mut captioned) = (backdrop(1920, 1080), backdrop(1920, 1080));
        burn(&mut captioned, (1920, 1080), &rgba, (place.width, place.height), place);
        if let Err(why) = encode(&rec, (1920, 1080), 4, |t| if (1.0..3.0).contains(&t) { &captioned } else { &clean }) {
            eprintln!("skipped: {why}");
            return;
        }
        let shown = |t: f64, boxes: Vec<[i32; 4]>| cast_core::burned::Shown { t, format: Format::Landscape, canvas: (1920, 1080), boxes };
        let mut log = cast_core::burned::head_line(std::fs::metadata(&rec).unwrap().ino());
        log.push_str(&cast_core::burned::line(&shown(1.0, vec![b])));
        log.push_str(&cast_core::burned::line(&shown(3.0, vec![])));
        std::fs::write(cast_core::burned::sidecar(&rec), log).unwrap();
        let (bx, by, bw, bh) = BAND;
        let (cw, size) = (VERTICAL_CANVAS.0 as usize, VERTICAL_CANVAS);
        for fit in [Fit::Crop, Fit::Bars] {
            let clip = Clip {
                recording: rec.clone(),
                from: 0.0,
                to: 4.0,
                title: format!("{fit:?}"),
                fit,
                captions: vec![cue(1.0, 3.0, "uma legenda nova")],
            };
            let out = cut(&clip, &AtomicBool::new(false), &|_| {}).unwrap();
            let mut px = Vec::new();
            clip::read_pictures(
                &out,
                (Duration::from_millis(1900), Duration::from_millis(2100)),
                size,
                Fit::Bars,
                &AtomicBool::new(false),
                |_, p| {
                    if px.is_empty() {
                        px = p.to_vec();
                    }
                    Ok(())
                },
            )
            .unwrap();
            // where the burned caption is in the clip's picture
            let k = clip::placed((1920, 1080), size, fit);
            let at = |v: i32, kk: f64, o: f64| (f64::from(v) * kk + o).round().max(0.0) as usize;
            let (x0, y0) = (at(b[0], k.0, k.2), at(b[1], k.1, k.3));
            let (x1, y1) = (at(b[0] + b[2], k.0, k.2).min(cw), at(b[1] + b[3], k.1, k.3).min(size.1 as usize));
            let rows: Vec<usize> = (y0..y1).filter(|y| !(by.saturating_sub(4)..by + bh + 4).contains(y)).collect();
            let burned: usize = rows.iter().map(|&y| edges(&px, cw, [x0, y, x1 - x0, 1])).sum();
            let ours = edges(&px, cw, [bx, by, bw, bh]);
            match fit {
                Fit::Crop => {
                    assert!(ours > 200, "the clip's own caption: {ours} edges");
                    assert!(burned < 20, "nothing of the burned one can be read: {burned} edges at {:?}", (x0, y0, x1, y1));
                }
                Fit::Bars => {
                    assert!(burned > 200, "the burned one, whole, stays: {burned} edges");
                    assert!(ours < 20, "and no other is drawn: {ours} edges");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Encodes `seconds` s of `size` pictures at 30 a second (`at`: the BGRx picture at each time), without sound.
    fn encode<'a>(path: &Path, size: (u32, u32), seconds: u64, at: impl Fn(f64) -> &'a [u8]) -> Result<(), String> {
        let caps = cast_encode::probe();
        let kind = cast_encode::choose(&caps, None, VideoCodec::H264).ok_or("no encoder")?;
        let gl = if kind == EncoderKind::Nvenc { Some(GlContext::new(None).map_err(|e| e.0)?) } else { None };
        let s = Settings { codec: VideoCodec::H264, width: size.0, height: size.1, fps: 30, bitrate_kbps: 12_000, keyframe_interval_s: 2 };
        let mut enc = cast_encode::open(kind, &s, gl).map_err(|e| e.0)?;
        let config = avc::codec_config(VideoCodec::H264, enc.parameter_sets()).ok_or("config")?;
        let config = Config {
            video: Some(VideoTrack { codec: VideoCodec::H264, width: size.0, height: size.1, config }),
            audio: Vec::new(),
            fragment_ns: 1_000_000_000,
            sync: false,
        };
        let mut w = Writer::create(path, &config, false).map_err(|e| e.to_string())?;
        let (mut out, mut sample) = (EncodedFrame::default(), Vec::new());
        for k in 0..seconds * 30 {
            let pts = k * 1_000_000_000 / 30;
            if k % 60 == 0 {
                enc.force_keyframe();
            }
            let f =
                VideoFrame::Shm(ShmFrame { data: at(pts as f64 / 1e9), width: size.0, height: size.1, stride: size.0 * 4, fourcc: fourcc::XRGB8888 });
            enc.encode(&f, None, pts, &mut out).map_err(|e| e.0)?;
            if !out.data.is_empty() {
                let key = avc::annexb_to_sample(VideoCodec::H264, &out.data, &mut sample) || out.keyframe;
                w.write_video(&sample, pts, key).map_err(|e| e.to_string())?;
            }
        }
        w.end_at(seconds * 1_000_000_000);
        w.finish().map(|_| ()).map_err(|e| e.to_string())
    }

    /// A recording of 8 s, 640 × 360 at 30, written by our own writer as the recorder does: its mix (a tone at 0.3), then
    /// its two sources (the same tone at 0.15 each).
    fn recording(path: &Path) -> Result<(), String> {
        let caps = cast_encode::probe();
        let kind = cast_encode::choose(&caps, None, VideoCodec::H264).ok_or("no encoder")?;
        let gl = if kind == EncoderKind::Nvenc { Some(GlContext::new(None).map_err(|e| e.0)?) } else { None };
        let s = Settings { codec: VideoCodec::H264, width: 640, height: 360, fps: 30, bitrate_kbps: 2000, keyframe_interval_s: 2 };
        let mut enc = cast_encode::open(kind, &s, gl).map_err(|e| e.0)?;
        let config = avc::codec_config(VideoCodec::H264, enc.parameter_sets()).ok_or("config")?;
        // (one encoder a track: each is a stream of its own)
        let mut opus = [(); 3].map(|_| OpusEncoder::new(2, 96_000));
        let sound = |name: &str| AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: name.into() };
        let config = Config {
            video: Some(VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, config }),
            audio: vec![sound("Mix"), sound("Desktop"), sound("Microphone")],
            fragment_ns: 1_000_000_000,
            sync: false,
        };
        let mut w = Writer::create(path, &config, false).map_err(|e| e.to_string())?;
        let (mut out, mut sample, mut packet) = (EncodedFrame::default(), Vec::new(), Vec::new());
        for k in 0..240u64 {
            let pts = k * 1_000_000_000 / 30;
            let px: Vec<u8> = (0..640 * 360).flat_map(|i| [(i % 640 / 3) as u8, (k % 255) as u8, 80, 255]).collect();
            if k % 60 == 0 {
                enc.force_keyframe();
            }
            let f = VideoFrame::Shm(ShmFrame { data: &px, width: 640, height: 360, stride: 2560, fourcc: fourcc::XRGB8888 });
            enc.encode(&f, None, pts, &mut out).map_err(|e| e.0)?;
            let key = avc::annexb_to_sample(VideoCodec::H264, &out.data, &mut sample) || out.keyframe;
            w.write_video(&sample, pts, key).map_err(|e| e.to_string())?;
            for p in (pts / 20_000_000)..((k + 1) * 1_000_000_000 / 30 / 20_000_000) {
                for (t, level) in [(0, 0.3), (1, 0.15), (2, 0.15)] {
                    let pcm: Vec<f32> = (0..FRAME_SAMPLES).flat_map(|i| [((i as f32) * 0.06).sin() * level; 2]).collect();
                    let opus = opus[t].as_mut().map_err(|e| e.0.clone())?;
                    opus.encode_frame(&pcm, &mut packet).map_err(|e| e.0)?;
                    w.write_audio(t, &packet, p * 20_000_000, FRAME_SAMPLES as u32).map_err(|e| e.to_string())?;
                }
            }
        }
        w.end_at(8_000_000_000);
        w.finish().map(|_| ()).map_err(|e| e.to_string())
    }
}
