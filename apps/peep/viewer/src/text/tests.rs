use super::*;

fn detected(text: &str) -> Vec<&str> {
    urls(text).into_iter().map(|range| &text[range]).collect()
}

#[test]
fn detects_only_allowed_absolute_url_schemes() {
    assert_eq!(
        detected("https://example.com http://example.org mailto:a@example.com"),
        ["https://example.com", "http://example.org", "mailto:a@example.com"]
    );
    assert_eq!(detected("HTTPS://EXAMPLE.COM MAILTO:a@example.com"), ["HTTPS://EXAMPLE.COM", "MAILTO:a@example.com"]);
    assert!(detected("ftp://example.com file:///a javascript:alert(1) /relative ./file #anchor").is_empty());
    assert!(detected("xhttps://example.com ftp://https://example.com https:// mailto:").is_empty());
}

#[test]
fn url_runs_stop_at_source_delimiters_and_unicode_whitespace() {
    assert_eq!(
        detected("<a href=\"https://example.com/a?q=1&x=2\">x</a> 'mailto:a@b.com' <http://b.com>"),
        ["https://example.com/a?q=1&x=2", "mailto:a@b.com", "http://b.com"]
    );
    assert_eq!(
        detected("😀 https://example.com/é\u{2003}http://b.com\nmailto:x@y.com"),
        ["https://example.com/é", "http://b.com", "mailto:x@y.com"]
    );
}

#[test]
fn urls_trim_prose_punctuation_and_balance_parentheses() {
    assert_eq!(
        detected("(https://example.com/a_(b)). https://x.com/a(b(c));, http://x.com/a,b;c?q=x.y"),
        ["https://example.com/a_(b)", "https://x.com/a(b(c))", "http://x.com/a,b;c?q=x.y"]
    );
    assert_eq!(
        detected("https://x.com/a%29 https://x.com/a( http://x.com/a));."),
        ["https://x.com/a%29", "https://x.com/a(", "http://x.com/a"]
    );
}

#[test]
fn wrapped_url_ranges_use_row_local_utf16_offsets() {
    let text = "😀 https://example.com/é😀 tail";
    let urls = urls(text);
    let split = text.find("com").unwrap();
    let first = row_links(text, &urls, 0..split);
    assert_eq!(first.len(), 1);
    assert_eq!((first[0].0.startPosition, first[0].0.length, first[0].1), (3, 16, 0));
    let second = row_links(text, &urls, split..text.len());
    assert_eq!(second.len(), 1);
    assert_eq!((second[0].0.startPosition, second[0].0.length, second[0].1), (0, 7, 0));
    assert!(row_links(text, &urls, urls[0].end..text.len()).is_empty());
    assert!(row_links(text, &urls, 0..0).is_empty());
}

#[test]
fn url_cache_keeps_plain_lines_and_is_bounded() {
    let mut cache = HashMap::new();
    assert!(cached_urls(&mut cache, 0, "ordinary text").is_empty());
    assert!(cache.get(&0).is_some_and(Vec::is_empty), "a line with no links is scanned once, not on every row");
    // The cached answer is used: a different text for the same line isn't scanned again.
    assert!(cached_urls(&mut cache, 0, "https://example.com").is_empty());
    cache.clear();

    for line in 0..URL_CACHE_ROWS {
        assert_eq!(cached_urls(&mut cache, line, "https://example.com").len(), 1);
    }
    assert_eq!(cache.len(), URL_CACHE_ROWS);

    assert_eq!(cached_urls(&mut cache, URL_CACHE_ROWS, "https://example.com").len(), 1);
    assert_eq!(cache.len(), 1, "adding a URL-bearing line clears the bounded cache");
    assert!(!cache.contains_key(&0));
}

#[test]
fn decodes_the_common_encodings() {
    assert_eq!(decode(b"\xEF\xBB\xBFhi \xE2\x80\x94", false), "hi \u{2014}");
    assert_eq!(decode(&[0xFF, 0xFE, b'h', 0, b'i', 0, 0x3D, 0xD8, 0x00, 0xDE], false), "hi\u{1F600}");
    assert_eq!(decode(&[0xFE, 0xFF, 0, b'h', 0, b'i'], false), "hi");
    let utf32 = |big: bool| -> Vec<u8> {
        let mut bytes = if big { UTF32_BE_BOM.to_vec() } else { UTF32_LE_BOM.to_vec() };
        for c in "hi\u{1F600}".chars() {
            bytes.extend(if big { (c as u32).to_be_bytes() } else { (c as u32).to_le_bytes() });
        }
        bytes
    };
    assert_eq!(decode(&utf32(false), false), "hi\u{1F600}");
    assert_eq!(decode(&utf32(true), false), "hi\u{1F600}");
    assert_eq!(decode(b"caf\xE9 \x93q\x94", false), "caf\u{e9} \u{201C}q\u{201D}");
    // A character cut at the 4 MB mark is dropped; without the cut flag the file is Windows-1252.
    let mut cut = "ab\u{2014}".as_bytes().to_vec();
    cut.pop();
    assert_eq!(decode(&cut, true), "ab");
}

#[test]
fn one_invalid_byte_keeps_a_utf8_file_utf8() {
    let mut file = "caf\u{e9} na\u{ef}ve \u{2014} r\u{e9}sum\u{e9} \u{2713}\n".repeat(500).into_bytes();
    // Replace an ASCII byte (a line feed) so exactly one sequence becomes invalid.
    let at = file.len() * 3 / 4 + file[file.len() * 3 / 4..].iter().position(|&b| b == b'\n').unwrap();
    file[at] = 0xFF;
    let text = decode(&file, false);
    assert_eq!(text.matches('\u{FFFD}').count(), 1);
    assert!(text.starts_with("caf\u{e9} na\u{ef}ve \u{2014} r\u{e9}sum\u{e9} \u{2713}\n"));
    // Mostly invalid sequences are still Windows-1252, even with ASCII around them.
    let latin1 = b"Jos\xE9 S\xE3o Paulo, Fran\xE7ois, \xC5ngstr\xF6m, na\xEFve";
    assert_eq!(decode(latin1, false), "Jos\u{e9} S\u{e3}o Paulo, Fran\u{e7}ois, \u{c5}ngstr\u{f6}m, na\u{ef}ve");
}

#[test]
fn utf16_without_a_mark_is_recognized_from_its_zero_bytes() {
    let le: Vec<u8> = "hello caf\u{e9}\nline two\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let be: Vec<u8> = "hello caf\u{e9}\nline two\n".encode_utf16().flat_map(u16::to_be_bytes).collect();
    assert_eq!(utf16_without_bom(&le), Some(Utf16Order::Little));
    assert_eq!(utf16_without_bom(&be), Some(Utf16Order::Big));
    assert_eq!(decode(&le, false), "hello caf\u{e9}\nline two\n");
    assert_eq!(decode(&be, false), "hello caf\u{e9}\nline two\n");
    assert_eq!(utf16_without_bom(b"plain ascii text"), None);
    assert_eq!(utf16_without_bom(&[b'a', 0, 0, 0, b'b', 0, 0, 0]), None);
    assert_eq!(utf16_without_bom(&[0; 32]), None);
    // Control bytes in the text half mean binary data.
    assert_eq!(utf16_without_bom(&[1, 0, 2, 0, 3, 0, 4, 0]), None);
}

#[test]
fn mark_less_utf16_text_with_a_tab_makes_a_csv_after_decoding() {
    let bytes: Vec<u8> = "a\tb\n1\t2\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(decode(&bytes, false), "a\tb\n1\t2\n");
}

#[test]
fn long_non_ascii_lines_find_characters_through_the_kept_offsets() {
    // Four-byte, two-byte, and one-byte characters mixed, long enough for several kept offsets.
    let line: String = (0..MARK_EVERY * 5 + 77).map(|i| ['\u{1F600}', '\u{e9}', 'x'][i % 3]).collect();
    let lines = Lines::new(line.clone());
    assert_eq!(lines.marks[&0].len(), 6);
    for from in [0, 1, MARK_EVERY - 1, MARK_EVERY, MARK_EVERY + 1, MARK_EVERY * 5, MARK_EVERY * 5 + 76, MARK_EVERY * 9] {
        let naive: String = line.chars().skip(from).take(40).collect();
        assert_eq!(lines.slice(0, from, from + 40), naive, "from {from}");
        let naive_byte = line.char_indices().nth(from).map_or(line.len(), |(b, _)| b);
        assert_eq!(lines.byte_of(0, from), naive_byte, "from {from}");
    }
    // The cost is linear: a million-character line keeps an offset every `MARK_EVERY` characters, so a slice anywhere
    // walks at most `MARK_EVERY` of them. Counted by the structure, not the clock, which a loaded machine skews.
    let huge = Lines::new("\u{e9}".repeat(1_000_000));
    assert_eq!(huge.marks[&0].len(), 1_000_000 / MARK_EVERY + 1);
    for row in 0..1_000_000 / 100 {
        assert_eq!(huge.slice(0, row * 100, row * 100 + 100).chars().count(), 100);
    }
}

#[test]
fn typing_keys_are_the_ones_the_find_box_leaves_to_the_character_message() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_BACK, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_F3, VK_F5, VK_HOME, VK_LEFT, VK_NEXT, VK_RETURN, VK_TAB,
    };
    for vk in [VK_SPACE, VK_0, VK_9, VK_A, VK_Z, VK_NUMPAD0, VK_DIVIDE, VK_OEM_1, VK_OEM_3, VK_OEM_4, VK_OEM_8, VK_OEM_102] {
        assert!(types_character(vk.0), "{vk:?}");
    }
    for vk in [VK_ESCAPE, VK_RETURN, VK_BACK, VK_DELETE, VK_LEFT, VK_HOME, VK_F3, VK_F5, VK_DOWN, VK_NEXT, VK_TAB] {
        assert!(!types_character(vk.0), "{vk:?}");
    }
}

#[test]
fn tabs_and_controls_are_normalized() {
    assert_eq!(normalize("a\tb\x1b\r\n"), "a    b\u{FFFD}\r\n");
}

#[test]
fn lines_split_on_every_line_ending() {
    let l = Lines::new("one\r\ntwo\nthree".to_string());
    assert_eq!((l.len(), l.get(0), l.get(1), l.get(2)), (3, "one", "two", "three"));
    let l = Lines::new("a\n".to_string());
    assert_eq!(l.len(), 1);
    let l = Lines::new("a\rb\rc".to_string());
    assert_eq!((l.len(), l.get(0), l.get(1), l.get(2)), (3, "a", "b", "c"));
    let l = Lines::new("a\r\r\nb\r".to_string());
    assert_eq!((l.len(), l.get(0), l.get(1), l.get(2)), (3, "a", "", "b"));
    let l = Lines::new(String::new());
    assert_eq!((l.len(), l.get(0)), (1, ""));
    let l = Lines::new("h\u{e9}llo w\u{f6}rld".to_string());
    assert_eq!(l.chars[0], 11);
    assert_eq!(l.slice(0, 1, 4), "\u{e9}ll");
    assert_eq!(l.slice(0, 9, 40), "ld");
}

#[test]
fn wrapping_and_locating_rows() {
    assert_eq!(rows_of(0, 10), 1);
    assert_eq!(rows_of(10, 10), 1);
    assert_eq!(rows_of(11, 10), 2);
    let l = Lines::new("short\n".to_string() + &"x".repeat(25) + "\nlast");
    let (cum, starts) = cumulative_rows(&l, 10);
    assert_eq!(cum, vec![0, 1, 4, 5]);
    assert!(starts.is_empty());
    assert_eq!(locate(&cum, 0), (0, 0));
    assert_eq!(locate(&cum, 1), (1, 0));
    assert_eq!(locate(&cum, 3), (1, 2));
    assert_eq!(locate(&cum, 4), (2, 0));
}

#[test]
fn cumulative_wrapped_rows_match_the_fit_count_with_truncation() {
    let lines = Lines::new("x".repeat(23) + "\nshort");
    let cols = 10;
    let truncated = true;
    let cumulative_total = cumulative_rows(&lines, cols).0.last().copied().unwrap_or(0) as usize + usize::from(truncated);
    let fit_total = lines.total_rows(cols) + usize::from(truncated);

    assert_eq!(cumulative_total, 5);
    assert_eq!(cumulative_total, fit_total);
}

#[test]
fn wide_characters_count_two_columns_when_wrapping() {
    // Ten CJK characters are twenty columns: at ten columns they take two rows of five, not one row of ten.
    let l = Lines::new("\u{4E2D}".repeat(10) + "\nabc");
    assert_eq!(l.widths, vec![20, 3]);
    assert_eq!(l.row_starts(0, 10), vec![0, 5]);
    let (cum, starts) = cumulative_rows(&l, 10);
    assert_eq!(cum, vec![0, 2, 3]);
    assert_eq!(starts[&0], vec![0, 5]);
    assert_eq!(l.total_rows(10), 3);
    // A wide character that would cross the edge moves to the next row, so rows can hold fewer columns.
    let odd = Lines::new("a".to_string() + &"\u{4E2D}".repeat(4));
    assert_eq!(odd.row_starts(0, 4), vec![0, 2, 4]);
    // Columns, not characters: two combining marks take none and the emoji takes two.
    let mixed = Lines::new("e\u{301}\u{301}\u{1F600}x".to_string());
    assert_eq!((mixed.chars[0], mixed.widths[0]), (5, 4));
    assert_eq!(mixed.columns_between(0, 0, 4), 3);
    assert_eq!(rows_of(5, 10), 1);
}

#[test]
fn scroll_clamps() {
    assert_eq!(max_top(100, 30), 70);
    assert_eq!(max_top(10, 30), 0);
    assert_eq!(max_top(0, 0), 0);
}

#[test]
fn picks_a_syntax_by_extension_name_then_shebang() {
    let syn = load_syntaxes();
    let name = |hint: Hint| pick_syntax(&syn.set, &hint).map(|s| s.name.clone());
    let by_ext = |e: &str| name(Hint::of_path(Path::new(&format!("x.{e}")), ""));
    assert_eq!(by_ext("rs").as_deref(), Some("Rust"));
    assert!(by_ext("toml").is_some());
    assert!(by_ext("ts").is_some());
    assert_eq!(by_ext("mts"), by_ext("ts"));
    assert!(by_ext("ps1").is_some());
    assert!(by_ext("sv").is_some());
    assert!(by_ext("v").is_some());
    assert!(by_ext("vhd").is_some());
    assert_eq!(by_ext("zzz"), None);
    assert!(name(Hint::of_path(Path::new("Makefile"), "")).is_some());
    assert!(name(Hint::of_path(Path::new("run"), "#!/bin/bash")).is_some());
    assert_eq!(name(Hint::of_path(Path::new("notes"), "just words")), None);
}

#[test]
fn highlighting_is_lazy_and_matches_after_a_jump() {
    let syn = load_syntaxes();
    let src: String = (0..400).map(|i| format!("fn f{i}() {{ let x = \"s\"; }}\n")).collect();
    let lines = Lines::new(src);
    let far = Instant::now() + crate::style::UNHURRIED;
    let mut a = Hl::new(syn.clone(), &Hint::lang("rs")).unwrap();
    assert!(a.ensure(&lines, 300, far));
    let mut b = Hl::new(syn, &Hint::lang("rs")).unwrap();
    assert!(b.ensure(&lines, 10, far));
    assert!(b.spans(300).is_none());
    assert!(b.ensure(&lines, 300, far));
    assert_eq!(a.spans(300), b.spans(300));
    assert!(a.spans(300).is_some_and(|s| s.len() > 3));
    // Going back uses a saved checkpoint instead of reparsing from the top.
    assert!(a.ensure(&lines, 5, far));
}

/// PEEP-12: `total_rows` (the card's `fit`, at open and on every resize step) counts every line again. Times it and
/// `cumulative_rows` (the draw's row table, rebuilt when the column count changes) on 4 MiB texts, the read cap.
/// `cargo test -p peep-viewer --release health_bench_total_rows -- --ignored --nocapture`
#[test]
#[ignore = "timing probe; run with --release --nocapture"]
fn health_bench_total_rows() {
    let cols = 100;
    let ascii_log = "2026-11-16 12:00:00 INFO worker: request finished in 12 ms with status 200 OK\n".repeat(MAX_BYTES / 80);
    let one_line = "x".repeat(MAX_BYTES);
    let cjk = ("\u{4E2D}\u{6587}".repeat(60) + "\n").repeat(MAX_BYTES / 361);
    for (name, text) in [("ascii-log", ascii_log), ("one-line", one_line), ("cjk", cjk)] {
        let lines = Lines::new(text);
        let started = std::time::Instant::now();
        let rows = lines.total_rows(cols);
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        let started = std::time::Instant::now();
        let cum = cumulative_rows(&lines, cols);
        let cum_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!("peep-12 {name}: lines={} rows={rows} total_rows_ms={total_ms:.2} cumulative_rows_ms={cum_ms:.2}", lines.len());
        assert_eq!(*cum.0.last().unwrap() as usize, rows);
    }
}
