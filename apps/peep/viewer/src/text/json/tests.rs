use super::*;

/// A line long enough to be formatted: `{"pad": "xxx…"}` past `FORMAT_ABOVE_CHARS`.
fn long_object(extra: &str) -> String {
    format!("{{\"pad\":\"{}\"{extra}}}", "x".repeat(FORMAT_ABOVE_CHARS))
}

#[test]
fn json_extensions_pick_their_shape() {
    assert_eq!(shape("json"), Some(Shape::Document));
    assert_eq!(shape("JSON"), Some(Shape::Document));
    assert_eq!(shape("jsonl"), Some(Shape::Lines));
    assert_eq!(shape("ndjson"), Some(Shape::Lines));
    assert_eq!(shape("jsonc"), None);
    assert_eq!(shape("txt"), None);
}

#[test]
fn short_lines_stay_as_written() {
    assert!(format("{\n  \"a\": 1\n}", Shape::Document, false).is_none());
    assert!(format("{\"a\":1}\n{\"b\":2}", Shape::Lines, false).is_none());
}

#[test]
fn a_minified_document_gets_two_space_indents() {
    let src =
        format!("{{\"a\":[1,2.5e3,true,null],\"b\":{{}},\"c\":[],\"d\":{{\"e\":\"f, g: [h]\"}},\"p\":\"{}\"}}", "y".repeat(300));
    let got = format(&src, Shape::Document, false).unwrap();
    let want = format!(
        "{{\n  \"a\": [\n    1,\n    2.5e3,\n    true,\n    null\n  ],\n  \"b\": {{}},\n  \"c\": [],\n  \"d\": {{\n    \"e\": \"f, g: [h]\"\n  }},\n  \"p\": \"{}\"\n}}",
        "y".repeat(300)
    );
    assert_eq!(got.text, want);
    assert!(got.labels.is_none());
}

#[test]
fn escaped_quotes_and_backslashes_stay_inside_their_string() {
    let src = long_object(r#","q":"a\"b\\","r":"\\\"""#);
    let got = format(&src, Shape::Document, false).unwrap().text;
    assert!(got.contains(r#""q": "a\"b\\","#), "{got}");
    assert!(got.ends_with("\"r\": \"\\\\\\\"\"\n}"), "{got}");
}

#[test]
fn json_lines_are_formatted_one_by_one_and_keep_the_file_line_numbers() {
    let src = format!("{}\r\n\nnot json at all\n{{\"short\":1}}", long_object(""));
    let got = format(&src, Shape::Lines, false).unwrap();
    let rows: Vec<&str> = got.text.split('\n').collect();
    assert_eq!(rows[0], "{");
    assert!(rows[1].starts_with("  \"pad\": \"xxx"));
    assert_eq!(rows[2..], ["}", "", "not json at all", "{", "  \"short\": 1", "}"]);
    assert_eq!(got.labels.unwrap(), [1, 0, 0, 2, 3, 4, 0, 0]);
}

#[test]
fn text_that_is_not_json_is_refused() {
    let pad = "z".repeat(FORMAT_ABOVE_CHARS);
    for src in [
        format!("\"{pad}\""),
        format!("// {pad}\n{{}}"),
        format!("{{\"a\":1]{pad}"),
        format!("{{\"a\": /* {pad} */ 1}}"),
        format!("[1, 2, \"{pad}"),
    ] {
        assert!(format(&src, Shape::Document, false).is_none(), "{src}");
    }
    assert!(format(&format!("plain {pad}"), Shape::Lines, false).is_none());
}

#[test]
fn a_cut_file_formats_as_far_as_it_goes() {
    let src = format!("[{{\"a\":\"{}\"}},{{\"b\":\"unfinish", "w".repeat(FORMAT_ABOVE_CHARS));
    assert!(format(&src, Shape::Document, false).is_none());
    let got = format(&src, Shape::Document, true).unwrap().text;
    assert!(got.ends_with("{\n    \"b\": \"unfinish"), "{got}");
}

#[test]
fn several_values_in_a_document_follow_each_other() {
    let src = format!("{} {}", long_object(""), "[1]");
    let got = format(&src, Shape::Document, false).unwrap().text;
    assert!(got.ends_with("}\n[\n  1\n]"), "{got}");
}

#[test]
fn a_huge_string_shows_its_start_and_how_much_was_left_out() {
    let blob = "QUJD".repeat(50_000);
    let got = format(&format!("{{\"data\":\"{blob}\",\"after\":1}}"), Shape::Document, false).unwrap().text;
    let kept = &blob[..ELIDED_KEEP_CHARS];
    assert!(got.contains(&format!("\"data\": \"{kept}\u{2026} (198,976 more characters)\",")), "{}", &got[..200]);
    assert!(got.ends_with("\"after\": 1\n}"));
    // Just under the limit is shown whole.
    let whole = "é".repeat(ELIDE_ABOVE_CHARS);
    assert!(format(&format!("[\"{whole}\"]"), Shape::Document, false).unwrap().text.contains(&whole));
}

#[test]
fn deep_nesting_is_refused() {
    let nested = |depth: usize| format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
    assert!(format(&nested(MAX_DEPTH + 1), Shape::Document, false).is_none());
    assert!(format(&nested(MAX_DEPTH), Shape::Document, false).is_some());
}
