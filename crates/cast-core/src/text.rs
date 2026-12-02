//! Text that came from outside (a client, the compositor: window titles, device names) and is shown to a person, on
//! the trusted channel or in the window. Nothing in it may fake a line, reorder or hide text.

/// A character that could fake or hide text: controls (C0, DEL, C1), line and paragraph separators, and the format
/// (Cf) and default-ignorable characters that draw nothing: soft hyphen, Arabic letter mark, zero-width and bidi
/// controls, word joiner and invisible operators, the Hangul fillers, variation selectors, the Tags block, and the
/// like.
pub fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}'
            | '\u{034F}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{08E2}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
            // format characters drawn over or inside other text
            | '\u{0890}'..='\u{0891}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            // what passes for a plain space or for nothing: a path or a name that looks like another
            | '\u{00A0}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{2800}'
            | '\u{FFFC}')
}

/// A combining mark drawn on the character before it: every non-spacing or enclosing mark (General Category Mn, Me)
/// of every script, from the Unicode table, not a hand-picked list of blocks.
pub fn is_combining(c: char) -> bool {
    use unicode_general_category::{get_general_category, GeneralCategory};
    matches!(get_general_category(c), GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark)
}

/// Combining marks one character may carry; more are stacked over the lines around it ("zalgo") and count as unsafe.
pub const MAX_STACKED: usize = 3;

/// Each character of `s` with whether it must be shown escaped: an unsafe character, or a combining mark past
/// [`MAX_STACKED`] in a row.
pub fn marked(s: &str) -> impl Iterator<Item = (char, bool)> + '_ {
    let mut run = 0usize;
    s.chars().map(move |c| {
        run = if is_combining(c) { run + 1 } else { 0 };
        (c, is_unsafe_char(c) || run > MAX_STACKED)
    })
}

/// Whether `s` has anything that could fake or hide text.
pub fn has_unsafe(s: &str) -> bool {
    marked(s).any(|(_, bad)| bad)
}

/// `s` with every unsafe character shown as `\u{..}`.
pub fn escape_unsafe(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (c, bad) in marked(s) {
        if bad {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// `s` as one shell word for a command the person may copy and paste (`kalango-cast recover -- <path>`): never more than
/// one word, never a second line, nothing in it run. Single quotes when it is plain text (`'` as `'\''`); when it has a
/// control or an unsafe character (a newline, a bidi control), ANSI-C quotes (`$'…'`, bash and zsh) with those shown
/// escaped, so the command stays on one line and reads as it is.
pub fn shell_quote(s: &str) -> String {
    if !s.chars().any(is_unsafe_char) {
        return format!("'{}'", s.replace('\'', "'\\''"));
    }
    let mut out = String::from("$'");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if is_unsafe_char(c) => out.push_str(&format!("\\U{:08x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quoted name is one shell word that gives back the name as it is, runs nothing, and stays on one line: tried in
    /// a real bash with a quote, `$(touch x)`, backticks, `;`, spaces and a newline.
    #[test]
    fn a_quoted_name_is_one_inert_word_on_one_line() {
        let dir = std::env::temp_dir().join(format!("kalango-cast-quote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "/v/aula de hoje.mp4",
            "/v/it's $(touch x) `touch y`; touch z.mp4",
            "/v/linha 1\nlinha 2; touch w.mp4",
            "/v/a\\b\t\u{202e}c.mp4",
            "/v/plain.mp4",
        ] {
            let q = shell_quote(name);
            assert!(!q.contains('\n') && !q.contains('\t') && !q.chars().any(is_unsafe_char), "one line, nothing hidden: {q:?}");
            let out = std::process::Command::new("bash").arg("-c").arg(format!("printf %s {q}")).current_dir(&dir).output().unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), name, "{q}");
        }
        let made: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(made.is_empty(), "nothing ran: {made:?}");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_hides_text_is_unsafe() {
        for c in [
            '\u{061C}',
            '\u{2060}',
            '\u{2061}',
            '\u{2062}',
            '\u{2063}',
            '\u{2064}',
            '\u{00AD}',
            '\u{034F}',
            '\u{3164}',
            '\u{E0000}',
            '\u{E0041}',
            '\u{E007F}',
            '\u{200B}',
            '\u{202E}',
            '\u{2066}',
            '\u{FEFF}',
            '\u{FE0F}',
            '\u{1b}',
            '\u{9b}',
            '\n',
            '\u{2028}',
        ] {
            assert!(is_unsafe_char(c), "U+{:04X}", c as u32);
        }
        // the ranges the 4th critic named: format characters, lookalike spaces, the object replacement character
        for c in [
            '\u{0890}',
            '\u{0891}',
            '\u{110CD}',
            '\u{13430}',
            '\u{13438}',
            '\u{1343F}',
            '\u{00A0}',
            '\u{2000}',
            '\u{2005}',
            '\u{200A}',
            '\u{202F}',
            '\u{205F}',
            '\u{3000}',
            '\u{2800}',
            '\u{FFFC}',
        ] {
            assert!(is_unsafe_char(c), "U+{:04X}", c as u32);
        }
        // every character of the Cf ranges listed is unsafe, walked one by one
        for (a, b) in
            [(0x0600, 0x0605), (0x200B, 0x200F), (0x202A, 0x202E), (0x2060, 0x2064), (0x2066, 0x206F), (0x13430, 0x1343F), (0xE0001, 0xE007F)]
        {
            for u in a..=b {
                let c = char::from_u32(u).unwrap();
                assert!(is_unsafe_char(c), "U+{u:04X}");
            }
        }
        for c in ['a', 'ç', ' ', '日', '-', '"', '🙂'] {
            assert!(!is_unsafe_char(c), "{c}");
        }
        assert_eq!(escape_unsafe("a\u{E0041}b\u{061C}\u{e7}"), "a\\u{e0041}b\\u{61c}ç");
    }

    #[test]
    fn stacked_combining_marks_are_unsafe_past_three() {
        assert!(!has_unsafe("cafe\u{301}"), "one mark is writing");
        assert!(!has_unsafe("a\u{301}\u{302}\u{303}"), "three still fit");
        let zalgo = "a\u{301}\u{302}\u{303}\u{304}\u{305}b";
        assert!(has_unsafe(zalgo));
        let shown = escape_unsafe(zalgo);
        assert_eq!(shown, "a\u{301}\u{302}\u{303}\\u{304}\\u{305}b", "the marks past three are shown escaped");
        assert!(!has_unsafe(&shown));
        // marks of other scripts count too (Hebrew points, Devanagari signs, Thai vowels, enclosing marks)
        for mark in ['\u{05B0}', '\u{0941}', '\u{0E34}', '\u{20DD}', '\u{1D167}'] {
            let stacked: String = std::iter::once('x').chain(std::iter::repeat_n(mark, 5)).collect();
            assert!(has_unsafe(&stacked), "U+{:04X}", mark as u32);
        }
    }
}
