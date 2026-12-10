//! Short vertical clips (9:16) cut out of a finished recording: each stretch is read back ([`cast_capture::clip`]), from the
//! recording's own 9:16 file when it has one (else the middle of the picture, or all of it between bars), its captions
//! drawn on it, and encoded again by the encoder the recordings use, to a file of its own next to the recording.
//!
//! A clip is written under a hidden name and takes its own only once whole; stopped or failed, nothing of it stays. All of
//! it on the thread that asks (never the GTK one).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use cast_capture::clip::Fit;
use cast_capture::clip::{self, Stopped};
use cast_core::formats::VERTICAL_CANVAS;
use cast_core::{fourcc, tr, EncoderKind, ShmFrame, VideoCodec, VideoFrame};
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
    let (source, fit) = match &own {
        Some(p) => (p.as_path(), Fit::Bars),
        None => (clip.recording.as_path(), clip.fit),
    };
    if info.video().is_none() && own.is_none() {
        return Err(failed(tr("The recording has no picture.").into()));
    }
    let fps = info.video().map_or(60, |v| crate::project_export::nominal_fps(v.usual_frame_ms(), v.samples, v.duration_s()));
    let span = (Duration::from_secs_f64(from), Duration::from_secs_f64(to));
    let length = span.1.saturating_sub(span.0).as_nanos() as u64;
    // the sound first (quick to read): it goes in between the pictures
    // (a recording's mix, which has every sound: its other tracks are the same sounds apart)
    let sound = clip::read_sound(&clip.recording, span, info.mix().map(|t| t.id), cancel)?;
    let bands = bands(&clip.captions, from, to).map_err(failed)?;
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
    let mut band = 0;
    let n = clip::read_pictures(source, span, (w, h), fit, cancel, |pts, px| {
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
