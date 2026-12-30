//! Intel HEX files (`.hex`, `.ihex`, `.ihx`): each record in the monospace font with its fields colored, under
//! the address range, data size, record count, and checksum status.
//!
//! The file is scanned in a stream, at most `MAX_SCAN_BYTES` of it and for at most the read budget
//! (`style::DETAILS_READ_MS`), and only the first `MAX_RECORD_ROWS` records are kept as rows. A file with any line
//! that isn't an Intel HEX record is not Intel HEX: `open` refuses it and the caller shows it as text.

use crate::{
    Gfx, Kind,
    details::{Colored, Details, Fact, MAX_TEXT_CHARS, Report, Row, Section, cut_note},
    facts, gfx,
    style::{self, rgb},
};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
    time::{Duration, Instant},
};
use windows::core::Result;

/// How much of a file is scanned for the facts. A 16 MB file is some 450,000 records.
pub(crate) const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECORD_ROWS: usize = 20_000;
/// A record is `:`, count, address, type, up to 255 data bytes, and checksum, in hex digits: 11 + 2 * 255 characters.
const MAX_RECORD_CHARS: usize = 11 + 2 * 255;
/// The clock is read once per this many lines (a read of a line costs far less than a clock read).
const CLOCK_CHECK_LINES: u64 = 256;

// A record must reach the card whole, or it is cut and loses its colors.
const _: () = assert!(MAX_RECORD_CHARS <= MAX_TEXT_CHARS);

// Positions in a record's text (Intel HEX specification, "Record format").
const START_CODE_END: usize = 1;
const COUNT_END: usize = 3;
const ADDRESS_END: usize = 7;
const TYPE_END: usize = 9;
/// Characters that are not data: start code, count, address, type, and checksum.
const FRAME_CHARS: usize = 11;

const TYPE_DATA: u8 = 0;
const TYPE_END_OF_FILE: u8 = 1;
const TYPE_EXTENDED_SEGMENT: u8 = 2;
const TYPE_START_SEGMENT: u8 = 3;
const TYPE_EXTENDED_LINEAR: u8 = 4;
const TYPE_START_LINEAR: u8 = 5;
/// An extended address record's value is shifted into the address: segments by 4 bits, linear by 16.
const SEGMENT_SHIFT: u32 = 4;
const LINEAR_SHIFT: u32 = 16;

/// One record, parsed. The checksum may be wrong; `checksum_ok` says.
#[derive(Debug, PartialEq)]
struct Record {
    address: u16,
    kind: u8,
    data: Vec<u8>,
    checksum_ok: bool,
}

fn hex_digit(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// The bytes a record's hex digits spell, or None for an odd length or a character that isn't a digit.
fn unhex(digits: &[u8]) -> Option<Vec<u8>> {
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    digits.as_chunks::<2>().0.iter().map(|pair| Some(hex_digit(pair[0])? << 4 | hex_digit(pair[1])?)).collect()
}

/// A record from one line (without its line ending), or None when the line is not a well-formed record: a missing
/// start code, a non-hex digit, a count that doesn't match the length, an unknown type, or a type whose data
/// has the wrong size.
fn parse_record(line: &[u8]) -> Option<Record> {
    if line.first() != Some(&b':') || line.len() > MAX_RECORD_CHARS {
        return None;
    }
    let bytes = unhex(&line[START_CODE_END..])?;
    let (count, kind) = (usize::from(*bytes.first()?), *bytes.get(3)?);
    if bytes.len() != count + FRAME_CHARS / 2 {
        return None;
    }
    let wanted = match kind {
        TYPE_DATA => None,
        TYPE_END_OF_FILE => Some(0),
        TYPE_EXTENDED_SEGMENT | TYPE_EXTENDED_LINEAR => Some(2),
        TYPE_START_SEGMENT | TYPE_START_LINEAR => Some(4),
        _ => return None,
    };
    if wanted.is_some_and(|size| size != count) {
        return None;
    }
    // Every byte, checksum included, adds up to zero modulo 256.
    let checksum_ok = bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) == 0;
    Some(Record {
        address: u16::from_be_bytes([bytes[1], bytes[2]]),
        kind,
        data: bytes[4..bytes.len() - 1].to_vec(),
        checksum_ok,
    })
}

/// What a scan of the records adds up to.
#[derive(Default, Debug, PartialEq)]
struct Totals {
    records: u64,
    data_bytes: u64,
    bad_checksums: u64,
    /// Lowest and highest address that holds a data byte.
    range: Option<(u64, u64)>,
    /// The address added to each data record's own: set by the extended address records.
    base: u64,
}

impl Totals {
    fn add(&mut self, record: &Record) {
        self.records += 1;
        self.bad_checksums += u64::from(!record.checksum_ok);
        let value = || u64::from(u16::from_be_bytes([record.data[0], record.data[1]]));
        match record.kind {
            TYPE_DATA if !record.data.is_empty() => {
                let first = self.base + u64::from(record.address);
                let last = first + record.data.len() as u64 - 1;
                self.data_bytes += record.data.len() as u64;
                self.range = Some(self.range.map_or((first, last), |(low, high)| (low.min(first), high.max(last))));
            }
            TYPE_EXTENDED_SEGMENT => self.base = value() << SEGMENT_SHIFT,
            TYPE_EXTENDED_LINEAR => self.base = value() << LINEAR_SHIFT,
            _ => {}
        }
    }
}

/// `0x08000000–0x0800FFFF`, with at least four digits (and eight once an address needs more than four).
fn range_text((low, high): (u64, u64)) -> String {
    let width = if high > u64::from(u16::MAX) { 8 } else { 4 };
    format!("0x{low:0width$X}\u{2013}0x{high:0width$X}")
}

fn checksum_text(bad: u64) -> String {
    match bad {
        0 => "All correct".to_owned(),
        1 => "1 bad checksum".to_owned(),
        n => format!("{} bad checksums", facts::group(n)),
    }
}

/// The record's fields in the text viewer's own colors: start code and checksum dim, count, address, type, and data
/// each their own, and a wrong checksum in the variable color so it stands out.
fn color_fields(text: &str) -> Vec<Colored> {
    let Some(record) = parse_record(text.as_bytes()) else { return Vec::new() };
    let data_end = text.len() - 2;
    let checksum = if record.checksum_ok { style::SYNTAX_COMMENT } else { style::SYNTAX_VARIABLE };
    vec![
        (0, START_CODE_END, rgb(style::SYNTAX_COMMENT)),
        (START_CODE_END, COUNT_END, rgb(style::SYNTAX_KEYWORD)),
        (COUNT_END, ADDRESS_END, rgb(style::SYNTAX_FUNCTION)),
        (ADDRESS_END, TYPE_END, rgb(style::SYNTAX_NUMBER)),
        (TYPE_END, data_end, rgb(style::SYNTAX_STRING)),
        (data_end, text.len(), rgb(checksum)),
    ]
}

pub(crate) fn open(gfx: &Gfx, path: &Path) -> Result<Details> {
    let report = report(path).ok_or_else(windows::core::Error::empty)?;
    Details::new(gfx, report)
}

/// The report for `path`, or None when it isn't Intel HEX (or has no records).
fn report(path: &Path) -> Option<Report> {
    report_within(path, Duration::from_millis(style::DETAILS_READ_MS))
}

/// `report`, scanning for at most `budget`. A file that is still being scanned when it runs out is reported as far as
/// it got, with a note; one that has no record by then is not shown as Intel HEX.
fn report_within(path: &Path, budget: Duration) -> Option<Report> {
    let size = std::fs::metadata(path).ok()?.len();
    let mut reader = BufReader::new(File::open(path).ok()?.take(MAX_SCAN_BYTES));
    let deadline = Instant::now() + budget;
    let mut totals = Totals::default();
    let mut rows = Vec::new();
    let mut line = Vec::new();
    let (mut scanned, mut lines_read, mut out_of_time) = (0u64, 0u64, false);
    let larger_than_scan = size > MAX_SCAN_BYTES;
    loop {
        if lines_read > 0 && lines_read % CLOCK_CHECK_LINES == 0 && Instant::now() >= deadline {
            if totals.records == 0 {
                return None;
            }
            out_of_time = true;
            break;
        }
        line.clear();
        // One byte past the longest record tells a long line from one that fits.
        let read = (&mut reader).take(MAX_RECORD_CHARS as u64 + 3).read_until(b'\n', &mut line).ok()?;
        if read == 0 {
            break;
        }
        scanned += read as u64;
        lines_read += 1;
        // The scan cap can fall inside a record: a last line with no end is then half of one, not damage. Only the
        // cap counts: a long line that ends before it is not a record, and is refused below.
        if larger_than_scan && scanned >= MAX_SCAN_BYTES && !line.ends_with(b"\n") {
            break;
        }
        let text = line.trim_ascii();
        if text.is_empty() {
            continue;
        }
        let record = parse_record(text)?;
        totals.add(&record);
        if rows.len() < MAX_RECORD_ROWS {
            // A record is ASCII (it parsed), so this is lossless.
            rows.push(Row::new(String::from_utf8_lossy(text).into_owned()));
        }
    }
    if totals.records == 0 {
        return None;
    }
    let facts = vec![
        Fact::new("Address range", totals.range.map_or_else(|| style::UNKNOWN_VALUE.to_owned(), range_text)),
        Fact::new("Data", format!("{} bytes", facts::group(totals.data_bytes))),
        Fact::new("Records", facts::group(totals.records)),
        Fact::new("Checksums", checksum_text(totals.bad_checksums)),
    ];
    let mut records = Section::new(format!("Records ({})", facts::group(totals.records)), "No records");
    records.coloring = Some(color_fields);
    let cut = larger_than_scan || out_of_time;
    let scan_note = cut.then(|| crate::truncation_note((if out_of_time { scanned } else { MAX_SCAN_BYTES }) as usize));
    records.note = match (cut_note(rows.len(), totals.records as usize, "records"), scan_note) {
        (Some(note), Some(scan)) => Some(format!("{note} \u{00B7} {scan}")),
        (note, scan) => note.or(scan),
    };
    records.rows = rows;
    Some(Report {
        kind: Kind::IntelHex,
        summary: facts::join([Some(format!("{} records", facts::group(totals.records))), Some(gfx::bytes(size))]),
        facts,
        sections: vec![records],
        late: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The specification's own example (a data record) and the records around it.
    const SAMPLE: &str = ":020000040800F2\n:10010000214601360121470136007EFE09D2190140\n:00000001FF\n";

    #[test]
    fn a_data_record_is_parsed_and_its_checksum_checked() {
        let record = parse_record(b":10010000214601360121470136007EFE09D2190140").unwrap();
        assert_eq!(record.address, 0x0100);
        assert_eq!(record.kind, TYPE_DATA);
        assert_eq!(record.data.len(), 16);
        assert_eq!(&record.data[..3], [0x21, 0x46, 0x01]);
        assert!(record.checksum_ok);
        // The same record with its last digit changed is well formed, with a wrong checksum.
        assert!(!parse_record(b":10010000214601360121470136007EFE09D2190141").unwrap().checksum_ok);
        // Lowercase digits are fine.
        assert!(parse_record(b":00000001ff").unwrap().checksum_ok);
    }

    #[test]
    fn malformed_records_are_refused() {
        for line in [
            &b""[..],
            b":",
            b"10010000214601360121470136007EFE09D2190140",
            b":1001000021460136012147013600",
            // A count that disagrees with the length, an odd length, a non-hex digit, an unknown type.
            b":0F010000214601360121470136007EFE09D2190140",
            b":0000000FF",
            b":00000G01FF",
            b":00000006FA",
            // Extended address records with the wrong amount of data, and an end record with some.
            b":0100000400FB",
            b":0100000100FE",
            b":00000005FB",
        ] {
            assert!(parse_record(line).is_none(), "{}", String::from_utf8_lossy(line));
        }
        assert!(parse_record(&[b':'; 2000]).is_none());
        assert!(parse_record(&[0xFF, 0xFE, 0x00]).is_none());
    }

    #[test]
    fn totals_follow_the_extended_address_records() {
        let mut totals = Totals::default();
        for line in SAMPLE.lines() {
            totals.add(&parse_record(line.as_bytes()).unwrap());
        }
        assert_eq!(totals.records, 3);
        assert_eq!(totals.data_bytes, 16);
        assert_eq!(totals.bad_checksums, 0);
        assert_eq!(totals.range, Some((0x0800_0100, 0x0800_010F)));
        assert_eq!(range_text(totals.range.unwrap()), "0x08000100\u{2013}0x0800010F");
        assert_eq!(range_text((0x10, 0xFF)), "0x0010\u{2013}0x00FF");
    }

    #[test]
    fn segment_records_shift_by_four_bits() {
        let mut totals = Totals::default();
        totals.add(&parse_record(b":020000021000EC").unwrap());
        totals.add(&parse_record(b":0100000055AA").unwrap());
        assert_eq!(totals.range, Some((0x10000, 0x10000)));
    }

    #[test]
    fn checksum_wording() {
        assert_eq!(checksum_text(0), "All correct");
        assert_eq!(checksum_text(1), "1 bad checksum");
        assert_eq!(checksum_text(2), "2 bad checksums");
        assert_eq!(checksum_text(1234), "1,234 bad checksums");
    }

    #[test]
    fn fields_are_colored_in_order_and_a_bad_checksum_stands_out() {
        let good = color_fields(":10010000214601360121470136007EFE09D2190140");
        assert_eq!(good.len(), 6);
        assert_eq!((good[0].0, good[0].1), (0, 1));
        assert_eq!((good[4].0, good[4].1), (9, 41));
        assert_eq!((good[5].0, good[5].1), (41, 43));
        let bad = color_fields(":10010000214601360121470136007EFE09D2190141");
        assert_ne!(good[5].2.r, bad[5].2.r);
        assert!(color_fields("not a record").is_empty());
    }

    /// The report for `contents`, under a budget a loaded machine can't exhaust: these tests check what the scan
    /// finds; `a_scan_that_runs_out_of_time_reports_what_it_read_and_says_so` checks the budget.
    fn report_of(contents: &[u8], name: &str) -> Option<Report> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, contents).unwrap();
        let report = report_within(&path, style::UNHURRIED);
        std::fs::remove_file(path).unwrap();
        report
    }

    fn fact<'a>(report: &'a Report, label: &str) -> &'a str {
        report.facts.iter().find(|f| f.label == label).map(|f| f.value.as_str()).unwrap_or_default()
    }

    #[test]
    fn a_file_shows_its_range_size_records_and_checksums() {
        let report = report_of(SAMPLE.as_bytes(), "ok.hex").expect("valid Intel HEX");
        assert_eq!(fact(&report, "Address range"), "0x08000100\u{2013}0x0800010F");
        assert_eq!(fact(&report, "Data"), "16 bytes");
        assert_eq!(fact(&report, "Records"), "3");
        assert_eq!(fact(&report, "Checksums"), "All correct");
        assert_eq!(report.sections[0].rows.len(), 3);
        assert_eq!(report.sections[0].rows[0].name, ":020000040800F2");
        assert!(report.sections[0].note.is_none());
    }

    #[test]
    fn crlf_line_endings_blank_lines_and_padding_are_fine() {
        let report = report_of(b"  :020000040800F2\r\n\r\n:00000001FF  \r\n", "crlf.hex").expect("valid");
        assert_eq!(fact(&report, "Records"), "2");
        assert_eq!(fact(&report, "Address range"), style::UNKNOWN_VALUE);
    }

    #[test]
    fn bad_checksums_are_counted() {
        let report = report_of(b":020000040800F2\n:020000040800F3\n:00000001FE\n", "bad.hex").expect("valid shape");
        assert_eq!(fact(&report, "Checksums"), "2 bad checksums");
    }

    #[test]
    fn files_that_are_not_intel_hex_are_refused() {
        assert!(report_of(b"", "empty.hex").is_none());
        assert!(report_of(b"\n\n", "blank.hex").is_none());
        assert!(report_of(b"hello world\n", "text.hex").is_none());
        // One bad line among good ones is enough.
        assert!(report_of(b":020000040800F2\nnot a record\n:00000001FF\n", "mixed.hex").is_none());
        assert!(report_of(&[0u8; 100], "nul.hex").is_none());
        assert!(report_of(&[b':'; 10_000], "colons.hex").is_none());
    }

    #[test]
    fn rows_stop_at_the_cap_but_the_count_does_not() {
        let count = MAX_RECORD_ROWS + 25;
        let report = report_of(":00000001FF\n".repeat(count).as_bytes(), "many.hex").expect("valid");
        assert_eq!(report.sections[0].rows.len(), MAX_RECORD_ROWS);
        assert_eq!(fact(&report, "Records"), facts::group(count as u64));
        assert!(report.sections[0].note.as_deref().unwrap().starts_with("First 20,000 of 20,025 records"));
    }

    #[test]
    fn a_file_over_the_scan_cap_says_so() {
        let line = ":00000001FF\n";
        let contents = line.repeat(MAX_SCAN_BYTES as usize / line.len() + 10);
        let report = report_of(contents.as_bytes(), "huge.hex").expect("the part scanned is valid");
        let note = report.sections[0].note.clone().unwrap();
        assert!(note.contains("Only the first 16"), "{note}");
    }

    /// A record from its parts, with the checksum that makes it add up.
    fn record(data: &[u8], address: u16, kind: u8) -> String {
        let mut bytes = vec![data.len() as u8, (address >> 8) as u8, address as u8, kind];
        bytes.extend_from_slice(data);
        let sum = bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte));
        bytes.push(0u8.wrapping_sub(sum));
        format!(":{}", bytes.iter().map(|byte| format!("{byte:02X}")).collect::<String>())
    }

    /// In a file over the scan cap, a line longer than any record used to look like the cap's own cut and ended the
    /// scan quietly, so this file opened as one record instead of as the text it is.
    #[test]
    fn a_long_line_of_text_in_a_large_file_is_not_taken_for_the_scan_cap() {
        let mut contents = String::from(":020000040800F2\n");
        contents.push_str(&"x".repeat(MAX_RECORD_CHARS * 2));
        contents.push('\n');
        contents.push_str(&":00000001FF\n".repeat(MAX_SCAN_BYTES as usize / 12 + 10));
        assert!(contents.len() as u64 > MAX_SCAN_BYTES);
        assert!(report_of(contents.as_bytes(), "longtext.hex").is_none());
    }

    #[test]
    fn the_longest_record_reaches_the_card_whole_and_colored() {
        let longest = record(&[0xAB; 255], 0x1234, TYPE_DATA);
        assert_eq!(longest.len(), MAX_RECORD_CHARS);
        let report = report_of(longest.as_bytes(), "longest.hex").expect("valid");
        let name = &report.sections[0].rows[0].name;
        assert_eq!(name, &longest);
        // What the card does to every row's text must leave it as it is, or its colors are lost.
        assert_eq!(crate::details::clean(name), *name);
        assert_eq!(color_fields(name).len(), 6);
    }

    #[test]
    fn a_scan_that_runs_out_of_time_reports_what_it_read_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow.hex");
        std::fs::write(&path, ":00000001FF\n".repeat(1000)).unwrap();
        // No time at all: the clock is read after 256 lines, so that many are kept.
        let report = report_within(&path, Duration::ZERO).expect("records were read before the clock was");
        assert_eq!(fact(&report, "Records"), CLOCK_CHECK_LINES.to_string());
        assert!(report.sections[0].note.as_deref().is_some_and(|note| note.starts_with("Only the first")));
        // A file that is all blank lines when time runs out has no records to show.
        std::fs::write(&path, "\n".repeat(1000)).unwrap();
        assert!(report_within(&path, Duration::ZERO).is_none());
        std::fs::remove_file(path).unwrap();
    }

    /// A cut at the scan cap can land inside a record: the partial last line must not make the file invalid.
    #[test]
    fn a_record_cut_by_the_scan_cap_is_not_a_reason_to_refuse_the_file() {
        // 44 bytes a line, which doesn't divide the cap, so the cap falls inside a line.
        let line = ":10010000214601360121470136007EFE09D2190140\n";
        let contents = line.repeat(MAX_SCAN_BYTES as usize / line.len() + 10);
        assert_ne!(MAX_SCAN_BYTES as usize % line.len(), 0);
        assert!(report_of(contents.as_bytes(), "cutline.hex").is_some());
    }

    /// The colors are the text viewer's: OneHalfDark's own colors for these scopes.
    #[test]
    fn syntax_colors_match_the_code_theme() {
        use syntect::highlighting::Highlighter;
        use syntect::parsing::Scope;
        let themes = two_face::theme::extra();
        let name = two_face::theme::EmbeddedLazyThemeSet::theme_names()
            .iter()
            .copied()
            .find(|n| n.as_name() == style::CODE_THEME)
            .expect("the code theme exists");
        let theme = themes.get(name).clone();
        let highlighter = Highlighter::new(&theme);
        let color_of = |scope: &str| {
            let color = highlighter.style_for_stack(&[Scope::new(scope).unwrap()]).foreground;
            u32::from(color.r) << 16 | u32::from(color.g) << 8 | u32::from(color.b)
        };
        assert_eq!(style::SYNTAX_COMMENT, color_of("comment.line"), "comment");
        assert_eq!(style::SYNTAX_NUMBER, color_of("constant.numeric"), "number");
        assert_eq!(style::SYNTAX_KEYWORD, color_of("keyword.control"), "keyword");
        assert_eq!(style::SYNTAX_STRING, color_of("string.quoted"), "string");
        assert_eq!(style::SYNTAX_FUNCTION, color_of("entity.name.function"), "function");
        assert_eq!(style::SYNTAX_VARIABLE, color_of("variable.other"), "variable");
    }
}
