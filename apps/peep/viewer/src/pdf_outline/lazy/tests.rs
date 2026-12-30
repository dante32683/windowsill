//! The lazy reader on files written here by hand (the layouts `lopdf` doesn't write: bare-line-feed rows, junk
//! before the header, a chain of updates, a hybrid file, an indirect `Length`) and on mutations of them. The walk's
//! own tests (`walk/tests.rs`) check it against `lopdf`'s whole-file load on every document they build.
use super::*;
use crate::pdf_outline::walk;
use lopdf::dictionary;

const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>";
const PAGES: &str = "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>";
const PAGE: &str = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>";
const OUTLINES: &str = "<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>";
const ONE: &str = "<< /Title (Chapter 1) /Parent 4 0 R /Next 7 0 R /Dest [3 0 R /Fit] >>";
const TWO: &str = "<< /Title <FEFF0054\n0077006F> /Parent 4 0 R /Prev 6 0 R /A << /S /GoTo /D [5 0 R /Fit] >> >>";

/// The two-chapter outline's objects, numbered from 1.
fn outlined() -> Vec<String> {
    [CATALOG, PAGES, PAGE, OUTLINES, PAGE, ONE, TWO].map(String::from).to_vec()
}

/// A PDF of `objects` (object 1 is the catalog) after `junk`, with a classic table whose rows end in `row_end`.
fn classic(junk: &str, objects: &[String], row_end: &str) -> Vec<u8> {
    let mut out = format!("{junk}%PDF-1.7\n").into_bytes();
    let base = junk.len();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len() - base);
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len() - base;
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f{row_end}", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n{row_end}").as_bytes());
    }
    let trailer = format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1);
    out.extend_from_slice(trailer.as_bytes());
    out
}

fn titles(bytes: &Vec<u8>) -> (Vec<(String, u32)>, Option<String>) {
    let reader = Lazy::open(bytes, bytes.len() as u64, WALK).unwrap();
    let entries = walk::read(&reader, 2).into_iter().map(|e| (e.title, e.page)).collect();
    (entries, reader.trouble())
}

fn both() -> Vec<(String, u32)> {
    vec![("Chapter 1".into(), 0), ("Two".into(), 1)]
}

#[test]
fn a_classic_table_reads_with_either_row_ending_and_junk_before_the_header() {
    for (junk, row_end) in [("", " \n"), ("", "\r\n"), ("", "\n"), ("junk before %PDF\n", " \r")] {
        let bytes = classic(junk, &outlined(), row_end);
        assert_eq!(titles(&bytes), (both(), None), "{row_end:?}");
        assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Present);
    }
}

#[test]
fn presence_says_no_only_for_a_file_read_as_written() {
    let mut objects = outlined();
    objects[0] = "<< /Type /Catalog /Pages 2 0 R >>".into();
    let bytes = classic("", &objects, " \n");
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Absent);
    objects[0] = CATALOG.into();
    objects[3] = "<< /Type /Outlines /Count 0 >>".into();
    let bytes = classic("", &objects, " \n");
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Absent, "an outline without items");
    // Not a PDF, a wrong startxref, and a file cut short: it can't tell.
    for bytes in [b"%PDF-1.7\nno table".to_vec(), b"not a pdf".to_vec()] {
        assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(_)));
    }
    let good = classic("", &outlined(), " \n");
    let mark = good.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
    let mut wrong = good[..mark].to_vec();
    wrong.extend_from_slice(b"9\n%%EOF\n");
    assert!(matches!(presence(&wrong, wrong.len() as u64), Presence::Unsure(_)));
    let cut = good[..good.len() / 2].to_vec();
    assert!(matches!(presence(&cut, cut.len() as u64), Presence::Unsure(_)));
}

/// An update appended to the file (7.5.6): a new catalog with the outline, its own table, and `Prev` back to the
/// first one. The newest catalog wins, and the older objects still read through the older table.
#[test]
fn an_update_s_newer_objects_win_and_older_ones_still_read() {
    let mut objects = outlined();
    objects[0] = "<< /Type /Catalog /Pages 2 0 R >>".into();
    let mut bytes = classic("", &objects, "\r\n");
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Absent);
    let prev = {
        let mark = bytes.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
        std::str::from_utf8(&bytes[mark..]).unwrap().lines().next().unwrap().to_owned()
    };
    let at = bytes.len();
    bytes.extend_from_slice(format!("1 0 obj\n{CATALOG}\nendobj\n").as_bytes());
    let xref = bytes.len();
    let update = format!(
        "xref\n0 1\n0000000000 65535 f\r\n1 1\n{at:010} 00000 n\r\ntrailer\n<< /Size 8 /Root 1 0 R /Prev {prev} >>\nstartxref\n{xref}\n%%EOF\n"
    );
    bytes.extend_from_slice(update.as_bytes());
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Present);
    assert_eq!(titles(&bytes), (both(), None));
}

/// A cross-reference stream with its type field left out (it then means type 1), an object stream whose `Length` is
/// an indirect object, and a hybrid file's `XRefStm` naming objects its table leaves out.
#[test]
fn cross_reference_streams_object_streams_and_hybrid_files_read() {
    // Objects 6 and 7 (the items) go into object stream 8, whose length is object 9.
    let members = format!("6 0 7 {}\n{ONE}\n{TWO}", ONE.len() + 1);
    let first = members.find('<').unwrap();
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut at = Vec::new();
    for (i, body) in outlined().iter().enumerate().take(5) {
        at.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let stream_at = bytes.len();
    bytes.extend_from_slice(
        format!("8 0 obj\n<< /Type /ObjStm /N 2 /First {first} /Length 9 0 R >>\nstream\n{members}\nendstream\nendobj\n")
            .as_bytes(),
    );
    let length_at = bytes.len();
    bytes.extend_from_slice(format!("9 0 obj\n{}\nendobj\n", members.len()).as_bytes());
    // The stream: W [1 4 1], rows for objects 6 and 7 (in stream 8, at 0 and 1).
    let rows: Vec<u8> = [[2u8, 0, 0, 0, 8, 0], [2, 0, 0, 0, 8, 1]].concat();
    let stream_xref_at = bytes.len();
    bytes.extend_from_slice(
        format!("10 0 obj\n<< /Type /XRef /W [1 4 1] /Index [6 2] /Size 11 /Length {} >>\nstream\n", rows.len()).as_bytes(),
    );
    bytes.extend_from_slice(&rows);
    bytes.extend_from_slice(b"\nendstream\nendobj\n");
    let xref = bytes.len();
    let mut table = "xref\n0 6\n0000000000 65535 f \n".to_owned();
    for offset in &at {
        table += &format!("{offset:010} 00000 n \n");
    }
    table += &format!("8 2\n{stream_at:010} 00000 n \n{length_at:010} 00000 n \n");
    table += &format!("trailer\n<< /Size 11 /Root 1 0 R /XRefStm {stream_xref_at} >>\nstartxref\n{xref}\n%%EOF\n");
    bytes.extend_from_slice(table.as_bytes());
    assert_eq!(titles(&bytes), (both(), None));
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Present);
    // The same objects found through a cross-reference stream alone, its type field left out (so every row is type
    // 1), compressed as writers do.
    let mut rows = Vec::new();
    for offset in at.iter().chain([&stream_at, &length_at]) {
        rows.extend_from_slice(&(*offset as u32).to_be_bytes());
        rows.push(0);
    }
    let compressed = {
        use std::io::Write;
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(&rows).unwrap();
        zlib.finish().unwrap()
    };
    let mut alone = bytes[..stream_xref_at].to_vec();
    let start = alone.len();
    alone.extend_from_slice(
        format!(
            "10 0 obj\n<< /Type /XRef /W [0 4 1] /Index [1 5 8 2] /Size 11 /Root 1 0 R /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .as_bytes(),
    );
    alone.extend_from_slice(&compressed);
    alone.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{start}\n%%EOF").as_bytes());
    // Objects 6 and 7 aren't in this stream, so the outline has no items to find.
    assert_eq!(presence(&alone, alone.len() as u64), Presence::Absent);
}

#[test]
fn an_encrypted_file_is_left_to_lopdf_and_its_object_streams_unread() {
    let bytes = classic("", &outlined(), " \n");
    let mut encrypted = bytes.clone();
    let at = encrypted.windows(9).rposition(|w| w == b"/Root 1 0").unwrap();
    encrypted.splice(at..at, b"/Encrypt 99 0 R ".iter().copied());
    let reader = Lazy::open(&encrypted, encrypted.len() as u64, WALK).unwrap();
    assert!(reader.encrypted());
    // The catalog's names and references aren't encrypted (7.6.2), so presence still answers.
    assert_eq!(presence(&encrypted, encrypted.len() as u64), Presence::Present);
    assert!(reader.object_stream(8, Length::MayBeCompressed).is_err_and(|why| why.contains("encrypted")));
}

/// A file being built: `junk`, the header, and objects after it, at offsets counted from the header.
struct Builder {
    bytes: Vec<u8>,
    base: usize,
}

impl Builder {
    fn new(junk: &str) -> Builder {
        Builder { bytes: format!("{junk}%PDF-1.7\n").into_bytes(), base: junk.len() }
    }

    /// An update to `bytes`, a whole file.
    fn after(bytes: Vec<u8>) -> Builder {
        Builder { bytes, base: 0 }
    }

    fn at(&self) -> usize {
        self.bytes.len() - self.base
    }

    fn object(&mut self, number: u32, body: &str) -> usize {
        let at = self.at();
        self.bytes.extend_from_slice(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes());
        at
    }

    /// A stream object whose dictionary holds `dict` and the length of `data`.
    fn stream(&mut self, number: u32, dict: &str, data: &[u8]) -> usize {
        let at = self.at();
        self.bytes.extend_from_slice(format!("{number} 0 obj\n<< {dict} /Length {} >>\nstream\n", data.len()).as_bytes());
        self.bytes.extend_from_slice(data);
        self.bytes.extend_from_slice(b"\nendstream\nendobj\n");
        at
    }

    fn finish(mut self, xref: usize) -> Vec<u8> {
        self.bytes.extend_from_slice(format!("startxref\n{xref}\n%%EOF\n").as_bytes());
        self.bytes
    }
}

/// A cross-reference stream row of widths `[1 8 2]`.
fn row(kind: u8, second: u64, third: u16) -> Vec<u8> {
    [&[kind][..], &second.to_be_bytes(), &third.to_be_bytes()].concat()
}

/// A PDF after `junk` with objects 1 to 5 of `outlined` at top level and `members` in object stream 8, whose header
/// lists only the members numbered in `listed`. Cross-reference stream 9 alone finds them, each member at its place
/// in `members`. The file and the cross-reference stream's offset.
fn streamed(junk: &str, members: &[(u32, &str)], listed: &[u32]) -> (Vec<u8>, usize) {
    let mut file = Builder::new(junk);
    let mut rows = vec![row(0, 0, 0)];
    for (i, body) in (1..).zip(outlined().iter().take(5)) {
        rows.push(row(1, file.object(i, body) as u64, 0));
    }
    let (mut header, mut body) = (String::new(), Vec::new());
    for (number, text) in members {
        if listed.contains(number) {
            header += &format!("{number} {} ", body.iter().map(|b: &&str| b.len() + 1).sum::<usize>());
        }
        body.push(*text);
    }
    let data = format!("{header}\n{}", body.join("\n"));
    let stream = file.stream(8, &format!("/Type /ObjStm /N {} /First {}", listed.len(), header.len() + 1), data.as_bytes());
    for (index, (number, _)) in (0..).zip(members) {
        assert_eq!(rows.len(), *number as usize, "members are numbered from 6");
        rows.push(row(2, 8, index));
    }
    rows.push(row(1, stream as u64, 0));
    let xref = file.at();
    rows.push(row(1, xref as u64, 0));
    file.stream(9, "/Type /XRef /W [1 8 2] /Size 10 /Root 1 0 R", &rows.concat());
    (file.finish(xref), xref)
}

#[test]
fn a_read_longer_than_the_whole_budget_is_refused_before_room_is_set_aside() {
    let mut objects = outlined();
    objects.push(format!("({})", "x".repeat(5 << 20)));
    let bytes = classic("", &objects, " \n");
    let reader = Lazy::open(&bytes, bytes.len() as u64, PRESENCE).unwrap();
    assert!(reader.bytes(0, 5 << 20).is_err_and(|why| why.contains("more than the read budget")));
    assert_eq!(reader.bytes(0, 5).unwrap(), b"%PDF-");
}

#[test]
fn an_object_stream_member_is_held_to_the_object_window() {
    let long = format!("<< /Title ({}) /Parent 4 0 R /Dest [3 0 R /Fit] >>", "x".repeat(PRESENCE.object_bytes));
    let (bytes, _) = streamed("", &[(6, &long), (7, TWO)], &[6, 7]);
    assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(why) if why.contains("window")));
    let (bytes, _) = streamed("", &[(6, ONE), (7, TWO)], &[6, 7]);
    assert_eq!(presence(&bytes, bytes.len() as u64), Presence::Present);
    assert_eq!(titles(&bytes), (both(), None));
}

/// Empty `0 0` subsection headers: many read from one window, and too many across the sections refused.
#[test]
fn subsection_headers_parse_from_one_window_and_have_a_total_cap() {
    let with_empty = |mut bytes: Vec<u8>, count: usize| {
        let at = bytes.windows(6).rposition(|w| w == b"\nxref\n").unwrap() + 6;
        bytes.splice(at..at, "0 0\n".repeat(count).into_bytes());
        bytes
    };
    let bytes = with_empty(classic("", &outlined(), " \n"), 9_000);
    assert_eq!(titles(&bytes), (both(), None));
    // A second section of as many: each would pass alone, but not both.
    let bytes = with_empty(classic("", &outlined(), " \n"), 6_000);
    let prev = {
        let mark = bytes.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
        std::str::from_utf8(&bytes[mark..]).unwrap().lines().next().unwrap().to_owned()
    };
    let mut update = Builder::after(bytes);
    let xref = update.at();
    let table =
        format!("xref\n{}0 1\n0000000000 65535 f \ntrailer\n<< /Size 8 /Root 1 0 R /Prev {prev} >>\n", "0 0\n".repeat(6_000));
    update.bytes.extend_from_slice(table.as_bytes());
    let bytes = update.finish(xref);
    assert!(Lazy::open(&bytes, bytes.len() as u64, WALK).is_err_and(|why| why.contains("subsections")));
}

#[test]
fn an_offset_past_any_file_is_trouble_not_an_overflow() {
    let (mut bytes, _) = streamed("junk\n", &[(6, ONE), (7, TWO)], &[6, 7]);
    // Object 1, the catalog, right after the header: moved to the largest offset a row can hold.
    let catalog = row(1, "%PDF-1.7\n".len() as u64, 0);
    let at = bytes.windows(catalog.len()).position(|w| w == catalog).unwrap();
    bytes[at..at + catalog.len()].copy_from_slice(&row(1, u64::MAX, 0));
    assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(why) if why.contains("past any file")));
}

#[test]
fn a_member_missing_from_its_object_stream_is_trouble() {
    // The cross-reference stream puts object 6 in stream 8, whose header lists only 7.
    let (bytes, _) = streamed("", &[(6, ONE), (7, TWO)], &[7]);
    assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(why) if why.contains("isn't in its object stream")));
}

#[test]
fn an_encrypted_file_s_older_cross_reference_streams_still_read() {
    let (bytes, older) = streamed("", &[(6, ONE), (7, TWO)], &[6, 7]);
    let mut update = Builder::after(bytes);
    let newer = update.at();
    update.stream(10, &format!("/Type /XRef /W [1 8 2] /Index [] /Size 11 /Root 1 0 R /Encrypt 99 0 R /Prev {older}"), &[]);
    let bytes = update.finish(newer);
    let reader = Lazy::open(&bytes, bytes.len() as u64, WALK).unwrap();
    assert!(reader.encrypted());
    assert!(reader.fetch((4, 0)).is_some_and(|outlines| outlines.as_dict().is_ok()), "{:?}", reader.trouble());
    assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(why) if why.contains("encrypted")));
}

#[test]
fn a_last_member_that_is_a_bare_number_reads() {
    let (bytes, _) = streamed("", &[(6, ONE), (7, "42")], &[6, 7]);
    let reader = Lazy::open(&bytes, bytes.len() as u64, WALK).unwrap();
    assert_eq!(reader.fetch((7, 0)).as_deref(), Some(&Object::Integer(42)));
    assert_eq!(reader.trouble(), None);
}

#[test]
fn limits_stop_the_reader_and_say_so() {
    let bytes = classic("", &outlined(), " \n");
    let tiny = Limits { read: BLOCK as u64, objects: 2, ..PRESENCE };
    let reader = Lazy::open(&bytes, bytes.len() as u64, tiny).unwrap();
    assert!(walk::read(&reader, 2).is_empty());
    assert!(reader.trouble().is_some_and(|why| why.contains("more than 2 objects")), "{:?}", reader.trouble());
    // A catalog of more values than the presence check builds in Peep's process: it can't tell, and the child reads.
    let mut objects = outlined();
    objects[0] = format!("<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R /Junk [{}] >>", "0 ".repeat(PRESENCE.values));
    let bytes = classic("", &objects, " \n");
    assert!(matches!(presence(&bytes, bytes.len() as u64), Presence::Unsure(why) if why.contains("more values")));
    assert_eq!(titles(&bytes), (both(), None), "the child's limits hold it");
    let none = Limits { read: 0, ..PRESENCE };
    assert!(Lazy::open(&bytes, bytes.len() as u64, none).is_err_and(|why| why.contains("the read budget")));
}

#[test]
fn syntax_reads_every_kind_of_value() {
    let mut cursor = syntax::Cursor::new(
        b"<< /A#20B (a\\(b\\)\\101\\\n\r\nc) /H <48 6 > /R 12 0 R /N [1 -2 +3 .5 -.25 4. null true false] /D << /x [0 1] >> >> ",
        0,
    );
    let value = cursor.value().unwrap();
    let dict = value.as_dict().unwrap();
    assert_eq!(dict.get(b"A B").unwrap().as_str().unwrap(), b"a(b)A\nc");
    assert_eq!(dict.get(b"H").unwrap().as_str().unwrap(), b"H`");
    assert_eq!(dict.get(b"R").unwrap().as_reference().unwrap(), (12, 0));
    let numbers = dict.get(b"N").unwrap().as_array().unwrap();
    assert_eq!(numbers[..3], [Object::Integer(1), Object::Integer(-2), Object::Integer(3)]);
    assert_eq!(numbers[3..6], [Object::Real(0.5), Object::Real(-0.25), Object::Real(4.0)]);
    assert_eq!(numbers[6..], [Object::Null, Object::Boolean(true), Object::Boolean(false)]);
    let inner = dict.get(b"D").unwrap().as_dict().unwrap();
    assert_eq!(inner.get(b"x").unwrap().as_array().unwrap(), &[Object::Integer(0), Object::Integer(1)]);
    // Cut short, it asks for more; nested past the limit, it refuses.
    assert_eq!(syntax::Cursor::new(b"<< /A (open", 0).value(), Err(syntax::Fail::Short));
    assert_eq!(syntax::Cursor::new(b"[1 2", 0).value(), Err(syntax::Fail::Short));
    let deep = format!("{}{}", "[".repeat(syntax::MAX_NESTING + 1), "]".repeat(syntax::MAX_NESTING + 1));
    assert!(matches!(syntax::Cursor::new(deep.as_bytes(), 0).value(), Err(syntax::Fail::Bad(_))));
    assert!(matches!(syntax::Cursor::new(b"<< 5 6 >>", 0).value(), Err(syntax::Fail::Bad(_))));
    // At the end of a window a bare number may go on; at the end of all the data it is done.
    assert_eq!(syntax::Cursor::new(b"42", 0).value(), Err(syntax::Fail::Short));
    assert_eq!(syntax::Cursor::new(b"42", 0).whole().value(), Ok(Object::Integer(42)));
    assert_eq!(syntax::Cursor::new(b"7 0 R", 0).whole().value(), Ok(Object::Reference((7, 0))));
    assert_eq!(syntax::Cursor::new(b"/N true", 0).whole().value(), Ok(Object::Name(b"N".to_vec())));
}

/// The next number of a small xorshift generator, so the mutations are the same on every run.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// Thousands of mutations of the hand-written files (bytes changed, cut, repeated, and dropped): the presence check
/// and the walk answer every one without a panic, within their limits.
#[test]
fn mutated_files_never_panic() {
    let mut doc = lopdf::Document::with_version("1.7");
    let pages = doc.new_object_id();
    let page = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages });
    doc.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }));
    let item = doc.new_object_id();
    let outlines = doc.add_object(dictionary! { "Type" => "Outlines", "First" => item });
    doc.objects.insert(item, Object::Dictionary(dictionary! { "Title" => Object::string_literal("One"), "Parent" => outlines, "Dest" => vec![page.into(), "Fit".into()] }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages, "Outlines" => outlines });
    doc.trailer.set("Root", catalog);
    let mut modern = Vec::new();
    doc.save_modern(&mut modern).unwrap();
    let mut state = 0x9E37_79B9_7F4A_7C15;
    for base in [classic("", &outlined(), " \n"), modern] {
        for _ in 0..3000 {
            let mut bytes = base.clone();
            for _ in 0..=next(&mut state) % 4 {
                let len = bytes.len().max(1) as u64;
                let at = (next(&mut state) % len) as usize;
                let span = ((next(&mut state) % 64) as usize).min(bytes.len() - at.min(bytes.len()));
                match next(&mut state) % 4 {
                    0 if at < bytes.len() => bytes[at] = next(&mut state) as u8,
                    1 => bytes.truncate(at),
                    2 => {
                        let copy = bytes[at.min(bytes.len())..at.min(bytes.len()) + span].to_vec();
                        bytes.splice(at.min(bytes.len())..at.min(bytes.len()), copy);
                    }
                    _ => {
                        let at = at.min(bytes.len());
                        bytes.drain(at..at + span);
                    }
                }
            }
            let _ = presence(&bytes, bytes.len() as u64);
            if let Ok(reader) = Lazy::open(&bytes, bytes.len() as u64, WALK) {
                let _ = walk::read(&reader, 4);
            }
        }
    }
}
