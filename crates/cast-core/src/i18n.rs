//! UI and log translations, following the KalangoOS pattern (crates/kalango-i18n, as Kalango Audio does): source
//! strings are English and double as message ids (`tr("Recording")`); each locale has a catalog (English →
//! translation) embedded in the binary; the language is the one chosen in the system (`LANGUAGE`, `LC_ALL`,
//! `LC_MESSAGES`, `LANG`); a missing language or string falls back to English. The pt_BR catalog is split per part
//! (`locales/pt_BR/*.json`) and merged here. Every crate of the workspace uses this one (`cast_core::tr`).
//!
//! Placeholders are named: `trf("{n} frames", &[("n", n.to_string())])`.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The pt_BR catalog files, merged at start (a key in two files is a mistake the test catches).
const PT_BR: &[(&str, &str)] = &[
    ("captura", include_str!("../locales/pt_BR/captura.json")),
    ("codificacao", include_str!("../locales/pt_BR/codificacao.json")),
    ("motor", include_str!("../locales/pt_BR/motor.json")),
    ("cli", include_str!("../locales/pt_BR/cli.json")),
    ("app", include_str!("../locales/pt_BR/app.json")),
];

const LOCALES: &[&str] = &["pt_BR"];

static ACTIVE: OnceLock<HashMap<String, String>> = OnceLock::new();

/// Normalizes a POSIX locale (`pt_BR.UTF-8@euro`) to a catalog name; `pt` alone maps to `pt_BR`.
pub fn normalize(locale: &str) -> Option<&'static str> {
    let base = locale.split(['.', '@']).next().unwrap_or("");
    if base.is_empty() || base == "C" || base == "POSIX" {
        return None;
    }
    LOCALES.iter().copied().find(|n| *n == base).or_else(|| {
        let lang = base.split('_').next().unwrap_or("");
        LOCALES.iter().copied().find(|n| n.split('_').next() == Some(lang))
    })
}

/// The catalog chosen by the system environment (or None for English).
pub fn system_locale() -> Option<&'static str> {
    if let Ok(list) = std::env::var("LANGUAGE") {
        if let Some(l) = list.split(':').find_map(normalize) {
            return Some(l);
        }
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                return normalize(&v);
            }
        }
    }
    None
}

pub fn catalog(locale: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if locale == Some("pt_BR") {
        for (_, json) in PT_BR {
            if let Ok(m) = serde_json::from_str::<HashMap<String, String>>(json) {
                out.extend(m);
            }
        }
    }
    out
}

fn active() -> &'static HashMap<String, String> {
    // unit tests read the English source strings, whatever the machine's language
    ACTIVE.get_or_init(|| if cfg!(test) { HashMap::new() } else { catalog(system_locale()) })
}

/// Marks a string for translation without translating it yet (for `const` tables); translate with [`tr`] when shown.
pub const fn n_(msgid: &'static str) -> &'static str {
    msgid
}

/// Translates a UI string (English in the source).
pub fn tr(msgid: &str) -> &str {
    match active().get(msgid) {
        Some(t) => t.as_str(),
        None => msgid,
    }
}

/// Translates and fills named placeholders (`{name}`): one pass over the translated template, left to right, each
/// `{name}` replaced by its value and the inserted text never looked at again (a value that holds `{pid}` or a brace,
/// as a file or window name may, stays as it is and cannot fill or fake another placeholder). A `{…}` with no value is
/// left as it is.
pub fn trf(msgid: &str, args: &[(&str, String)]) -> String {
    fill(tr(msgid), args)
}

/// [`trf`] on a template already translated.
fn fill(template: &str, args: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len() + args.iter().map(|(_, v)| v.len()).sum::<usize>());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after
            .find('}')
            .map(|close| (&after[..close], close))
            .and_then(|(name, close)| args.iter().find(|(k, _)| *k == name).map(|(_, v)| (v, close)))
        {
            Some((value, close)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    /// Placeholders are filled in one pass over the template: what a value holds (another placeholder, a brace) is never
    /// filled again; repeated and adjacent placeholders, and ones with no value, behave.
    #[test]
    fn a_value_never_fills_another_placeholder() {
        let args = |exe: &str| [("exe", exe.to_string()), ("pid", "42".to_string())];
        assert_eq!(fill("{exe} (pid {pid})", &args("/usr/bin/x")), "/usr/bin/x (pid 42)");
        assert_eq!(fill("{exe} (pid {pid})", &args("/home/a/{pid}")), "/home/a/{pid} (pid 42)", "the value's {{pid}} stays");
        assert_eq!(fill("{exe} (pid {pid})", &args("{exe}")), "{exe} (pid 42)");
        assert_eq!(fill("{exe} (pid {pid})", &args("a{b")), "a{b (pid 42)");
        assert_eq!(fill("{exe} (pid {pid})", &args("a}b")), "a}b (pid 42)");
        assert_eq!(fill("{exe} (pid {pid})", &args("{")), "{ (pid 42)");
        assert_eq!(fill("{pid}{pid}-{exe}{pid}", &args("e")), "4242-e42", "repeated and adjacent");
        assert_eq!(fill("{nope} {pid} {", &args("e")), "{nope} 42 {", "no value: left as it is");
        assert_eq!(fill("{{pid}}", &args("e")), "{42}");
        assert_eq!(fill("", &args("e")), "");
        // trf is that fill (here on the source text: unit tests run untranslated), also with the value first
        assert_eq!(trf("{exe} (pid {pid})", &args("/home/a/{pid}")), "/home/a/{pid} (pid 42)");
        assert_eq!(trf("{exe} (pid {pid})", &[("pid", "{exe}".into()), ("exe", "/bin/x".into())]), "/bin/x (pid {exe})");
        // the translated template is the one filled
        let pt = catalog(Some("pt_BR"));
        let k = "There is no window {id} to record: only a window that is open can be asked for";
        let fill_pt = fill(pt.get(k).expect("translated"), &[("id", "{id}".to_string())]);
        assert!(fill_pt.starts_with("Não há janela {id} para gravar"), "{fill_pt}");
    }

    #[test]
    fn locale_detection() {
        assert_eq!(normalize("pt_BR.UTF-8"), Some("pt_BR"));
        assert_eq!(normalize("pt_PT.UTF-8"), Some("pt_BR"), "same language falls to the closest catalog");
        assert_eq!(normalize("en_US.UTF-8"), None);
        assert_eq!(normalize("C.UTF-8"), None);
    }

    /// The msgids marked in the sources of every crate of the workspace (tr, trf, n_).
    fn used_ids() -> BTreeSet<String> {
        // the folder as cargo gives it when the test runs: the one baked in at build time can be another copy's (a
        // compiler cache hands over a binary built from the same sources somewhere else, and the test then read that
        // copy instead of this one)
        let manifest = std::env::var_os("CARGO_MANIFEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf());
        let crates = manifest.parent().unwrap().to_path_buf();
        let mut used = BTreeSet::new();
        let mut dirs: Vec<_> = std::fs::read_dir(&crates).unwrap().flatten().map(|e| e.path().join("src")).filter(|p| p.is_dir()).collect();
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                    continue;
                }
                if p.extension().is_some_and(|x| x == "rs") && p.file_name().is_some_and(|n| n != "i18n.rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    for marker in ["tr(", "trf(", "n_("] {
                        let mut rest = text.as_str();
                        while let Some(i) = rest.find(marker) {
                            // (only a call: `str(` or `attr(` are not markers)
                            let before = &rest[..i];
                            rest = &rest[i + marker.len()..];
                            if before.chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                                continue;
                            }
                            // the string may start on the next line
                            let after = rest.trim_start();
                            let Some(body) = after.strip_prefix('"') else { continue };
                            let bytes = body.as_bytes();
                            let mut end = 0;
                            while end < bytes.len() && !(bytes[end] == b'"' && (end == 0 || bytes[end - 1] != b'\\')) {
                                end += 1;
                            }
                            used.insert(body[..end].replace("\\\"", "\"").replace("\\n", "\n"));
                        }
                    }
                }
            }
        }
        used
    }

    /// No text hedges its number with an ending in brackets ("recording(s)", "gravação(ões)", "arquivo(s)"): one and many
    /// are each said in their own words, the count picking the text (`if n == 1 { tr("1 layer…") } else {
    /// trf("{n} layers…") }`). A unit in brackets after a space ("Delay (s)") is no hedge.
    #[test]
    fn no_text_hedges_its_plural() {
        let hedged = |t: &str| {
            ["(s)", "(es)", "(ões)", "(ns)", "(is)", "(a)", "(as)", "(o)", "(os)"]
                .iter()
                .any(|h| t.match_indices(h).any(|(i, _)| t[..i].chars().last().is_some_and(char::is_alphabetic)))
        };
        assert!(hedged("1 recording(s)") && hedged("gravação(ões)") && hedged("arquivo(s)") && !hedged("Delay (s)"));
        let pt = catalog(Some("pt_BR"));
        let bad: Vec<_> = used_ids().into_iter().filter(|k| hedged(k)).chain(pt.values().filter(|v| hedged(v)).cloned()).collect();
        assert!(bad.is_empty(), "say one and many in their own words: {bad:#?}");
    }

    /// No Portuguese text says a thing in English, and each thing has one name (T63, T64: "buffer de replay" beside
    /// "Memória de clipes", "A live usaria…" beside "transmissão", "encoder" beside "Codificador"). Product and protocol
    /// names (RTMP, OBS, obs-websocket, MP4, OpenTimelineIO, Stream Deck), the command line's options (`--encoder`) and
    /// the service's methods (`live.status`) stay as they are.
    #[test]
    fn no_text_says_it_in_english() {
        const ENGLISH: [&str; 12] =
            ["live", "lives", "replay", "replays", "buffer", "buffers", "stream", "streaming", "burn-in", "encoder", "bitrate", "closed caption"];
        let kept = |v: &str| {
            let mut out = String::new();
            let mut rest = v.replace("Stream Deck", "");
            // placeholders, options and methods are names, not words
            while let Some(i) = rest.find('{') {
                out.push_str(&rest[..i]);
                rest = rest[i..].split_once('}').map_or(String::new(), |(_, r)| r.to_string());
            }
            out.push_str(&rest);
            out.split_whitespace()
                .filter(|w| !w.starts_with("--") && !w.trim_end_matches(['…', ',', ')', '.']).contains('.'))
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let words = |v: &str| -> Vec<String> {
            let v = kept(v);
            ENGLISH
                .iter()
                .filter(|e| {
                    v.match_indices(*e).any(|(i, _)| {
                        let before = v[..i].chars().last();
                        let after = v[i + e.len()..].chars().next();
                        !before.is_some_and(|c| c.is_alphanumeric() || c == '-') && !after.is_some_and(|c| c.is_alphanumeric() || c == '-')
                    })
                })
                .map(|e| e.to_string())
                .collect()
        };
        assert_eq!(words("A live usaria {use}"), ["live"]);
        assert_eq!(words("Esta gravação não tem buffer de replay"), ["replay", "buffer"]);
        assert!(words("Um Stream Deck, {encoder}, --encoder nvenc, live.status… e a transmissão ao vivo").is_empty());
        let pt = catalog(Some("pt_BR"));
        let bad: Vec<String> = pt.iter().filter_map(|(k, v)| (!words(v).is_empty()).then(|| format!("{:?} in {k:?} → {v:?}", words(v)))).collect();
        assert!(bad.is_empty(), "say it in Portuguese, by its one name:\n{}", bad.join("\n"));
    }

    /// Every string marked for translation has a pt_BR entry, no entry is left unused, no key is in two files, and
    /// placeholders survive translation.
    #[test]
    fn catalog_is_complete_and_has_no_leftovers() {
        let used = used_ids();
        let mut seen: BTreeMap<String, &str> = BTreeMap::new();
        for (file, json) in PT_BR {
            let m: HashMap<String, String> = serde_json::from_str(json).unwrap_or_else(|e| panic!("locales/pt_BR/{file}.json: {e}"));
            for k in m.keys() {
                if let Some(other) = seen.insert(k.clone(), file) {
                    panic!("'{k}' está em {other}.json e em {file}.json");
                }
            }
        }
        let pt = catalog(Some("pt_BR"));
        let missing: Vec<_> = used.iter().filter(|m| !pt.contains_key(*m)).collect();
        let unused: Vec<_> = pt.keys().filter(|k| !used.contains(*k)).collect();
        assert!(missing.is_empty(), "sem tradução pt_BR: {missing:#?}");
        assert!(unused.is_empty(), "traduções sem uso: {unused:#?}");
        for (k, v) in &pt {
            for part in k.split('{').skip(1) {
                let name = part.split('}').next().unwrap();
                assert!(v.contains(&format!("{{{name}}}")), "'{k}' → '{v}' perdeu {{{name}}}");
            }
        }
    }
}
