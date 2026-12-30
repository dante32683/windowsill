use std::fs;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read Rust source directory") {
        let path = entry.expect("read Rust source entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn app_sources() -> Vec<PathBuf> {
    let mut files = Vec::new();
    rust_sources(&repo_root().join("src"), &mut files);
    files
}

fn line_number(source: &str, offset: usize) -> usize {
    source[..offset]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

fn push_normal_string(bytes: &[u8], start: usize, out: &mut Vec<(usize, String)>) -> usize {
    let mut cursor = start + 1;
    let content_start = cursor;
    while cursor < bytes.len() {
        match bytes[cursor] {
            b'\\' => cursor = (cursor + 2).min(bytes.len()),
            b'"' => {
                out.push((
                    content_start,
                    String::from_utf8_lossy(&bytes[content_start..cursor]).into_owned(),
                ));
                return cursor + 1;
            }
            _ => cursor += 1,
        }
    }
    bytes.len()
}

fn push_raw_string(bytes: &[u8], r_index: usize, out: &mut Vec<(usize, String)>) -> Option<usize> {
    let mut quote = r_index + 1;
    while bytes.get(quote) == Some(&b'#') {
        quote += 1;
    }
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }
    let hashes = quote - r_index - 1;
    let content_start = quote + 1;
    let mut cursor = content_start;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"'
            && bytes
                .get(cursor + 1..cursor + 1 + hashes)
                .is_some_and(|tail| tail.iter().all(|byte| *byte == b'#'))
        {
            out.push((
                content_start,
                String::from_utf8_lossy(&bytes[content_start..cursor]).into_owned(),
            ));
            return Some(cursor + 1 + hashes);
        }
        cursor += 1;
    }
    Some(bytes.len())
}

fn string_literals(source: &str) -> Vec<(usize, String)> {
    let bytes = source.as_bytes();
    let mut literals = Vec::new();
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            cursor = push_normal_string(bytes, cursor, &mut literals);
        } else {
            let raw_start = if bytes[cursor] == b'r' {
                Some(cursor)
            } else if bytes.get(cursor..cursor + 2) == Some(&b"br"[..]) {
                Some(cursor + 1)
            } else {
                None
            };
            if let Some(r_index) = raw_start
                && let Some(end) = push_raw_string(bytes, r_index, &mut literals)
            {
                cursor = end;
                continue;
            }
            cursor += 1;
        }
    }
    literals
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn has_click_or_tap_to(text: &str) -> bool {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if start > 0 && is_word(bytes[start - 1]) {
            continue;
        }
        let end_word = if bytes[start..]
            .get(..5)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"click"))
        {
            start + 5
        } else if bytes[start..]
            .get(..3)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"tap"))
        {
            start + 3
        } else {
            continue;
        };
        if end_word < bytes.len() && !bytes[end_word].is_ascii_whitespace() {
            continue;
        }
        let mut to = end_word;
        while to < bytes.len() && bytes[to].is_ascii_whitespace() {
            to += 1;
        }
        if bytes
            .get(to..to + 2)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"to"))
            && (to + 2 == bytes.len() || !is_word(bytes[to + 2]))
        {
            return true;
        }
    }
    false
}

fn has_word(line: &str, word: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = word.as_bytes();
    bytes.windows(needle.len()).enumerate().any(|(start, hit)| {
        hit == needle
            && (start == 0 || !is_word(bytes[start - 1]))
            && (start + needle.len() == bytes.len() || !is_word(bytes[start + needle.len()]))
    })
}

#[test]
fn no_text_tells_people_to_click_or_tap_to_do_something() {
    let mut hits = Vec::new();
    for path in app_sources() {
        let source = fs::read_to_string(&path).expect("read Rust source");
        for (offset, text) in string_literals(&source) {
            if has_click_or_tap_to(&text) {
                hits.push(format!(
                    "{}:{}",
                    path.display(),
                    line_number(&source, offset)
                ));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "click/tap instructions found: {}",
        hits.join(", ")
    );
}

#[test]
fn no_window_shows_the_pointing_hand() {
    let forbidden = ["InputSystemCursorShape.Hand", "IDC_HAND", "32649"];
    let mut hits = Vec::new();
    for path in app_sources() {
        let source = fs::read_to_string(&path).expect("read Rust source");
        for (index, line) in source.lines().enumerate() {
            if forbidden
                .iter()
                .any(|word| line.contains(word) && has_word(line, word))
            {
                hits.push(format!("{}:{}", path.display(), index + 1));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "pointing hand cursor found: {}",
        hits.join(", ")
    );
}

#[test]
fn the_tray_quit_item_names_the_app() {
    let tray = fs::read_to_string(repo_root().join("src/platform/tray.rs"))
        .expect("read src/platform/tray.rs");
    assert!(tray.contains("\"Quit Banners\""));
}
