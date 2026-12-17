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

/// The system's error `code` in plain words for the person (round 36: messages said "No space left on device (os
/// error 28)"): ours for the usual ones; the others in the system's own words, in Portuguese when it has them.
pub fn os_error(code: i32) -> String {
    let ours = match code {
        libc::ENOSPC => crate::tr("the disk is full"),
        libc::EDQUOT => crate::tr("the disk space allowed to you is used up"),
        libc::EIO => crate::tr("the disk failed to read or write (it may be failing, or was disconnected)"),
        libc::EROFS => crate::tr("the disk can only be read, not written"),
        libc::EACCES | libc::EPERM => crate::tr("you do not have permission for it"),
        libc::ENOENT => crate::tr("the file or folder does not exist"),
        libc::EEXIST => crate::tr("a file with that name already exists"),
        libc::ENOTDIR => crate::tr("a part of the path is not a folder"),
        libc::EISDIR => crate::tr("it is a folder, not a file"),
        libc::ENAMETOOLONG => crate::tr("the name is too long"),
        libc::EFBIG => crate::tr("the file reached the largest size allowed here (a limit of the disk, or one set for this program)"),
        libc::EMFILE | libc::ENFILE => crate::tr("too many files are open"),
        libc::ENOMEM => crate::tr("there is not enough memory"),
        libc::ETIMEDOUT => crate::tr("it took too long and was given up"),
        libc::ESTALE => crate::tr("the network folder is no longer there"),
        libc::ENODEV | libc::ENXIO => crate::tr("the device is not there"),
        libc::EBUSY => crate::tr("the file or device is busy"),
        libc::ELOOP => crate::tr("the path goes through a symbolic link where none is allowed"),
        libc::ENOTEMPTY => crate::tr("the folder is not empty"),
        libc::EXDEV => crate::tr("it is on another disk"),
        libc::EPIPE | libc::ECONNRESET => crate::tr("the connection was cut"),
        libc::ECONNREFUSED => crate::tr("nothing answered the connection"),
        libc::EADDRINUSE => crate::tr("the port is already in use by another program"),
        libc::EADDRNOTAVAIL => crate::tr("that address is not one of this computer's"),
        _ => "",
    };
    if !ours.is_empty() {
        return ours.to_string();
    }
    let pt = crate::i18n::system_locale() == Some("pt_BR");
    system_words(code, if pt { c"pt_BR.UTF-8" } else { c"C" }).or_else(|| system_words(code, c"C")).unwrap_or_else(|| code.to_string())
}

/// The system's words for error `code` in `locale` (None: that locale is not installed).
fn system_words(code: i32, locale: &std::ffi::CStr) -> Option<String> {
    unsafe extern "C" {
        fn strerror_l(errnum: libc::c_int, locale: libc::locale_t) -> *mut libc::c_char;
    }
    // SAFETY: newlocale gets a NUL-terminated name and a null base; the object is freed below, after its only use.
    let loc = unsafe { libc::newlocale(libc::LC_MESSAGES_MASK, locale.as_ptr(), std::ptr::null_mut()) };
    if loc.is_null() {
        return None;
    }
    // SAFETY: strerror_l returns a NUL-terminated string valid until the next call on this thread or freelocale;
    // it is copied before either.
    let words = unsafe {
        let p = strerror_l(code, loc);
        let w = (!p.is_null()).then(|| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned());
        libc::freelocale(loc);
        w
    };
    words.filter(|w| !w.is_empty())
}

/// `text` with every system error in it ("<the system's words> (os error N)", as an I/O error prints) said in plain
/// words ([`os_error`]): for anything the person reads, whoever made it.
pub fn humane(text: &str) -> String {
    const MARK: &str = " (os error ";
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(MARK) {
        let after = &rest[i + MARK.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let code = after[..digits].parse::<i32>().ok().filter(|_| after[digits..].starts_with(')'));
        let Some(code) = code else {
            out.push_str(&rest[..i + MARK.len()]);
            rest = after;
            continue;
        };
        let before = &rest[..i];
        // the system's words just before it (as this process printed them, or in English): ours in their place
        let theirs = [Some(std::io::Error::from_raw_os_error(code).to_string().replace(&format!("{MARK}{code})"), "")), system_words(code, c"C")];
        match theirs.iter().flatten().find(|w| !w.is_empty() && before.ends_with(w.as_str())) {
            Some(w) => {
                out.push_str(&before[..before.len() - w.len()]);
                out.push_str(&os_error(code));
            }
            None => out.push_str(before),
        }
        rest = &after[digits + 1..];
    }
    out.push_str(rest);
    out
}

/// `text` as a sentence of its own: [`humane`], its first letter a capital (a reason made to be said mid-sentence, "the
/// recording service did not answer in time", starts the message when it is shown alone: T62). Only the first
/// character: a quote or a path first is left as it is.
pub fn sentence(text: &str) -> String {
    let text = humane(text);
    let mut c = text.chars();
    match c.next() {
        Some(first) if first.is_lowercase() => first.to_uppercase().chain(c).collect(),
        _ => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reason shown alone starts with a capital, whatever made it (T62: "o serviço de gravação não respondeu a
    /// tempo"); what already starts right, a quote, a path or nothing are left as they are.
    #[test]
    fn a_reason_shown_alone_starts_with_a_capital() {
        assert_eq!(sentence("o serviço de gravação não respondeu a tempo"), "O serviço de gravação não respondeu a tempo");
        assert_eq!(sentence("ícone sumiu"), "Ícone sumiu");
        assert_eq!(sentence("Já começa certo."), "Já começa certo.");
        assert_eq!(sentence("“falso.png” não abre"), "“falso.png” não abre");
        assert_eq!(sentence("/v/a.mp4: cheio"), "/v/a.mp4: cheio");
        assert_eq!(sentence(""), "");
        // the system's words in it said plainly too
        let full = std::io::Error::from_raw_os_error(libc::ENOSPC).to_string();
        assert_eq!(sentence(&format!("not saved: {full}")), format!("Not saved: {}", os_error(libc::ENOSPC)));
    }

    /// No message says "os error N" (round 36): the system's words with it are said plainly, wherever they are in the
    /// text (ours, or English from another process); anything else is left as it is.
    #[test]
    fn system_errors_are_said_in_plain_words() {
        use std::io::Error;
        let full = Error::from_raw_os_error(libc::ENOSPC).to_string();
        assert!(full.contains("os error 28"), "{full}");
        assert_eq!(humane(&format!("O clipe não foi salvo: {full}")), format!("O clipe não foi salvo: {}", os_error(libc::ENOSPC)));
        let two = humane(&format!("{}; {}", Error::from_raw_os_error(libc::EIO), Error::from_raw_os_error(libc::EEXIST)));
        assert_eq!(two, format!("{}; {}", os_error(libc::EIO), os_error(libc::EEXIST)));
        assert_eq!(humane("a: No space left on device (os error 28)"), format!("a: {}", os_error(libc::ENOSPC)));
        let odd = humane(&Error::from_raw_os_error(libc::EOPNOTSUPP).to_string());
        assert!(!odd.contains("os error") && !odd.is_empty(), "{odd}");
        assert_eq!(humane("a (os error x) b (os error 5"), "a (os error x) b (os error 5");
        assert_eq!(humane("nada"), "nada");
        // a port another program holds (C07: "Endereço já em uso (os error 98)" on the Control page)
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let again = std::net::TcpListener::bind(busy.local_addr().unwrap()).unwrap_err().to_string();
        assert_eq!(humane(&again), crate::tr("the port is already in use by another program"));
    }

    /// A quoted name is one shell word that gives back the name as it is, runs nothing, and stays on one line: tried in
    /// a real bash with a quote, `$(touch x)`, backticks, `;`, spaces and a newline.
    #[test]
    fn a_quoted_name_is_one_inert_word_on_one_line() {
        let dir = crate::testing::path("kalango-cast-quote");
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
