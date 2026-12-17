//! The live output's FLV bodies, checked by an ordinary reader (ffprobe) through a file.

use std::process::Command;

use cast_core::VideoCodec;
use cast_mux::{avc, flv};

const PARAMS: &[u8] =
    &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0x84, 0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

#[test]
fn an_flv_of_our_bodies_is_read_by_ffprobe() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cast-flv");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("live.flv");
    let mut f = flv::FlvFile::new(std::fs::File::create(&path).unwrap(), false).unwrap();
    f.tag(flv::TAG_SCRIPT, 0, &flv::metadata(1920, 1080, 60.0, 6000.0, false)).unwrap();
    f.tag(flv::TAG_VIDEO, 0, &flv::video_header(&avc::avcc(PARAMS).unwrap())).unwrap();
    let mut sample = Vec::new();
    for i in 0..120u32 {
        let key = i % 60 == 0;
        let au = [&[0u8, 0, 0, 1, if key { 0x65 } else { 0x41 }][..], &[i as u8; 300][..]].concat();
        avc::annexb_to_sample(VideoCodec::H264, &au, &mut sample);
        f.tag(flv::TAG_VIDEO, i * 1000 / 60, &flv::video_frame(&sample, key, 0)).unwrap();
    }
    drop(f);
    assert!(Command::new("ffprobe").arg("-version").output().is_ok_and(|o| o.status.success()), "ffprobe is required (package ffmpeg)");
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_packets",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,width,height,nb_read_packets",
            "-of",
            "csv=p=0",
        ])
        .arg(&path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("h264,1920,1080,120"), "ffprobe read: {text:?} {}", String::from_utf8_lossy(&out.stderr));
}
