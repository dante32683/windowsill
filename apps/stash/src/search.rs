//! The search box: plain words match anywhere, and a first word of `img`, `link`, `file`, `key`, or `pin`
//! filters by kind, or `@` and the start of a program's name (`@edge`) by the program that copied it. The box shows
//! that word as a chip (`sill::chips`) and hands this parser `ChipField::query`. There is no autocomplete for the
//! chip: what a person types is matched by [`names_app`].

use crate::store::{Body, Entry};
use std::{cell::RefCell, collections::HashMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Image,
    Link,
    File,
    Key,
    Pin,
}

pub const PREFIXES: [(&str, Filter); 5] =
    [("img", Filter::Image), ("link", Filter::Link), ("file", Filter::File), ("key", Filter::Key), ("pin", Filter::Pin)];

#[derive(Debug, PartialEq)]
pub struct Query {
    pub filter: Filter,
    /// `@name`: only entries whose program this names (lowercase; [`names_app`]).
    pub app: Option<String>,
    pub words: Vec<String>,
}

/// The program an `@name` word names, lowercase; None for any other word, a lone `@` included.
fn app_word(word: &str) -> Option<String> {
    word.strip_prefix('@').filter(|name| !name.is_empty()).map(str::to_lowercase)
}

/// Whether `word` is one of the filter words the box turns into a chip.
pub fn is_label(word: &str) -> bool {
    PREFIXES.iter().any(|&(label, _)| label == word) || app_word(word).is_some()
}

pub fn parse(text: &str) -> Query {
    let trimmed = text.trim_start();
    for (word, filter) in PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(word)
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return Query { filter, app: None, words: words(rest) };
        }
    }
    let first = trimmed.split(' ').next().unwrap_or_default();
    if let Some(app) = app_word(first) {
        return Query { filter: Filter::All, app: Some(app), words: words(&trimmed[first.len()..]) };
    }
    Query { filter: Filter::All, app: None, words: words(text) }
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_lowercase).collect()
}

pub fn is_link(text: &str) -> bool {
    let t = text.trim();
    !t.contains(char::is_whitespace)
        && ["http://", "https://", "www.", "ftp://", "mailto:"]
            .iter()
            .any(|p| t.len() > p.len() && t.get(..p.len()).is_some_and(|head| head.eq_ignore_ascii_case(p)))
}

fn app_name(app: &str) -> String {
    let file = app.rsplit(['\\', '/']).next().unwrap_or(app);
    file.trim_end_matches(".exe").trim_end_matches(".EXE").to_lowercase()
}

/// Whether the `@` word `chip` (lowercase) names a program: it starts its file name (`@ms`, `@msedge` for
/// msedge.exe) or any word of the name the program gives itself (`@edge` for "Microsoft Edge", `@code` for
/// "Visual Studio Code"), which is the name a person sees and types. `description` is lowercase, empty when the
/// program has none.
fn names_app(chip: &str, stem: &str, description: &str) -> bool {
    stem.starts_with(chip) || description.split(|c: char| !c.is_alphanumeric()).any(|word| word.starts_with(chip))
}

thread_local! {
    /// Each program's lowercase FileDescription, by the path entries record, read once per program: a search runs on
    /// every keystroke over every row, and a history holds copies from only a handful of programs. Empty when the
    /// program has none or can't be read (it's gone, or Windows won't open it).
    static DESCRIPTIONS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// Whether the `@` word `chip` names the program that copied an entry, which `exe` (the entry's `app`) records.
fn app_matches(chip: &str, exe: &str) -> bool {
    let stem = app_name(exe);
    // The file name answers most chips (`@chr`), so the description is looked up only when it doesn't.
    if stem.starts_with(chip) {
        return true;
    }
    DESCRIPTIONS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.contains_key(exe) {
            let read = crate::app::file_description(exe).map(|text| text.to_lowercase()).unwrap_or_default();
            cache.insert(exe.to_owned(), read);
        }
        names_app(chip, &stem, &cache[exe])
    })
}

/// Puts a description in the cache, for tests whose programs aren't on this machine.
#[cfg(test)]
fn remember(exe: &str, description: &str) {
    DESCRIPTIONS.with(|cache| cache.borrow_mut().insert(exe.to_owned(), description.to_lowercase()));
}

/// Apps whose copied images are screenshots (lowercase exe names), so "screenshot" finds them.
const SCREENSHOT_APPS: [&str; 5] = ["glimpse", "snippingtool", "screenclippinghost", "sharex", "greenshot"];

/// What plain words are matched against. A key's text never is, only its app.
/// An image has no text, so it matches the words "image" and "picture", and "screenshot" when a
/// screenshot app copied it.
fn haystack(e: &Entry) -> String {
    let app = app_name(&e.app);
    let mut out = app.clone();
    out.push('\n');
    match &e.body {
        Body::Text { text, .. } if !e.secret => out.push_str(&text.to_lowercase()),
        Body::Image { .. } => {
            out.push_str("image picture");
            if SCREENSHOT_APPS.contains(&app.as_str()) {
                out.push_str(" screenshot");
            }
        }
        Body::Files { paths } => {
            for p in paths {
                out.push_str(&p.to_string_lossy().to_lowercase());
                out.push('\n');
            }
        }
        _ => {}
    }
    out
}

pub fn matches(q: &Query, e: &Entry) -> bool {
    let kind = match q.filter {
        Filter::All => true,
        Filter::Image => matches!(e.body, Body::Image { .. }),
        Filter::Link => !e.secret && e.text().is_some_and(is_link),
        Filter::File => matches!(e.body, Body::Files { .. }),
        Filter::Key => e.secret,
        Filter::Pin => e.pinned,
    };
    if !kind || q.app.as_ref().is_some_and(|app| !app_matches(app, &e.app)) {
        return false;
    }
    if q.words.is_empty() {
        return true;
    }
    // The common large clips (logs, base64, and minified JSON) are ASCII. Match them in place instead of making
    // a lowercase copy of every clip on every keystroke. Unicode retains str::to_lowercase's contextual rules,
    // notably the final Greek sigma, which char::to_lowercase alone cannot preserve.
    // Bound the simple comparison's work per byte. Longer pasted words use str::contains's optimized search;
    // 64 bytes covers ordinary search words without adding a second substring-search implementation.
    const MAX_IN_PLACE_WORD_BYTES: usize = 64;
    if let Body::Text { text, .. } = &e.body
        && !e.secret
        && text.is_ascii()
        && q.words.iter().all(|word| word.len() <= MAX_IN_PLACE_WORD_BYTES)
    {
        let app = app_name(&e.app);
        return q.words.iter().all(|word| {
            word.is_empty()
                || app.contains(word)
                || text.as_bytes().windows(word.len()).any(|part| part.eq_ignore_ascii_case(word.as_bytes()))
        });
    }
    let hay = haystack(e);
    q.words.iter().all(|w| hay.contains(w.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn entry(body: Body, secret: bool, pinned: bool) -> Entry {
        Entry { id: 1, body, pinned, app: "C:\\Apps\\chrome.exe".into(), time: 0, secret, fingerprint: 0 }
    }

    fn text(s: &str) -> Body {
        Body::Text { text: s.into(), html: None, rtf: None }
    }

    #[test]
    fn prefixes_filter_and_leave_the_rest_as_words() {
        let q = parse("link git");
        assert_eq!(q.filter, Filter::Link);
        assert_eq!(q.words, ["git"]);
        assert_eq!(parse("img").filter, Filter::Image);
        assert_eq!(parse("@Chrome tab").app.as_deref(), Some("chrome"));
        assert_eq!(parse("@Chrome tab").words, ["tab"]);
        assert_eq!(parse("@ tab").app, None);
        assert!(is_label("@code") && !is_label("@") && !is_label("chrome"));
        // A word that only starts with a prefix is a plain search.
        assert_eq!(parse("pinball").filter, Filter::All);
        assert_eq!(parse("Hello World").words, ["hello", "world"]);
    }

    #[test]
    fn the_box_query_of_a_chip_and_text_parses_to_the_same_filter() {
        let mut field = sill::chips::ChipField::with_text(is_label, "link ");
        field.insert("git hub");
        let q = parse(&field.query());
        assert_eq!((q.filter, q.words), (Filter::Link, vec!["git".to_owned(), "hub".to_owned()]));
        assert!(PREFIXES.iter().all(|&(label, _)| is_label(label)));
        assert!(!is_label("pinball"));
    }

    #[test]
    fn words_must_all_match_in_text_or_app() {
        let e = entry(text("Meeting at 3 in Room B"), false, false);
        assert!(matches(&parse("room meeting"), &e));
        assert!(matches(&parse("chrome"), &e));
        assert!(!matches(&parse("room lunch"), &e));
    }

    #[test]
    fn large_ascii_clips_match_in_place_and_unicode_keeps_contextual_lowercase() {
        let ascii = entry(text(&format!("{}MATCH at the END", "x".repeat(4 * 1024 * 1024))), false, false);
        assert!(matches(&parse("chrome match end"), &ascii));
        assert!(!matches(&parse("match absent"), &ascii));
        for value in ["ΟΣ", "İstanbul", "AΣ B", "résumé", "ASCII"] {
            let e = entry(text(value), false, false);
            for query in ["ος", "οσ", "i̇stanbul", "aς", "résumé", "chrome", "ascii"] {
                let q = parse(query);
                let original = q.words.iter().all(|word| haystack(&e).contains(word));
                assert_eq!(matches(&q, &e), original, "{value:?} / {query:?}");
            }
        }
    }

    #[test]
    fn long_pasted_search_words_keep_the_original_match_semantics() {
        let clip = entry(text(&format!("{}B", "A".repeat(4096))), false, false);
        assert!(matches(&parse(&format!("{}b", "a".repeat(2048))), &clip));
        assert!(!matches(&parse(&format!("{}c", "a".repeat(2048))), &clip));
    }

    #[test]
    fn an_app_chip_starts_the_file_name_or_any_word_of_the_programs_own_name() {
        let named = |chip: &str, stem, description| names_app(chip, stem, description);
        assert!(named("edge", "msedge", "microsoft edge"));
        assert!(named("ms", "msedge", "microsoft edge"));
        assert!(named("micro", "msedge", "microsoft edge"));
        assert!(named("chr", "chrome", "google chrome"));
        assert!(named("code", "code", "visual studio code"));
        assert!(named("stu", "code", "visual studio code"));
        assert!(named("note", "notepad", ""));
        // A chip starts a word; it doesn't match from the middle of one.
        assert!(!named("dge", "msedge", "microsoft edge"));
        assert!(!named("pad", "notepad", "notepad"));
        assert!(!named("edge", "chrome", "google chrome"));
    }

    #[test]
    fn app_chips_find_entries_by_the_programs_own_name() {
        let edge = "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";
        let code = "C:\\Users\\me\\AppData\\Local\\Programs\\Microsoft VS Code\\Code.exe";
        let notepad = "C:\\Program Files\\WindowsApps\\Microsoft.WindowsNotepad\\Notepad\\Notepad.exe";
        remember(edge, "Microsoft Edge");
        remember(code, "Visual Studio Code");
        // Windows may refuse to read a Store app's version info: the file name still answers.
        remember(notepad, "");
        let from = |exe: &str| Entry { app: exe.into(), ..entry(text("copied"), false, false) };
        for chip in ["@edge", "@Edge", "@ms", "@microsoft"] {
            assert!(matches(&parse(chip), &from(edge)), "{chip}");
        }
        assert!(matches(&parse("@code"), &from(code)) && matches(&parse("@visual copied"), &from(code)));
        assert!(matches(&parse("@note"), &from(notepad)));
        assert!(matches(&parse("@chr"), &from("C:\\Apps\\chrome.exe")));
        assert!(!matches(&parse("@edge"), &from(code)) && !matches(&parse("@code"), &from(edge)));
        assert!(!matches(&parse("@edge other"), &from(edge)));
    }

    #[test]
    fn kinds_filter() {
        let link = entry(text("https://example.com/a"), false, false);
        let file = entry(Body::Files { paths: vec![PathBuf::from("C:\\docs\\Report.pdf")] }, false, false);
        let key = entry(text("ghp_secretsecretsecret"), true, false);
        let pinned = entry(text("note"), false, true);
        assert!(matches(&parse("link"), &link));
        assert!(matches(&parse("@chr"), &link) && !matches(&parse("@code"), &link));
        assert!(!matches(&parse("link"), &pinned));
        assert!(matches(&parse("file report"), &file));
        assert!(matches(&parse("key"), &key));
        assert!(matches(&parse("pin"), &pinned));
        assert!(!matches(&parse("img"), &file));
    }

    #[test]
    fn images_match_their_kind_and_screenshots_their_source() {
        let image = Body::Image { hash: 1, width: 10, height: 10 };
        let mut shot = entry(image.clone(), false, false);
        shot.app = "C:\\Program Files\\Glimpse\\glimpse.exe".into();
        assert!(matches(&parse("screenshot"), &shot));
        assert!(matches(&parse("image"), &shot));
        let photo = entry(image, false, false);
        assert!(matches(&parse("picture"), &photo));
        assert!(!matches(&parse("screenshot"), &photo));
    }

    #[test]
    fn a_key_is_never_found_by_its_text() {
        let key = entry(text("ghp_secretsecretsecret"), true, false);
        assert!(!matches(&parse("secret"), &key));
        assert!(!matches(&parse("link"), &entry(text("https://x.y/?token=1"), true, false)));
    }

    #[test]
    fn links_are_single_urls() {
        assert!(is_link("https://github.com"));
        assert!(is_link(" HTTPS://Example.com "));
        assert!(is_link("MAILTO:a@example.com"));
        assert!(!is_link("HTTPS://"));
        assert!(is_link("  www.example.com\n"));
        assert!(!is_link("see https://github.com for more"));
        assert!(!is_link("https://"));
    }

    /// Health stash-8: one keystroke's filter over a whole history (the panel calls `matches` for every entry on the
    /// window thread). Non-ASCII text, file paths, and words over 64 bytes take the lowercase-copy path.
    /// `cargo test -p stash --release --lib health_bench_search_matches -- --ignored --nocapture`
    #[test]
    #[ignore = "timing probe; run with --release --nocapture"]
    fn health_bench_search_matches() {
        let accented = |bytes: usize| "Résumé für Zoë, café crème. ".repeat(bytes / 31);
        let cases: [(&str, Vec<Entry>); 4] = [
            ("500 ascii 1 KiB", (0..500).map(|_| entry(text(&"plain words ".repeat(85)), false, false)).collect()),
            ("500 accented 1 KiB", (0..500).map(|_| entry(text(&accented(1024)), false, false)).collect()),
            (
                "500 accented, 5 of 4 MiB",
                (0..500).map(|n| entry(text(&accented(if n % 100 == 0 { 4 << 20 } else { 1024 })), false, false)).collect(),
            ),
            (
                "500 file lists of 20 paths",
                (0..500)
                    .map(|n| {
                        let paths =
                            (0..20).map(|p| PathBuf::from(format!("C:\\Users\\alex\\Pictures\\{n}\\IMG_{p:04}.JPG"))).collect();
                        entry(Body::Files { paths }, false, false)
                    })
                    .collect(),
            ),
        ];
        let long_word = "x".repeat(80);
        for (name, entries) in &cases {
            for query in ["zebra", long_word.as_str()] {
                let q = parse(query);
                let started = std::time::Instant::now();
                let hits = entries.iter().filter(|e| matches(&q, e)).count();
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                println!("stash-8 {name}: word_bytes={} hits={hits} filter_ms={ms:.2}", query.len());
            }
        }
    }
}
