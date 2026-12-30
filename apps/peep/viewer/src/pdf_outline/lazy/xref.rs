//! The cross-reference data (ISO 32000-1, 7.5.4 to 7.5.8) for the lazy reader (`super`): classic tables and their
//! trailers, cross-reference streams, a hybrid file's `XRefStm`, and where they put each object. `Lazy::open` reads
//! the sections the trailers chain to; `Lazy::place` answers from them, newest first.

use super::syntax::{Cursor, Fail};
use super::{FIRST_WINDOW, Lazy, Trouble, failed, integer};
use lopdf::{Dictionary, Object};

/// The most cross-reference sections followed: one per incremental update, two for a linearized file. Not measured;
/// a file saved incrementally hundreds of times is already far past what writers produce.
pub(super) const MAX_SECTIONS: usize = 256;
/// The most subsections of all the sections together: table headers and stream `Index` pairs. A writer adds one
/// per run of objects an update changes, so real files have a handful per section; not measured, and far above
/// that. It bounds the header parsing, which a table of empty `0 0` headers would otherwise make cost seconds.
const MAX_SUBSECTIONS: usize = 10_000;

/// A classic table's row (7.5.4): a 10-digit offset, a space, a 5-digit generation, a space, `n` or `f`, and a
/// 2-byte end of line, 20 bytes in all. Some writers end rows with a bare line feed, making them 19.
const ROW_OFFSET: std::ops::Range<usize> = 0..10;
const ROW_GENERATION: std::ops::Range<usize> = 11..16;
const ROW_KIND: usize = 17;
const ROW_END: std::ops::Range<usize> = 18..20;
const ROW_LEN: u64 = 20;
const ROW_LEN_BARE_LF: u64 = 19;

/// Where the cross-reference data says an object is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Place {
    Free,
    At(u64),
    InStream { stream: u32, index: u32 },
}

/// One subsection of a classic table: objects `first..first + count`, rows `row` bytes long from `at`.
pub(super) struct Sub {
    first: u32,
    count: u32,
    at: u64,
    row: u64,
}

/// A cross-reference stream's rows.
pub(super) struct XrefRows {
    widths: [usize; 3],
    index: Vec<(u32, u32)>,
    rows: Vec<u8>,
}

pub(super) enum Section {
    /// A classic table, with the cross-reference stream a hybrid file's trailer names (`XRefStm`).
    Table(Vec<Sub>, Option<XrefRows>),
    Stream(XrefRows),
}

/// A table's subsection header (`first count`), or None at its `trailer`.
fn table_header(cursor: &mut Cursor) -> Result<Option<(u64, u64)>, Fail> {
    if cursor.eat_word(b"trailer")? {
        return Ok(None);
    }
    let first = cursor.unsigned()?;
    let count = cursor.unsigned()?;
    cursor.skip_space();
    Ok(Some((first, count)))
}

impl Lazy<'_> {
    /// Counts `more` subsections against `MAX_SUBSECTIONS`.
    fn count_subsections(&self, more: usize) -> Result<(), Trouble> {
        let total = self.subsections.get().saturating_add(more);
        if total > MAX_SUBSECTIONS {
            return Err(format!("cross-reference sections of more than {MAX_SUBSECTIONS} subsections"));
        }
        self.subsections.set(total);
        Ok(())
    }

    /// The cross-reference section at `offset` and its trailer: a table and the `trailer` after it, or a
    /// cross-reference stream, whose dictionary is the trailer.
    pub(super) fn section_at(&self, offset: u64) -> Result<(Section, Dictionary), Trouble> {
        let at = self.at_offset(offset)?;
        let (is_table, after) = self.parse_at(at, "a cross-reference section", |c| c.eat_word(b"xref"))?;
        if !is_table {
            let (rows, trailer) = self.xref_stream_at(at)?;
            return Ok((Section::Stream(rows), trailer));
        }
        let mut subs = Vec::new();
        let mut at = after;
        // The headers parse from one window, read again only when the next header lies outside it or runs past its
        // end, so a run of empty subsections costs one read of the file per window rather than one per header.
        let mut window = (at, self.bytes(at, FIRST_WINDOW)?);
        let trailer = loop {
            let (header, end) = loop {
                if at < window.0 || at - window.0 > window.1.len() as u64 {
                    window = (at, self.bytes(at, FIRST_WINDOW)?);
                }
                let mut cursor = Cursor::new(&window.1, (at - window.0) as usize);
                match table_header(&mut cursor) {
                    Ok(header) => break (header, window.0 + cursor.at as u64),
                    Err(Fail::Short) if window.0 != at => window = (at, self.bytes(at, FIRST_WINDOW)?),
                    Err(fail) => return Err(failed(fail, "a cross-reference table")),
                }
            };
            let Some((first, count)) = header else {
                let (trailer, _) = self.parse_at(end, "a trailer", |c| c.value())?;
                break trailer.as_dict().map_err(|_| "a trailer that isn't a dictionary".to_owned())?.clone();
            };
            self.count_subsections(1)?;
            let (Ok(first), Ok(count)) = (u32::try_from(first), u32::try_from(count)) else {
                return Err("a cross-reference subsection out of range".into());
            };
            let row = self.row_length(end, count)?;
            subs.push(Sub { first, count, at: end, row });
            // At most 2^32 rows of 20 bytes past an offset within the file: no overflow.
            at = end + u64::from(count) * row;
        };
        let hybrid = match integer(&trailer, b"XRefStm").and_then(|offset| u64::try_from(offset).ok()) {
            Some(offset) => Some(self.xref_stream_at(self.at_offset(offset)?)?.0),
            None => None,
        };
        Ok((Section::Table(subs, hybrid), trailer))
    }

    /// The length of a table's rows from the first row at `at` (`ROW_LEN` or `ROW_LEN_BARE_LF`).
    fn row_length(&self, at: u64, count: u32) -> Result<u64, Trouble> {
        if count == 0 {
            return Ok(ROW_LEN);
        }
        let row = self.bytes(at, ROW_LEN as usize + 1)?;
        let digits = |range: std::ops::Range<usize>| row.get(range).is_some_and(|field| field.iter().all(u8::is_ascii_digit));
        match row.get(ROW_END) {
            _ if !digits(ROW_OFFSET) || !digits(ROW_GENERATION) => Err("a cross-reference row that isn't one".into()),
            Some([b' ' | b'\r', b'\n' | b'\r']) => Ok(ROW_LEN),
            Some([b'\n' | b'\r', _]) => Ok(ROW_LEN_BARE_LF),
            _ => Err("a cross-reference row of an odd length".into()),
        }
    }

    /// The cross-reference stream at file offset `at` (7.5.8) and its dictionary, which is also the trailer.
    fn xref_stream_at(&self, at: u64) -> Result<(XrefRows, Dictionary), Trouble> {
        let (_, value, data) = self.object_at(at)?;
        let (Object::Dictionary(dict), Some(data)) = (value, data) else {
            return Err("a cross-reference offset that isn't a table or a stream".into());
        };
        if !dict.has_type(b"XRef") {
            return Err("a cross-reference stream without its type".into());
        }
        // Its entries are direct (7.5.8.2), so its length is here.
        let length = integer(&dict, b"Length").and_then(|length| u64::try_from(length).ok());
        let rows = self.decode(&dict, self.stream_data(data, length)?)?;
        let widths: Vec<usize> = dict
            .get(b"W")
            .ok()
            .and_then(|w| w.as_array().ok())
            .map(|w| w.iter().filter_map(|n| n.as_i64().ok()).filter_map(|n| usize::try_from(n).ok()).collect())
            .unwrap_or_default();
        let [a, b, c] = widths[..] else { return Err("a cross-reference stream without three widths".into()) };
        // A field holds at most a `u64`.
        if a > 8 || b > 8 || c > 8 || a + b + c == 0 {
            return Err("a cross-reference stream with a width out of range".into());
        }
        let size = integer(&dict, b"Size").and_then(|size| u32::try_from(size).ok()).unwrap_or(0);
        let index: Vec<(u32, u32)> = match dict.get(b"Index").ok().and_then(|index| index.as_array().ok()) {
            Some(index) => {
                self.count_subsections(index.len() / 2)?;
                index
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter_map(|[first, count]| {
                        Some((u32::try_from(first.as_i64().ok()?).ok()?, u32::try_from(count.as_i64().ok()?).ok()?))
                    })
                    .collect()
            }
            None => vec![(0, size)],
        };
        Ok((XrefRows { widths: [a, b, c], index, rows }, dict))
    }

    /// Where the cross-reference data puts object `number`: the newest section that lists it decides (7.5.6), and
    /// a hybrid file's stream comes after its table and before the older sections (7.5.8.4). None when no section
    /// lists it.
    pub(super) fn place(&self, number: u32) -> Result<Option<Place>, Trouble> {
        for section in &self.sections {
            let found = match section {
                // A table's own offset wins; its stream may then place an object the table leaves out or marks free.
                Section::Table(subs, hybrid) => match self.table_place(subs, number)? {
                    Some(Place::At(offset)) => Some(Place::At(offset)),
                    table => hybrid.as_ref().and_then(|rows| rows.place(number)).or(table),
                },
                Section::Stream(rows) => rows.place(number),
            };
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn table_place(&self, subs: &[Sub], number: u32) -> Result<Option<Place>, Trouble> {
        let Some(sub) = subs.iter().find(|sub| number >= sub.first && number - sub.first < sub.count) else { return Ok(None) };
        let row = self.bytes(sub.at + u64::from(number - sub.first) * sub.row, ROW_KIND + 1)?;
        let offset = std::str::from_utf8(row.get(ROW_OFFSET).unwrap_or_default()).ok().and_then(|o| o.parse::<u64>().ok());
        match (offset, row.get(ROW_KIND)) {
            (Some(offset), Some(b'n')) => Ok(Some(Place::At(offset))),
            (Some(_), Some(b'f')) => Ok(Some(Place::Free)),
            _ => Err(format!("a cross-reference row for object {number} that isn't one")),
        }
    }
}

impl XrefRows {
    /// Where these rows put object `number` (7.5.8.3): type 0 free, 1 at an offset, 2 in an object stream, and any
    /// other type a null object. None when the rows don't list it.
    fn place(&self, number: u32) -> Option<Place> {
        let row_len: usize = self.widths.iter().sum();
        // At most `MAX_SUBSECTIONS` counts of `u32::MAX` rows of 24 bytes: far inside a 64-bit `usize`.
        let mut row = 0usize;
        for &(first, count) in &self.index {
            if number >= first && number - first < count {
                row += (number - first) as usize;
                let bytes = self.rows.get(row * row_len..(row + 1) * row_len)?;
                let (kind, rest) = bytes.split_at(self.widths[0]);
                let (second, third) = rest.split_at(self.widths[1]);
                let field = |bytes: &[u8]| bytes.iter().fold(0u64, |n, byte| n << 8 | u64::from(*byte));
                // A missing type field means type 1 (Table 17).
                let kind = if self.widths[0] == 0 { 1 } else { field(kind) };
                return Some(match kind {
                    1 => Place::At(field(second)),
                    2 => Place::InStream { stream: u32::try_from(field(second)).ok()?, index: u32::try_from(field(third)).ok()? },
                    _ => Place::Free,
                });
            }
            row += count as usize;
        }
        None
    }
}
