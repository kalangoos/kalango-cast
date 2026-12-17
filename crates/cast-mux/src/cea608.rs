//! Live captions as a separate track of the live's H.264 (the Captions page's "Separate track on the live"): each
//! caption becomes CEA-608 (data channel CC1, pop-on: loaded off screen, then shown whole), carried in the CEA-708
//! `cc_data` of an ATSC A/53 user-data SEI (`GA94`) placed in the video frames as they go out. That is what RTMP
//! ingest (YouTube, Twitch) and players read as closed captions the audience turns on and off; `ffmpeg`'s `cc_dec`
//! decodes it (the tests check it with a real stream).
//!
//! Only the 608 part is written: the `cc_data` around it is 708's transport, but no DTVCC service is filled in (a 708
//! decoder that reads only DTVCC shows nothing; every one in use falls back to the 608 channel).
//!
//! CEA-608 carries two bytes a frame at 30 frames a second: at most one pair goes out each 1/30 s whatever the frame
//! rate (at 60 frames, on every other frame). A caption is at most [`MAX_ROWS`] rows of [`COLUMNS`] characters at a
//! time (a longer one goes as several screens, one after the other); control codes and the accented letters that
//! need them are sent twice, as the standard asks (a decoder drops the repeat). A caption that would wait more than
//! [`MAX_BACKLOG`] pairs behind the ones still going out replaces them: a live caption that late says nothing.
//!
//! Letters: CEA-608's basic set has á é í ó ú ç ñ Ñ; à è â ê î ô û are its special characters; ã õ Ã Õ Á É Ç À …
//! its extended ones (sent after a plain letter that a decoder without them keeps). Anything else becomes the nearest
//! plain letter, or is left out. The words are never changed otherwise (no censoring).

use std::collections::VecDeque;

/// Characters in a row.
pub const COLUMNS: usize = 32;
/// Rows shown at a time.
pub const MAX_ROWS: usize = 3;
/// The most pairs waiting to go out (10 s at 30 a second).
pub const MAX_BACKLOG: usize = 300;
/// A caption on screen is erased after this long without a new one (a pause in the speech).
pub const HOLD_NS: u64 = 6_000_000_000;
/// The shortest time between two pairs (30 a second, a little early for a frame rate that jitters).
const PAIR_GAP_NS: u64 = 31_000_000;

/// Control codes of data channel 1 (first byte 0x14).
const RCL: [u8; 2] = [0x14, 0x20];
const EDM: [u8; 2] = [0x14, 0x2C];
const ENM: [u8; 2] = [0x14, 0x2E];
const EOC: [u8; 2] = [0x14, 0x2F];
/// Deletes to the end of the row.
const DER: [u8; 2] = [0x14, 0x24];
/// The pairs that take everything off ([`Encoder::clear`]).
pub const ERASE_PAIRS: usize = 6 + 2 * MAX_ROWS * 4;

/// `b` with its top bit set so it has an odd number of ones (CEA-608's parity).
pub fn parity(b: u8) -> u8 {
    let b = b & 0x7F;
    if b.count_ones() % 2 == 0 {
        b | 0x80
    } else {
        b
    }
}

/// How a character is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    /// One byte of the basic set.
    Basic(u8),
    /// A special character: the pair (0x11, this).
    Special(u8),
    /// An extended character: a plain letter (what a decoder without the set keeps), then the pair (set, code) that
    /// replaces it.
    Extended(u8, u8, u8),
}

/// The basic set's own letters where ASCII has others.
const BASIC: [(char, u8); 10] =
    [('á', 0x2A), ('é', 0x5C), ('í', 0x5E), ('ó', 0x5F), ('ú', 0x60), ('ç', 0x7B), ('÷', 0x7C), ('Ñ', 0x7D), ('ñ', 0x7E), ('█', 0x7F)];
/// The special characters (0x11, 0x30 …).
const SPECIAL: [(char, u8); 15] = [
    ('®', 0x30),
    ('°', 0x31),
    ('½', 0x32),
    ('¿', 0x33),
    ('™', 0x34),
    ('¢', 0x35),
    ('£', 0x36),
    ('♪', 0x37),
    ('à', 0x38),
    ('è', 0x3A),
    ('â', 0x3B),
    ('ê', 0x3C),
    ('î', 0x3D),
    ('ô', 0x3E),
    ('û', 0x3F),
];
/// The extended characters: (character, set, code, the plain letter sent first).
const EXTENDED: [(char, u8, u8, u8); 64] = [
    ('Á', 0x12, 0x20, b'A'),
    ('É', 0x12, 0x21, b'E'),
    ('Ó', 0x12, 0x22, b'O'),
    ('Ú', 0x12, 0x23, b'U'),
    ('Ü', 0x12, 0x24, b'U'),
    ('ü', 0x12, 0x25, b'u'),
    ('‘', 0x12, 0x26, b'\''),
    ('¡', 0x12, 0x27, b'!'),
    ('*', 0x12, 0x28, b'.'),
    ('’', 0x12, 0x29, b'\''),
    ('—', 0x12, 0x2A, b'-'),
    ('©', 0x12, 0x2B, b'c'),
    ('℠', 0x12, 0x2C, b's'),
    ('•', 0x12, 0x2D, b'.'),
    ('“', 0x12, 0x2E, b'"'),
    ('”', 0x12, 0x2F, b'"'),
    ('À', 0x12, 0x30, b'A'),
    ('Â', 0x12, 0x31, b'A'),
    ('Ç', 0x12, 0x32, b'C'),
    ('È', 0x12, 0x33, b'E'),
    ('Ê', 0x12, 0x34, b'E'),
    ('Ë', 0x12, 0x35, b'E'),
    ('ë', 0x12, 0x36, b'e'),
    ('Î', 0x12, 0x37, b'I'),
    ('Ï', 0x12, 0x38, b'I'),
    ('ï', 0x12, 0x39, b'i'),
    ('Ô', 0x12, 0x3A, b'O'),
    ('Ù', 0x12, 0x3B, b'U'),
    ('ù', 0x12, 0x3C, b'u'),
    ('Û', 0x12, 0x3D, b'U'),
    ('«', 0x12, 0x3E, b'"'),
    ('»', 0x12, 0x3F, b'"'),
    ('Ã', 0x13, 0x20, b'A'),
    ('ã', 0x13, 0x21, b'a'),
    ('Í', 0x13, 0x22, b'I'),
    ('Ì', 0x13, 0x23, b'I'),
    ('ì', 0x13, 0x24, b'i'),
    ('Ò', 0x13, 0x25, b'O'),
    ('ò', 0x13, 0x26, b'o'),
    ('Õ', 0x13, 0x27, b'O'),
    ('õ', 0x13, 0x28, b'o'),
    ('{', 0x13, 0x29, b'('),
    ('}', 0x13, 0x2A, b')'),
    ('\\', 0x13, 0x2B, b'/'),
    ('^', 0x13, 0x2C, b' '),
    ('_', 0x13, 0x2D, b'-'),
    ('|', 0x13, 0x2E, b'!'),
    ('~', 0x13, 0x2F, b'-'),
    ('Ä', 0x13, 0x30, b'A'),
    ('ä', 0x13, 0x31, b'a'),
    ('Ö', 0x13, 0x32, b'O'),
    ('ö', 0x13, 0x33, b'o'),
    ('ß', 0x13, 0x34, b's'),
    ('¥', 0x13, 0x35, b'Y'),
    ('¤', 0x13, 0x36, b'o'),
    ('│', 0x13, 0x37, b'!'),
    ('Å', 0x13, 0x38, b'A'),
    ('å', 0x13, 0x39, b'a'),
    ('Ø', 0x13, 0x3A, b'O'),
    ('ø', 0x13, 0x3B, b'o'),
    ('┌', 0x13, 0x3C, b'+'),
    ('┐', 0x13, 0x3D, b'+'),
    ('└', 0x13, 0x3E, b'+'),
    ('┘', 0x13, 0x3F, b'+'),
];
/// Letters no set has, as the nearest plain one.
const NEAREST: [(char, &str); 12] = [
    ('…', "..."),
    ('–', "-"),
    ('´', "'"),
    ('`', "'"),
    ('Ñ', "N"),
    ('œ', "oe"),
    ('Œ', "OE"),
    ('æ', "ae"),
    ('Æ', "AE"),
    ('ÿ', "y"),
    ('ý', "y"),
    ('Ý', "Y"),
];

/// How `c` is sent; None when no set has it (see [`plain`]).
pub fn glyph(c: char) -> Option<Glyph> {
    if let Some((_, b)) = BASIC.iter().find(|(x, _)| *x == c) {
        return Some(Glyph::Basic(*b));
    }
    if let Some((_, b)) = SPECIAL.iter().find(|(x, _)| *x == c) {
        return Some(Glyph::Special(*b));
    }
    if let Some((_, set, code, first)) = EXTENDED.iter().find(|(x, ..)| *x == c) {
        return Some(Glyph::Extended(*first, *set, *code));
    }
    // ASCII, but for the places the basic set gave to other letters (they are extended characters above)
    (c.is_ascii() && (' '..='}').contains(&c) && !matches!(c, '*' | '\\' | '^' | '_' | '`' | '{' | '|' | '}')).then_some(Glyph::Basic(c as u8))
}

/// `text` as letters CEA-608 has: each one it has as it is, the others as the nearest (left out when there is none),
/// on one line.
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_whitespace() {
            out.push(' ');
        } else if glyph(c).is_some() {
            out.push(c);
        } else if let Some((_, s)) = NEAREST.iter().find(|(x, _)| *x == c) {
            out.push_str(s);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` in rows of at most [`COLUMNS`] characters (words kept whole; a longer word is cut).
pub fn rows(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut row = String::new();
    for word in plain(text).split(' ').filter(|w| !w.is_empty()) {
        let mut word: Vec<char> = word.chars().collect();
        while word.len() > COLUMNS {
            if !row.is_empty() {
                out.push(std::mem::take(&mut row));
            }
            out.push(word.drain(..COLUMNS).collect());
        }
        let len = row.chars().count();
        if len > 0 && len + 1 + word.len() > COLUMNS {
            out.push(std::mem::take(&mut row));
        }
        if !row.is_empty() {
            row.push(' ');
        }
        row.extend(word);
    }
    if !row.is_empty() {
        out.push(row);
    }
    out
}

/// The preamble address code that puts the cursor at `row` (1 to 15) and `column` (a multiple of 4), white.
fn pac(row: usize, column: usize) -> [u8; 2] {
    const FIRST: [u8; 15] = [0x11, 0x11, 0x12, 0x12, 0x15, 0x15, 0x16, 0x16, 0x17, 0x17, 0x10, 0x13, 0x13, 0x14, 0x14];
    let row = row.clamp(1, 15);
    // rows 11 and 12 are the first of their pair; the others alternate (0x40, 0x60)
    let second_half = matches!(row, 2 | 4 | 6 | 8 | 10 | 13 | 15);
    let base = if second_half { 0x60 } else { 0x40 };
    [FIRST[row - 1], base | 0x10 | ((column.min(28) / 4) as u8) << 1]
}

/// The encoder of one live: the pairs waiting to go out, and what the screen shows.
#[derive(Debug)]
pub struct Encoder {
    queue: VecDeque<[u8; 2]>,
    /// When the last pair went out.
    last_ns: Option<u64>,
    /// When what the screen shows was put there (None: nothing shown).
    shown_ns: Option<u64>,
}

impl Default for Encoder {
    fn default() -> Encoder {
        Encoder { queue: VecDeque::with_capacity(MAX_BACKLOG * 2), last_ns: None, shown_ns: None }
    }
}

impl Encoder {
    /// Queues a caption: its rows, [`MAX_ROWS`] a screen, centred at the bottom (or the top: `top`).
    pub fn caption(&mut self, text: &str, top: bool) {
        let rows = rows(text);
        if rows.is_empty() {
            return;
        }
        let mut pairs: Vec<[u8; 2]> = Vec::with_capacity(rows.len() * 24 + 8);
        for screen in rows.chunks(MAX_ROWS) {
            // load the screen off the air, then flip it on
            twice(&mut pairs, RCL);
            twice(&mut pairs, ENM);
            let first_row = if top { 1 } else { 16 - screen.len() };
            for (k, row) in screen.iter().enumerate() {
                let column = (COLUMNS - row.chars().count()) / 2;
                twice(&mut pairs, pac(first_row + k, column / 4 * 4));
                // the rest of the centring: tab offsets 1 to 3
                if column % 4 > 0 {
                    twice(&mut pairs, [0x17, 0x20 + (column % 4) as u8]);
                }
                letters(&mut pairs, row);
            }
            twice(&mut pairs, EOC);
        }
        // a caption that would wait too long behind the others replaces them (they are late already)
        if self.queue.len() + pairs.len() > MAX_BACKLOG {
            self.queue.clear();
        }
        self.queue.extend(pairs.into_iter().map(|[a, b]| [parity(a), parity(b)]));
    }

    /// Forgets what waits to go out, and erases what the screen shows or was being sent (a caption half sent included):
    /// nothing said so far is read from here on.
    pub fn clear(&mut self) {
        let any = self.shown_ns.take().is_some() || !self.queue.is_empty();
        self.queue.clear();
        if any {
            // the screen, then what was loaded off it: by its own code, and row by row (the ones a caption may use), for a
            // decoder that does not know that code (ffmpeg's, which then shows the half sent caption with the next one)
            let rows = (1..=MAX_ROWS).chain(16 - MAX_ROWS..=15).flat_map(|row| [pac(row, 0), DER]);
            for code in [EDM, ENM, RCL].into_iter().chain(rows) {
                self.queue.extend([code.map(parity); 2]);
            }
            debug_assert_eq!(self.queue.len(), ERASE_PAIRS);
        }
    }

    /// Pairs waiting to go out.
    pub fn waiting(&self) -> usize {
        self.queue.len()
    }

    /// The pair for the frame at `pts_ns`, if one goes out with it: one each 1/30 s at most; when the screen has
    /// shown the last caption for [`HOLD_NS`], it is erased.
    pub fn next(&mut self, pts_ns: u64) -> Option<[u8; 2]> {
        if self.last_ns.is_some_and(|l| pts_ns < l.saturating_add(PAIR_GAP_NS) && pts_ns >= l) {
            return None;
        }
        if self.queue.is_empty() && self.shown_ns.is_some_and(|s| pts_ns >= s.saturating_add(HOLD_NS)) {
            self.shown_ns = None;
            let erase = [parity(EDM[0]), parity(EDM[1])];
            self.queue.extend([erase, erase]);
        }
        let pair = self.queue.pop_front()?;
        self.last_ns = Some(pts_ns);
        // the second of a flip's two codes: what was loaded is on screen now
        if pair == [parity(EOC[0]), parity(EOC[1])] && self.queue.front() != Some(&pair) {
            self.shown_ns = Some(pts_ns);
        }
        Some(pair)
    }
}

fn twice(out: &mut Vec<[u8; 2]>, code: [u8; 2]) {
    out.extend([code, code]);
}

/// The letters of `row` as pairs: two plain letters a pair, a special or extended character a pair of its own (sent
/// twice), a letter alone padded with a null.
fn letters(out: &mut Vec<[u8; 2]>, row: &str) {
    let mut held: Option<u8> = None;
    let put = |out: &mut Vec<[u8; 2]>, b: u8, held: &mut Option<u8>| match held.take() {
        Some(a) => out.push([a, b]),
        None => *held = Some(b),
    };
    for c in row.chars() {
        match glyph(c) {
            Some(Glyph::Basic(b)) => put(out, b, &mut held),
            Some(Glyph::Special(code)) => {
                if let Some(a) = held.take() {
                    out.push([a, 0]);
                }
                twice(out, [0x11, code]);
            }
            Some(Glyph::Extended(first, set, code)) => {
                put(out, first, &mut held);
                if let Some(a) = held.take() {
                    out.push([a, 0]);
                }
                twice(out, [set, code]);
            }
            None => {}
        }
    }
    if let Some(a) = held {
        out.push([a, 0]);
    }
}

/// How many `cc_data` entries a frame carries at `fps` (CEA-708: 600 a second, 20 at 30 frames).
pub fn cc_count(fps: u32) -> u8 {
    (600 / fps.max(1)).clamp(1, 31) as u8
}

/// The SEI NAL unit (no start code, no length) of a frame carrying `pair` in CC1 at `fps`, into `out` (cleared):
/// `user_data_registered_itu_t_t35` with the ATSC `GA94` `cc_data` (the 608 pair first, the rest unused 708 padding).
pub fn sei_into(pair: [u8; 2], fps: u32, out: &mut Vec<u8>) {
    let count = cc_count(fps);
    out.clear();
    // NAL header: SEI
    out.push(0x06);
    // payload type 4, then its size: country (1) + provider (2) + "GA94" (4) + type (1) + flags (1) + em_data (1) +
    // 3 per entry + marker (1)
    let size = 11 + 3 * usize::from(count);
    out.push(4);
    out.push(size as u8);
    let start = out.len();
    out.extend_from_slice(&[0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0xC0 | count, 0xFF]);
    // field 1, valid: the pair (cc_type 0)
    out.extend_from_slice(&[0xFC, pair[0], pair[1]]);
    for _ in 1..count {
        // unused DTVCC entries (cc_valid 0, cc_type 2)
        out.extend_from_slice(&[0xFA, 0x00, 0x00]);
    }
    out.push(0xFF);
    debug_assert_eq!(out.len() - start, size);
    // rbsp trailing bits
    out.push(0x80);
    emulation_prevention(out, 1);
}

/// Inserts an emulation prevention byte (0x03) wherever the payload from `from` on would hold 0x000000 to 0x000003.
fn emulation_prevention(nal: &mut Vec<u8>, from: usize) {
    let mut zeros = 0;
    let mut i = from;
    while i < nal.len() {
        if zeros >= 2 && nal[i] <= 3 {
            nal.insert(i, 3);
            zeros = 0;
            i += 1;
            continue;
        }
        zeros = if nal[i] == 0 { zeros + 1 } else { 0 };
        i += 1;
    }
}

/// The NAL length size of an `avcC` (1, 2 or 4 bytes; 4 when it does not say).
pub fn nal_length_size(avcc: &[u8]) -> usize {
    avcc.get(4).map_or(4, |b| usize::from(b & 3) + 1)
}

/// An FLV video body (5 bytes of header, then length-prefixed NAL units of `len_size` bytes) with `sei` inserted before
/// its first slice, into `out` (cleared). A body that does not read as that is copied as it is.
pub fn insert_sei_into(body: &[u8], sei: &[u8], len_size: usize, out: &mut Vec<u8>) {
    out.clear();
    let at = first_slice(body, len_size);
    let Some(at) = at else {
        out.extend_from_slice(body);
        return;
    };
    out.extend_from_slice(&body[..at]);
    let n = sei.len() as u64;
    for k in (0..len_size).rev() {
        out.push((n >> (8 * k)) as u8);
    }
    out.extend_from_slice(sei);
    out.extend_from_slice(&body[at..]);
}

/// Where the first slice (NAL type 1 to 5) of an FLV AVC body starts (its length prefix), if the body reads right.
fn first_slice(body: &[u8], len_size: usize) -> Option<usize> {
    if body.len() < 5 || body[1] != 1 || !(1..=4).contains(&len_size) || len_size == 3 {
        return None;
    }
    let mut i = 5;
    while i + len_size < body.len() {
        let n = body[i..i + len_size].iter().fold(0usize, |a, b| (a << 8) | usize::from(*b));
        let kind = body[i + len_size] & 0x1F;
        if (1..=5).contains(&kind) {
            return Some(i);
        }
        i = i.checked_add(len_size + n)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small CEA-608 pop-on decoder (CC1): what a player shows after each flip, as rows of text. Checks parity,
    /// drops a repeated control code, and lets an extended character replace the letter before it.
    pub fn decode(pairs: &[[u8; 2]]) -> Vec<Vec<String>> {
        let mut shown: Vec<Vec<String>> = Vec::new();
        let mut loading: Vec<(usize, String)> = Vec::new();
        let mut prev: Option<[u8; 2]> = None;
        let mut erased_after: Vec<usize> = Vec::new();
        for p in pairs {
            assert!(p[0].count_ones() % 2 == 1 && p[1].count_ones() % 2 == 1, "parity {p:02x?}");
            let (a, b) = (p[0] & 0x7F, p[1] & 0x7F);
            if (0x10..=0x1F).contains(&a) {
                if prev == Some([a, b]) {
                    prev = None;
                    continue;
                }
                prev = Some([a, b]);
                let row = loading.last_mut();
                match (a, b) {
                    (0x14, 0x20) => {}
                    (0x14, 0x2E) => loading.clear(),
                    (0x14, 0x2C) => erased_after.push(shown.len()),
                    (0x14, 0x2F) => shown.push(loading.iter().map(|(_, s)| s.clone()).collect()),
                    (0x17, 0x21..=0x23) => row.into_iter().for_each(|r| r.1.extend(std::iter::repeat_n(' ', usize::from(b - 0x20)))),
                    (0x11, 0x30..=0x3F) => {
                        let c = SPECIAL.iter().find(|(_, x)| *x == b).map(|(c, _)| *c).unwrap();
                        row.unwrap().1.push(c);
                    }
                    (0x12 | 0x13, 0x20..=0x3F) => {
                        let c = EXTENDED.iter().find(|(_, s, x, _)| *s == a && *x == b).map(|(c, ..)| *c).unwrap();
                        let r = row.unwrap();
                        r.1.pop();
                        r.1.push(c);
                    }
                    _ => {
                        // a preamble address code: a new row, indented
                        let indent = usize::from((b & 0x0E) >> 1) * 4;
                        loading.push((0, " ".repeat(indent)));
                    }
                }
            } else {
                prev = None;
                for x in [a, b].into_iter().filter(|x| *x >= 0x20) {
                    let c = BASIC.iter().find(|(_, y)| *y == x).map_or(x as char, |(c, _)| *c);
                    loading.last_mut().expect("a letter before any row").1.push(c);
                }
            }
        }
        shown
    }

    fn all_pairs(e: &mut Encoder) -> Vec<[u8; 2]> {
        let mut t = 0;
        let mut out = Vec::new();
        while e.waiting() > 0 {
            if let Some(p) = e.next(t) {
                out.push(p);
            }
            t += 33_366_667;
        }
        out
    }

    #[test]
    fn parity_is_odd() {
        for b in 0..128u8 {
            assert_eq!(parity(b).count_ones() % 2, 1);
            assert_eq!(parity(b) & 0x7F, b);
        }
        assert_eq!(parity(0x14), 0x94);
        assert_eq!(parity(0x20), 0x20);
        assert_eq!(parity(0), 0x80);
    }

    #[test]
    fn every_letter_of_portuguese_spanish_and_french_has_its_code() {
        for c in "abcçdefghijklmnopqrstuvwxyzáéíóúàâêôãõèìòùîûëïüñœ ABCÇÁÉÍÓÚÀÂÊÔÃÕÈÌÒÙÎÛËÏÜÑ0123456789.,;:!?¿¡'\"-()".chars()
        {
            assert!(glyph(c).is_some() || NEAREST.iter().any(|(x, _)| *x == c) || c == ' ', "{c}");
        }
        assert_eq!(glyph('ã'), Some(Glyph::Extended(b'a', 0x13, 0x21)));
        assert_eq!(glyph('ê'), Some(Glyph::Special(0x3C)));
        assert_eq!(glyph('ç'), Some(Glyph::Basic(0x7B)));
        assert_eq!(glyph('*'), Some(Glyph::Extended(b'.', 0x12, 0x28)), "the asterisk is not the basic set's 0x2A (á)");
        assert_eq!(plain("Ok… então 🙂  vamos"), "Ok... então vamos");
    }

    #[test]
    fn a_caption_is_loaded_then_flipped_on_and_reads_back_whole() {
        let mut e = Encoder::default();
        let said = "Que porra é essa, o jogo travou bem na hora do gol, não acredito! Ação à vista.";
        e.caption(said, false);
        let pairs = all_pairs(&mut e);
        let unpar = |p: [u8; 2]| [p[0] & 0x7F, p[1] & 0x7F];
        assert_eq!(pairs[..4].iter().map(|p| unpar(*p)).collect::<Vec<_>>(), vec![RCL, RCL, ENM, ENM]);
        assert_eq!(unpar(pairs[pairs.len() - 1]), EOC);
        let shown = decode(&pairs);
        assert_eq!(shown.len(), 1);
        let rows = &shown[0];
        assert!(rows.len() <= MAX_ROWS && rows.iter().all(|r| r.chars().count() <= COLUMNS), "{rows:?}");
        assert_eq!(rows.iter().map(|r| r.trim()).collect::<Vec<_>>().join(" "), said, "the words as said, swearing included");
        // centred: as many spaces before as after, give or take one
        for r in rows {
            let lead = r.chars().take_while(|c| *c == ' ').count();
            let len = r.trim().chars().count();
            assert!((COLUMNS - len) / 2 == lead, "{r:?}");
        }
    }

    #[test]
    fn a_long_caption_goes_as_several_screens_and_a_late_one_replaces_the_backlog() {
        let mut e = Encoder::default();
        let long = "palavra ".repeat(40);
        e.caption(&long, false);
        let shown = decode(&all_pairs(&mut e));
        assert_eq!(shown.len(), rows(&long).chunks(MAX_ROWS).len());
        assert_eq!(shown.concat().iter().map(|r| r.trim()).collect::<Vec<_>>().join(" "), long.trim());
        // three long captions queued while nothing went out: the last one replaces what waited too long
        for k in 0..3 {
            e.caption(&format!("{k} {}", "x".repeat(30).repeat(6)), true);
        }
        assert!(e.waiting() <= MAX_BACKLOG);
        let shown = decode(&all_pairs(&mut e));
        assert!(shown[0][0].trim() == "2", "only the last one goes out: {shown:?}");
    }

    #[test]
    fn at_most_thirty_pairs_a_second_whatever_the_frame_rate_and_an_old_caption_is_erased() {
        let mut e = Encoder::default();
        e.caption("um dois três quatro cinco seis sete oito", false);
        let waiting = e.waiting();
        // 60 frames a second: one pair every other frame
        let sent = (0..60u64).filter(|f| e.next(f * 16_666_667).is_some()).count();
        assert_eq!(sent, 30.min(waiting));
        let mut t = 1_000_000_000;
        while e.waiting() > 0 {
            e.next(t);
            t += 33_366_667;
        }
        // shown; erased once it has been on screen for HOLD_NS with nothing new
        assert_eq!(e.next(t + HOLD_NS / 2), None);
        let erase = e.next(t + HOLD_NS + 40_000_000).unwrap();
        assert_eq!([erase[0] & 0x7F, erase[1] & 0x7F], EDM);
    }

    /// Cleared while a caption is going out: none of its letters after that, and the screen erased; the next one whole.
    #[test]
    fn cleared_nothing_said_so_far_goes_out() {
        let mut e = Encoder::default();
        e.clear();
        assert_eq!(e.waiting(), 0, "nothing was there: nothing to erase");
        e.caption("dito antes da pausa", false);
        let mut t = 0;
        for _ in 0..12 {
            t += 33_366_667;
            assert!(e.next(t).is_some());
        }
        e.clear();
        let mut rest = Vec::new();
        while e.waiting() > 0 {
            t += 33_366_667;
            rest.extend(e.next(t).map(|[a, b]| [a & 0x7F, b & 0x7F]));
        }
        assert_eq!((&rest[..4], rest.len()), (&[EDM, EDM, ENM, ENM][..], ERASE_PAIRS));
        assert!(rest.iter().all(|[a, _]| (0x10..=0x1F).contains(a)), "no letter of it: {rest:02x?}");
        e.caption("dito depois", false);
        let mut pairs = Vec::new();
        while e.waiting() > 0 {
            t += 33_366_667;
            pairs.extend(e.next(t));
        }
        assert_eq!(decode(&pairs)[0].concat().trim(), "dito depois");
    }

    #[test]
    fn the_sei_is_a53_cc_data() {
        let mut sei = Vec::new();
        sei_into([parity(b'O'), parity(b'i')], 30, &mut sei);
        assert_eq!(sei[0], 0x06);
        assert_eq!(sei[1], 4, "user_data_registered_itu_t_t35");
        assert_eq!(&sei[3..11], &[0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03]);
        assert_eq!(sei[11], 0xC0 | 20, "20 entries at 30 frames a second");
        assert_eq!(&sei[13..16], &[0xFC, parity(b'O'), parity(b'i')]);
        assert_eq!(*sei.last().unwrap(), 0x80);
        // no start code can appear inside it
        assert!(!sei.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 3), "{sei:02x?}");
        assert_eq!(cc_count(60), 10);
        assert_eq!(cc_count(25), 24);
    }

    #[test]
    fn the_sei_goes_before_the_first_slice() {
        // header, an access unit delimiter, an SPS, then an IDR slice; 4-byte lengths
        let body = [&[0x17u8, 1, 0, 0, 0][..], &[0, 0, 0, 2, 0x09, 0xF0], &[0, 0, 0, 3, 0x67, 1, 2], &[0, 0, 0, 3, 0x65, 9, 9]].concat();
        let mut out = Vec::new();
        insert_sei_into(&body, &[0x06, 0xAA], 4, &mut out);
        let want = [&body[..18], &[0, 0, 0, 2, 0x06, 0xAA], &body[18..]].concat();
        assert_eq!(out, want);
        // a body that does not read right is sent as it is
        insert_sei_into(&[0x17, 0, 0, 0, 0, 1], &[0x06], 4, &mut out);
        assert_eq!(out, vec![0x17, 0, 0, 0, 0, 1]);
        assert_eq!(nal_length_size(&[1, 0x64, 0, 0x1F, 0xFF]), 4);
        assert_eq!(nal_length_size(&[1, 0x64, 0, 0x1F, 0xFD]), 2);
    }
}
