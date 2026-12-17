//! One sound track of a recording, in a file of its own: what an editor takes as one sound (DaVinci Resolve, Premiere
//! and Final Cut read one track of a file at a time, if at all). The very Opus packets the recording holds, at their
//! very times, copied from its fragments as the writer made them (never decoded, never re-encoded), into a file the
//! writer makes: it starts where the track starts (the recording's start: every track of it does) and is as long.

use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use crate::recover::{box_at, header_config, writer_fragment, writer_header_len, MAX_FRAGMENT_DATA, MAX_INDEX};
use crate::{Config, Writer, AUDIO_TIMESCALE};

/// How long the copy's fragments are.
const FRAGMENT_NS: u64 = 2_000_000_000;

fn refuse(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// Copies sound track `index` (among the recording's sound tracks, from 0) of the recording at `src` to a new file at
/// `dst` (never over a file there), named as in the recording; how many packets it holds. Only what the writer made is
/// read: its header byte for byte ([`writer_header_len`]), then its published fragments one after the other while each
/// is the writer's form; what follows (the seek index, a torn tail) ends the copy. A track with nothing in it is refused.
pub fn copy_sound(src: &Path, index: usize, dst: &Path) -> io::Result<u64> {
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(src)?;
    let len = f.metadata()?.len();
    let not_ours = || refuse(cast_core::tr("not a recording of Kalango Cast"));
    let header = writer_header_len(&f, true).ok_or_else(not_ours)?;
    let mut head = vec![0u8; header as usize];
    f.read_exact_at(&mut head, 0)?;
    let (config, _) = header_config(&head).ok_or_else(not_ours)?;
    let info = crate::inspect::inspect_open(&f, true)?;
    let (Some(track), Some(id)) = (config.audio.get(index), info.audio().nth(index).map(|t| t.id)) else {
        return Err(refuse(cast_core::tr("the recording has no such sound track")));
    };
    let out = Config { video: None, audio: vec![track.clone()], fragment_ns: FRAGMENT_NS, sync: false };
    let mut w: Option<Writer> = None;
    let mut copied = 0u64;
    let (mut at, mut data) = (header, Vec::new());
    while let Some((size, kind)) = box_at(&f, at, len) {
        if &kind != b"moof" || size > MAX_INDEX {
            break;
        }
        let Some((mdat, data_kind)) = box_at(&f, at + size, len) else { break };
        if &data_kind != b"mdat" || mdat - 8 > MAX_FRAGMENT_DATA {
            break;
        }
        let mut index_box = vec![0u8; size as usize];
        f.read_exact_at(&mut index_box, at)?;
        let Some((_, runs)) = writer_fragment(&index_box) else { break };
        let total: u64 = runs.iter().flat_map(|r| r.samples.iter()).map(|s| u64::from(s.1)).sum();
        if total + 8 != mdat {
            break;
        }
        // (the tracks' data one after the other, in the index's order)
        let mut pos = at + size + 8;
        for run in &runs {
            let bytes: u64 = run.samples.iter().map(|s| u64::from(s.1)).sum();
            if run.track == id {
                data.resize(bytes as usize, 0);
                f.read_exact_at(&mut data, pos)?;
                let (mut t, mut o) = (run.start, 0usize);
                for &(duration, sz, _) in &run.samples {
                    let pts = cast_core::clock::ticks_to_ns(t, AUDIO_TIMESCALE);
                    let writer = match w.as_mut() {
                        Some(w) => w,
                        None => w.insert(Writer::create(dst, &out, false)?),
                    };
                    writer.write_audio(0, &data[o..o + sz as usize], pts, duration)?;
                    (t, o, copied) = (t + u64::from(duration), o + sz as usize, copied + 1);
                }
            }
            pos += bytes;
        }
        at += size + mdat;
    }
    let Some(w) = w else { return Err(refuse(cast_core::tr("the sound track has nothing in it"))) };
    w.finish()?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AudioTrack;
    use std::fs::File;

    /// A recording of `secs` with sound tracks `names`, packet `k` of track `a` telling both apart (and its time).
    fn record(path: &Path, names: &[&str], secs: u64) -> Vec<Vec<(u64, Vec<u8>)>> {
        let config = Config {
            video: None,
            audio: names.iter().map(|n| AudioTrack { channels: 2, pre_skip: 312, input_sample_rate: 48_000, name: n.to_string() }).collect(),
            fragment_ns: 1_000_000_000,
            sync: false,
        };
        let mut w = Writer::create(path, &config, false).unwrap();
        let mut sent = vec![Vec::new(); names.len()];
        for k in 0..secs * 50 {
            for (a, s) in sent.iter_mut().enumerate() {
                let p = vec![0xfc, a as u8, (k >> 8) as u8, k as u8, 0x55];
                w.write_audio(a, &p, k * 20_000_000, 960).unwrap();
                s.push((k * 960, p));
            }
        }
        w.finish().unwrap();
        sent
    }

    /// Every packet of a file the writer made, by track: its decode time and its bytes.
    fn packets(path: &Path) -> Vec<Vec<(u64, Vec<u8>)>> {
        let f = File::open(path).unwrap();
        let len = f.metadata().unwrap().len();
        let info = crate::inspect::inspect_open(&f, true).unwrap();
        let ids: Vec<u32> = info.audio().map(|t| t.id).collect();
        let mut out = vec![Vec::new(); ids.len()];
        let mut at = writer_header_len(&f, true).unwrap();
        while let Some((size, kind)) = box_at(&f, at, len) {
            if &kind != b"moof" {
                break;
            }
            let mut b = vec![0u8; size as usize];
            f.read_exact_at(&mut b, at).unwrap();
            let (_, runs) = writer_fragment(&b).unwrap();
            let (mdat, _) = box_at(&f, at + size, len).unwrap();
            let mut pos = at + size + 8;
            for run in &runs {
                let k = ids.iter().position(|i| *i == run.track).unwrap();
                let mut t = run.start;
                for &(d, sz, _) in &run.samples {
                    let mut p = vec![0u8; sz as usize];
                    f.read_exact_at(&mut p, pos).unwrap();
                    out[k].push((t, p));
                    (t, pos) = (t + u64::from(d), pos + u64::from(sz));
                }
            }
            at += size + mdat;
        }
        out
    }

    /// Each sound track copied alone: the same packets, byte for byte, at the same times, from the start to the end,
    /// named as in the recording; nothing over a file that is there; a track that is not there is refused.
    #[test]
    fn a_sound_track_is_copied_to_a_file_of_its_own_packet_for_packet() {
        let d = cast_core::testing::path("extract-sound");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("Aula.mp4");
        let names = ["Mistura", "Som do computador", "Microfone"];
        let sent = record(&src, &names, 5);
        for (k, name) in names.iter().enumerate() {
            let dst = d.join(format!("Aula · faixa {k}.mp4"));
            assert_eq!(copy_sound(&src, k, &dst).unwrap(), 250, "{name}: every packet");
            let got = packets(&dst);
            assert_eq!(got.len(), 1, "{name}: one sound track");
            assert_eq!(got[0], sent[k], "{name}: the very packets at their times");
            let i = crate::inspect::inspect_file(&dst).unwrap();
            assert!(i.is_ours() && i.video().is_none());
            let t = i.audio().next().unwrap();
            assert_eq!((t.name.as_str(), t.channels, t.samples, t.start_s(), t.end_s()), (*name, 2, 250, 0.0, 5.0));
            assert!(copy_sound(&src, k, &dst).is_err(), "never over a file that is there");
        }
        assert!(copy_sound(&src, 3, &d.join("none.mp4")).is_err() && !d.join("none.mp4").exists());
        std::fs::write(d.join("other.mp4"), b"\0\0\0\x10ftypisom\0\0\0\0").unwrap();
        assert!(copy_sound(&d.join("other.mp4"), 0, &d.join("x.mp4")).is_err() && !d.join("x.mp4").exists());
    }
}
