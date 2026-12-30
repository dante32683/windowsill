//! The child's answer on stdout: a few UTF-8 lines, so the parent can check every field before it trusts any.
//!
//! ```text
//! peep-pdf-outline 2
//! file <volume> <index> <length> <last-write FILETIME>     (only when the file was read; `Stamp`)
//! entry <depth> <page> <title>            (one per entry, in document order)
//! end <entry count> <note for the log>
//! ```
//!
//! Titles are one clean line (`walk.rs`, `clean`), so a line never holds a tab or a newline. The parent refuses
//! anything else: a missing header or end, an unknown line, a field out of range (a depth past `MAX_DEPTH`, a page
//! past Windows' count, a title past `MAX_TITLE_CHARS`), a count that doesn't match, more than `MAX_OUTPUT_BYTES`, or
//! bytes after the end.

use super::{Entry, MAX_DEPTH, MAX_ENTRIES, MAX_TITLE_CHARS, Stamp};
use std::io::Write;

const HEADER: &str = "peep-pdf-outline 2";
/// The longest line: an entry's keyword, depth, and page (under 32 bytes) and a title of `MAX_TITLE_CHARS` characters
/// of up to 4 UTF-8 bytes each. A note (`MAX_NOTE_CHARS`, as long as a title) fits it too.
const MAX_LINE_BYTES: usize = 32 + MAX_TITLE_CHARS * 4;
/// The most output the parent reads: `MAX_ENTRIES` entry lines and the header, file, and end lines. A child past it is
/// killed and its answer refused.
pub(super) const MAX_OUTPUT_BYTES: usize = (MAX_ENTRIES + 3) * MAX_LINE_BYTES;

/// What the child found.
#[derive(Debug, PartialEq)]
pub(crate) struct Answer {
    /// The file it read, when it could read it.
    pub stamp: Option<Stamp>,
    pub entries: Vec<Entry>,
    /// Why there are no entries, or how long the read took: one line for Peep's log.
    pub note: String,
}

pub(super) fn write(out: &mut impl Write, answer: &Answer) -> std::io::Result<()> {
    writeln!(out, "{HEADER}")?;
    if let Some(Stamp { volume, index, len, written }) = answer.stamp {
        writeln!(out, "file {volume} {index} {len} {written}")?;
    }
    for Entry { title, depth, page } in &answer.entries {
        writeln!(out, "entry {depth} {page} {title}")?;
    }
    writeln!(out, "end {} {}", answer.entries.len(), one_line(&answer.note, MAX_NOTE_CHARS))
}

/// The longest note, in characters: one log line's worth (a `lopdf` error, or the read's time). The writer cuts its
/// note to it and the parent cuts what it receives, so a child that writes nonsense can't fill Peep's log.
const MAX_NOTE_CHARS: usize = 200;
/// The most characters of a bad field quoted in a refusal, so the log never echoes a whole one.
const MAX_QUOTED_CHARS: usize = 40;

/// `text` as one line (each run of control characters, newlines included, becomes a space) of at most `chars`
/// characters. An error from `lopdf` may hold anything, and so may a field the parent refuses.
fn one_line(text: &str, chars: usize) -> String {
    text.split(char::is_control).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ").chars().take(chars).collect()
}

/// The child's answer for a document Windows says has `page_count` pages, or why it can't be used.
pub(crate) fn parse(output: &[u8], page_count: usize) -> Result<Answer, String> {
    if output.len() > MAX_OUTPUT_BYTES {
        return Err(format!("more than {} KiB of output", MAX_OUTPUT_BYTES >> 10));
    }
    let text = std::str::from_utf8(output).map_err(|_| "output that isn't UTF-8".to_owned())?;
    let Some(body) = text.strip_suffix('\n') else { return Err("output cut off before its last line".into()) };
    let mut lines = body.split('\n');
    if lines.next() != Some(HEADER) {
        return Err("output without the header".into());
    }
    let (mut stamp, mut entries) = (None, Vec::new());
    for line in lines.by_ref() {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "file" if stamp.is_none() && entries.is_empty() => stamp = Some(parse_stamp(rest)?),
            "entry" if entries.len() < MAX_ENTRIES => entries.push(parse_entry(rest, page_count)?),
            "end" => {
                let (count, note) = rest.split_once(' ').unwrap_or((rest, ""));
                if count.parse::<usize>().ok() != Some(entries.len()) {
                    let count = one_line(count, MAX_QUOTED_CHARS);
                    return Err(format!("an end line that counts {count} entries, not {}", entries.len()));
                }
                if lines.next().is_some() {
                    return Err("output past the end line".into());
                }
                return Ok(Answer { stamp, entries, note: one_line(note, MAX_NOTE_CHARS) });
            }
            _ => return Err(format!("an unexpected line ({})", one_line(line, MAX_QUOTED_CHARS))),
        }
    }
    Err("output without the end line".into())
}

fn parse_stamp(rest: &str) -> Result<Stamp, String> {
    let bad = || "a bad file line".to_owned();
    let mut fields = rest.split(' ');
    let mut next = || fields.next().and_then(|field| field.parse::<u64>().ok()).ok_or_else(bad);
    let volume = u32::try_from(next()?).map_err(|_| bad())?;
    let (index, len, written) = (next()?, next()?, next()?);
    if fields.next().is_some() {
        return Err(bad());
    }
    Ok(Stamp { volume, index, len, written })
}

fn parse_entry(rest: &str, page_count: usize) -> Result<Entry, String> {
    let bad = |why: &str| format!("a bad entry ({why})");
    let mut fields = rest.splitn(3, ' ');
    let depth = fields.next().and_then(|d| d.parse::<u8>().ok()).filter(|d| usize::from(*d) < MAX_DEPTH);
    let depth = depth.ok_or_else(|| bad("depth"))?;
    let page = fields.next().and_then(|p| p.parse::<u32>().ok()).filter(|p| (*p as usize) < page_count);
    let page = page.ok_or_else(|| bad("page"))?;
    let title = fields.next().unwrap_or_default();
    if title.is_empty() || title.chars().count() > MAX_TITLE_CHARS || title.chars().any(char::is_control) {
        return Err(bad("title"));
    }
    Ok(Entry { title: title.to_owned(), depth, page })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: &str, depth: u8, page: u32) -> Entry {
        Entry { title: title.into(), depth, page }
    }

    fn written(answer: &Answer) -> Vec<u8> {
        let mut out = Vec::new();
        write(&mut out, answer).unwrap();
        out
    }

    #[test]
    fn an_answer_reads_back_as_written() {
        let answer = Answer {
            stamp: Some(Stamp { volume: 0xDEAD_BEEF, index: 1 << 40, len: 1234, written: 133_000_000_000_000_000 }),
            entries: vec![entry("Chapter 1: The start", 0, 0), entry("Café  au lait", 1, 3)],
            note: "read in 12 ms".into(),
        };
        assert_eq!(parse(&written(&answer), 4), Ok(answer));
        let none = Answer { stamp: None, entries: Vec::new(), note: "couldn't read the PDF (bad\r\nthing)".into() };
        let back = parse(&written(&none), 1).unwrap();
        assert!(back.entries.is_empty() && back.stamp.is_none());
        assert_eq!(back.note, "couldn't read the PDF (bad thing)");
    }

    #[test]
    fn truncated_output_is_refused() {
        let answer = Answer { stamp: None, entries: vec![entry("One", 0, 0), entry("Two", 0, 1)], note: "n".into() };
        let full = written(&answer);
        // Every cut short of the whole answer is refused: a child killed mid-write never shows half an outline.
        for cut in 0..full.len() {
            assert!(parse(&full[..cut], 2).is_err(), "a cut at {cut} was accepted");
        }
        assert!(parse(&full, 2).is_ok());
    }

    #[test]
    fn garbage_and_out_of_range_fields_are_refused() {
        let cases: &[&[u8]] = &[
            b"",
            b"\xff\xfe\x00garbage\n",
            b"hello\nend 0 x\n",
            b"peep-pdf-outline 9\nend 0 x\n",
            b"peep-pdf-outline 2\nentry 0 0 One\nend 2 x\n",
            b"peep-pdf-outline 2\nentry 0 9 Past the last page\nend 1 x\n",
            b"peep-pdf-outline 2\nentry 16 0 Too deep\nend 1 x\n",
            b"peep-pdf-outline 2\nentry 0 0 \nend 1 x\n",
            b"peep-pdf-outline 2\nentry -1 0 Negative\nend 1 x\n",
            b"peep-pdf-outline 2\nentry 0 0 Tab\there\nend 1 x\n",
            b"peep-pdf-outline 2\nsomething else\nend 0 x\n",
            b"peep-pdf-outline 2\nend 0 x\nentry 0 0 Late\n",
            b"peep-pdf-outline 2\nentry 0 0 One\nfile 1 2 3 4\nend 1 x\n",
            b"peep-pdf-outline 2\nfile 1 2 3\nend 0 x\n",
            b"peep-pdf-outline 2\nfile 1 2 3 4 5\nend 0 x\n",
            b"peep-pdf-outline 2\nfile 4294967296 2 3 4\nend 0 x\n",
        ];
        for case in cases {
            assert!(parse(case, 2).is_err(), "accepted {:?}", String::from_utf8_lossy(case));
        }
        let long_title = format!("peep-pdf-outline 2\nentry 0 0 {}\nend 1 x\n", "x".repeat(MAX_TITLE_CHARS + 1));
        assert!(parse(long_title.as_bytes(), 1).is_err());
        let too_many: String = std::iter::once("peep-pdf-outline 2\n".to_owned())
            .chain((0..=MAX_ENTRIES).map(|_| "entry 0 0 Row\n".to_owned()))
            .chain([format!("end {} x\n", MAX_ENTRIES + 1)])
            .collect();
        assert!(parse(too_many.as_bytes(), 1).is_err());
        assert!(parse(&vec![b'x'; MAX_OUTPUT_BYTES + 1], 1).is_err());
    }

    #[test]
    fn a_note_or_refused_field_reaches_the_log_as_one_short_line() {
        let long = "y".repeat(100_000);
        let forged = format!("peep-pdf-outline 2\nend 0 fine\r[forged log line]\u{1b}[2J{long}\n");
        let note = parse(forged.as_bytes(), 1).unwrap().note;
        assert!(!note.contains(char::is_control) && note.chars().count() == MAX_NOTE_CHARS, "{note:?}");
        assert!(note.starts_with("fine [forged log line] [2J"), "{note:?}");
        let bad_count = format!("peep-pdf-outline 2\nend {long}\u{1b} x\n");
        let why = parse(bad_count.as_bytes(), 1).unwrap_err();
        assert!(why.len() < 200 && !why.contains(char::is_control), "{why:?}");
        let bad_line = format!("peep-pdf-outline 2\n\u{1b}{long}\nend 0 x\n");
        let why = parse(bad_line.as_bytes(), 1).unwrap_err();
        assert!(why.len() < 200 && !why.contains(char::is_control), "{why:?}");
    }
}
