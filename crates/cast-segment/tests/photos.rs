//! The segmentation on real photos, against hand-marked boxes. The photos (public domain and CC0, from Wikimedia
//! Commons) stay out of the repository; docs/MODELO-SEGMENTACAO.md says where they come from and how to turn them
//! into the PPM frames this test reads. Opt-in:
//!
//! ```sh
//! KALANGO_SEGMENT_PHOTOS=<folder with the .ppm frames> \
//!     cargo test -p cast-segment --test photos -- --ignored --nocapture
//! ```

#[path = "support/ppm.rs"]
mod ppm;

use std::path::PathBuf;

use cast_segment::Segmenter;

/// A box in coordinates relative to the frame: left, top, right, bottom (0..1).
type Area = (f32, f32, f32, f32);

struct Photo {
    file: &'static str,
    /// Around the whole person, with a margin: person pixels outside it are false positives.
    person: Option<Area>,
    /// Surely the person (face, chest, legs): how much of them the mask covers.
    cores: &'static [Area],
    /// The least share of the cores the mask must cover.
    min_core: f64,
    /// The most share of the pixels outside `person` (of all pixels when there is no person) that may be person.
    max_outside: f64,
}

/// The frames and their hand-marked boxes (drawn over each photo and its mask to check them; see the doc).
const PHOTOS: &[Photo] = &[
    // Kjell Lindgren in Kibo, 16:9, the whole frame: a person about 3 m away in a cluttered module
    Photo {
        file: "lindgren-full.ppm",
        person: Some((0.38, 0.44, 0.64, 1.0)),
        cores: &[(0.49, 0.50, 0.545, 0.63), (0.44, 0.70, 0.59, 0.94)],
        min_core: 0.85,
        max_outside: 0.01,
    },
    // the same photo cropped to webcam distance (x 0.16–0.86, y 0.30–1.0 of the original, still 16:9)
    Photo {
        file: "lindgren-close.ppm",
        person: Some((0.314, 0.2, 0.686, 1.0)),
        cores: &[(0.471, 0.286, 0.55, 0.471), (0.4, 0.571, 0.614, 0.914)],
        min_core: 0.95,
        max_outside: 0.05,
    },
    // Joe Acaba in Columbus, 3:2 (squeezed into the 16:9 model), an arm stretched out, holding a device. The cores
    // are head and chest: the model is made for head-and-shoulders framing, and his seated legs come out soft
    // (mean 0.42 in the box 0.46–0.60 × 0.57–0.72, just under the 50 % line; see the doc)
    Photo {
        file: "acaba.ppm",
        person: Some((0.20, 0.13, 0.69, 0.95)),
        cores: &[(0.47, 0.18, 0.52, 0.29), (0.53, 0.30, 0.64, 0.52)],
        min_core: 0.85,
        max_outside: 0.03,
    },
    // no one: a dim office in portrait orientation, and a desk with a computer and books
    Photo { file: "office-dark.ppm", person: None, cores: &[], min_core: 0.0, max_outside: 0.005 },
    Photo { file: "office-desk.ppm", person: None, cores: &[], min_core: 0.0, max_outside: 0.005 },
];

fn inside((left, top, right, bottom): Area, u: f32, v: f32) -> bool {
    (left..right).contains(&u) && (top..bottom).contains(&v)
}

#[test]
#[ignore = "needs the photos: KALANGO_SEGMENT_PHOTOS=<folder> (see docs/MODELO-SEGMENTACAO.md)"]
fn real_photos_against_hand_marked_boxes() {
    let folder = PathBuf::from(std::env::var_os("KALANGO_SEGMENT_PHOTOS").expect("KALANGO_SEGMENT_PHOTOS not set"));
    let mut segmenter = Segmenter::new().expect("model");
    let (width, height) = segmenter.mask_size();
    let mut failures = Vec::new();
    for photo in PHOTOS {
        let frame = ppm::read(&folder.join(photo.file)).expect("photo");
        let mask = segmenter.segment(&frame.rgba, frame.width, frame.height, frame.width as usize * 4).to_vec();
        // the whole frame is squeezed into the mask, so relative coordinates are the same in both
        let (mut core, mut core_total, mut outside, mut outside_total, mut person, mut person_inside) = (0, 0, 0, 0, 0, 0);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let (u, v) = ((x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32);
                let is_person = mask[y * width as usize + x] >= 128;
                person += usize::from(is_person);
                if photo.cores.iter().any(|&area| inside(area, u, v)) {
                    core_total += 1;
                    core += usize::from(is_person);
                }
                if photo.person.is_some_and(|area| inside(area, u, v)) {
                    person_inside += usize::from(is_person);
                } else {
                    outside_total += 1;
                    outside += usize::from(is_person);
                }
            }
        }
        let core_share = if core_total == 0 { 1.0 } else { core as f64 / core_total as f64 };
        let outside_share = outside as f64 / outside_total as f64;
        let inside_share = if person == 0 { 0.0 } else { person_inside as f64 / person as f64 };
        println!(
            "{:20} {}×{}: person {:5.1} % of the frame; cores covered {:5.1} %; person pixels inside the box \
             {:5.1} %; outside the box {:5.2} % is person",
            photo.file,
            frame.width,
            frame.height,
            100.0 * person as f64 / mask.len() as f64,
            100.0 * core_share,
            100.0 * inside_share,
            100.0 * outside_share,
        );
        if core_share < photo.min_core || outside_share > photo.max_outside {
            failures.push(photo.file);
        }
    }
    assert!(failures.is_empty(), "below the marks: {failures:?}");
}
