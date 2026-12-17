//! The formats a scene is recorded in at the same time, from the same captures: the scene's own canvas (16:9, the main
//! file), a vertical 1080 × 1920 one (9:16: Shorts, Reels) and a square 1080 × 1080 one (1:1: a feed). Each layer may
//! have a place of its own in each of the other two; in a format where it has none it goes where the whole 16:9
//! canvas, scaled to fit that format's canvas and centred, puts it (nothing of the scene is cut: bands above and
//! below), so a scene laid out only in 16:9 records the same picture, whole, in every format, until the person lays
//! it out there.

use serde::{Deserialize, Serialize};

use crate::Place;

/// One of the formats a scene is recorded in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Format {
    /// The scene's own canvas (its width × height): the main file.
    #[serde(rename = "16:9")]
    Landscape,
    /// 1080 × 1920.
    #[serde(rename = "9:16")]
    Vertical,
    /// 1080 × 1080.
    #[serde(rename = "1:1")]
    Square,
}

/// The vertical format's canvas.
pub const VERTICAL_CANVAS: (u32, u32) = (1080, 1920);
/// The square format's canvas.
pub const SQUARE_CANVAS: (u32, u32) = (1080, 1080);

impl Format {
    /// Every format, the main one first (the order of a recording's files, of its canvases and of a preview's parts).
    pub const ALL: [Format; 3] = [Format::Landscape, Format::Vertical, Format::Square];

    /// As requests and files name it: "16:9", "9:16", "1:1".
    pub fn name(self) -> &'static str {
        match self {
            Format::Landscape => "16:9",
            Format::Vertical => "9:16",
            Format::Square => "1:1",
        }
    }

    pub fn parse(s: &str) -> Option<Format> {
        Format::ALL.into_iter().find(|f| f.name() == s)
    }

    /// What its file's name gets after the main one's ("9x16"): a name has no colon.
    pub fn file_tag(self) -> &'static str {
        match self {
            Format::Landscape => "16x9",
            Format::Vertical => "9x16",
            Format::Square => "1x1",
        }
    }

    /// Its place in [`Format::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// Its bit in a set of formats ([`FormatSet`]).
    pub fn bit(self) -> u32 {
        1 << self.index()
    }

    /// Its canvas, for a scene whose own canvas is `main` (the main format's is the scene's).
    pub fn canvas(self, main: (u32, u32)) -> (u32, u32) {
        match self {
            Format::Landscape => main,
            Format::Vertical => VERTICAL_CANVAS,
            Format::Square => SQUARE_CANVAS,
        }
    }
}

/// A set of formats, as bits ([`Format::bit`]); the main format is always in a recording's.
pub type FormatSet = u32;

/// The formats of `set`, in [`Format::ALL`]'s order.
pub fn formats_of(set: FormatSet) -> impl Iterator<Item = Format> {
    Format::ALL.into_iter().filter(move |f| set & f.bit() != 0)
}

/// A layer's places in the other formats than the main one, each in that format's canvas pixels (none: the fitted
/// place, [`fitted_place`]). A key that is no format is refused, never silently dropped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatPlaces {
    #[serde(rename = "9:16", default, skip_serializing_if = "Option::is_none")]
    pub vertical: Option<Place>,
    #[serde(rename = "1:1", default, skip_serializing_if = "Option::is_none")]
    pub square: Option<Place>,
}

impl FormatPlaces {
    /// No place of its own in any other format.
    pub fn is_empty(&self) -> bool {
        self.vertical.is_none() && self.square.is_none()
    }

    /// Its own place in `f` (never one for the main format: that is the layer's `place`).
    pub fn get(&self, f: Format) -> Option<Place> {
        match f {
            Format::Landscape => None,
            Format::Vertical => self.vertical,
            Format::Square => self.square,
        }
    }

    /// Where its own place in `f` is kept (None for the main format).
    pub fn slot(&mut self, f: Format) -> Option<&mut Option<Place>> {
        match f {
            Format::Landscape => None,
            Format::Vertical => Some(&mut self.vertical),
            Format::Square => Some(&mut self.square),
        }
    }
}

/// Where a layer at `place` on the main canvas (`main`) goes in format `f` when it has no place of its own there: the
/// whole main canvas scaled to fit `f`'s canvas and centred (for the main format, `place` itself). Always a place the
/// canvas takes ([`place_fits`]) when `place` was one on the main canvas.
pub fn fitted_place(place: Place, main: (u32, u32), f: Format) -> Place {
    if f == Format::Landscape {
        return place;
    }
    let (mw, mh) = (f64::from(main.0.max(1)), f64::from(main.1.max(1)));
    let (cw, ch) = f.canvas(main);
    let s = (f64::from(cw) / mw).min(f64::from(ch) / mh);
    let (ox, oy) = ((f64::from(cw) - mw * s) / 2.0, (f64::from(ch) - mh * s) / 2.0);
    let width = ((f64::from(place.width) * s).round() as u32).clamp(1, 4 * cw);
    let height = ((f64::from(place.height) * s).round() as u32).clamp(1, 4 * ch);
    // at least a pixel of it on the canvas, on whichever side it sticks out
    let x = (f64::from(place.x) * s + ox).round().clamp(1.0 - f64::from(width), f64::from(cw - 1)) as i32;
    let y = (f64::from(place.y) * s + oy).round().clamp(1.0 - f64::from(height), f64::from(ch - 1)) as i32;
    Place { x, y, width, height }
}

/// A layer's place in format `f`: its own there, or the fitted one.
pub fn place_in(place: Place, places: &FormatPlaces, main: (u32, u32), f: Format) -> Place {
    places.get(f).unwrap_or_else(|| fitted_place(place, main, f))
}

/// Whether a `canvas` takes `r` as a layer's place: not empty, at most four canvases big, and something of it on the
/// canvas (it may stick out of any side: the canvas cuts it).
pub fn place_fits(r: Place, canvas: (u32, u32)) -> bool {
    let (w, h) = canvas;
    r.width > 0
        && r.height > 0
        && r.width <= 4 * w
        && r.height <= 4 * h
        && r.x < i32::try_from(w).unwrap_or(i32::MAX)
        && r.y < i32::try_from(h).unwrap_or(i32::MAX)
        && r.right() > 0
        && r.bottom() > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_named_as_requests_and_files_name_them() {
        for f in Format::ALL {
            assert_eq!(Format::parse(f.name()), Some(f));
            assert_eq!(serde_json::to_value(f).unwrap(), serde_json::json!(f.name()));
            assert!(!f.file_tag().contains(':'));
        }
        assert_eq!(Format::parse("4:5"), None);
        assert_eq!(Format::Vertical.canvas((1280, 720)), (1080, 1920));
        assert_eq!(Format::Landscape.canvas((1280, 720)), (1280, 720));
        assert_eq!(formats_of(Format::Landscape.bit() | Format::Square.bit()).collect::<Vec<_>>(), [Format::Landscape, Format::Square]);
    }

    #[test]
    fn a_layer_without_a_place_of_its_own_goes_where_the_whole_canvas_fitted_puts_it() {
        let main = (1920, 1080);
        let whole = Place { x: 0, y: 0, width: 1920, height: 1080 };
        // the 16:9 canvas fitted in 1080 × 1920: 1080 × 608, its top at 656
        assert_eq!(fitted_place(whole, main, Format::Vertical), Place { x: 0, y: 656, width: 1080, height: 608 });
        assert_eq!(fitted_place(whole, main, Format::Square), Place { x: 0, y: 236, width: 1080, height: 608 });
        assert_eq!(fitted_place(whole, main, Format::Landscape), whole);
        let corner = Place { x: 1408, y: 778, width: 480, height: 270 };
        assert_eq!(fitted_place(corner, main, Format::Square), Place { x: 792, y: 674, width: 270, height: 152 });
        // its own place wins
        let own = Place { x: 40, y: 1500, width: 1000, height: 380 };
        let places = FormatPlaces { vertical: Some(own), square: None };
        assert_eq!(place_in(corner, &places, main, Format::Vertical), own);
        assert_eq!(place_in(corner, &places, main, Format::Square), fitted_place(corner, main, Format::Square));
        // whatever the main place the canvas takes, the fitted one is taken too
        for (x, y, w, h) in [(0, 0, 1, 1), (1919, 1079, 7680, 4320), (1900, 0, 16, 16), (0, 1079, 1920, 2)] {
            let p = Place { x, y, width: w, height: h };
            assert!(place_fits(p, main));
            for f in Format::ALL {
                assert!(place_fits(fitted_place(p, main, f), f.canvas(main)), "{p:?} in {f:?}");
            }
        }
    }

    #[test]
    fn places_read_and_write_as_the_engine_and_the_app_send_them() {
        let p: FormatPlaces = serde_json::from_value(serde_json::json!({"9:16": {"x": 0, "y": 0, "width": 1080, "height": 960}})).unwrap();
        assert_eq!(p.vertical, Some(Place { x: 0, y: 0, width: 1080, height: 960 }));
        assert_eq!(p.square, None);
        assert_eq!(serde_json::to_value(p).unwrap(), serde_json::json!({"9:16": {"x": 0, "y": 0, "width": 1080, "height": 960}}));
        assert!(FormatPlaces::default().is_empty() && !p.is_empty());
        // a key that is no format is refused
        assert!(serde_json::from_value::<FormatPlaces>(serde_json::json!({"4:5": {"x": 0, "y": 0, "width": 1, "height": 1}})).is_err());
        assert!(!place_fits(Place { x: 1080, y: 0, width: 10, height: 10 }, SQUARE_CANVAS));
        assert!(!place_fits(Place { x: 0, y: 0, width: 0, height: 10 }, SQUARE_CANVAS));
        // a place written before (unsigned) reads the same; a negative corner reads too
        let p: FormatPlaces = serde_json::from_value(serde_json::json!({"1:1": {"x": -300, "y": -20, "width": 400, "height": 200}})).unwrap();
        assert_eq!(p.square, Some(Place { x: -300, y: -20, width: 400, height: 200 }));
    }

    /// A layer may stick out of every edge the same way: something of it on the canvas is all a canvas asks, past the
    /// left and the top as past the right and the bottom; one wholly off any edge is refused.
    #[test]
    fn a_place_sticks_out_of_every_edge_alike() {
        let c = (1920, 1080);
        let p = |x, y, w, h| Place { x, y, width: w, height: h };
        for ok in [p(-639, 0, 640, 360), p(1919, 0, 640, 360), p(0, -359, 640, 360), p(0, 1079, 640, 360), p(-3000, -1000, 7680, 4320)] {
            assert!(place_fits(ok, c), "{ok:?}");
        }
        for off in [p(-640, 0, 640, 360), p(1920, 0, 640, 360), p(0, -360, 640, 360), p(0, 1080, 640, 360)] {
            assert!(!place_fits(off, c), "{off:?}");
        }
        // fitted into another format, a place off the left or top stays partly on that canvas too
        for pl in [p(-600, -300, 640, 360), p(1900, 1060, 640, 360)] {
            for f in Format::ALL {
                assert!(place_fits(fitted_place(pl, c, f), f.canvas(c)), "{pl:?} {f:?}");
            }
        }
        assert_eq!(Place::from(crate::Rect { x: 5, y: 6, width: 7, height: 8 }), p(5, 6, 7, 8));
    }
}
