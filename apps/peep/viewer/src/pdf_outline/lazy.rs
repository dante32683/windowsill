//! The lazy reader: reads only the objects asked for, by following the trailer and the cross-reference sections
//! (ISO 32000-1, 7.5.4 to 7.5.8: classic tables, cross-reference streams, hybrid files, and objects inside object
//! streams) instead of building every object of the file as `lopdf` does. A textbook's outline, destinations, and
//! page tree are a few thousand small objects of the millions of bytes in the file.
//!
//! Two callers: Peep's own process asks only whether the catalog has an outline (`presence`, a few kilobytes read
//! on the PDF's load worker, so the Contents button shows with the pages), and the outline child walks the whole
//! outline through it (`walk::read_file`). Neither trusts the file:
//!
//! - Every read is bounded by `Limits`: the bytes read from the file, the bytes decoded from streams, the objects
//!   fetched, and the values parsed. Past a limit the reader stops and says why.
//! - Nothing recurses on file data. Objects parse on an explicit stack (`syntax.rs`); the trailer chain is a loop
//!   that stops at `MAX_SECTIONS` and at the first section seen twice; a reference chain stops at
//!   `walk::DEREF_LIMIT`. The one nested call, an object stream whose `Length` sits in another object stream, goes
//!   one level deep by construction (`Length::MayBeCompressed`).
//! - Streams decode only through `lopdf::Stream`'s bounded decoder, with at most `MAX_FILTERS` of the common
//!   filters. An encrypted file's object streams are never decoded (its cross-reference streams aren't encrypted,
//!   7.6.1, so they are).
//! - Offsets and lengths from the file are added with checks, so no value in it can overflow the arithmetic.
//! - Anything the reader can't follow as written (a cross-reference offset that lands elsewhere, an object cut
//!   short, a limit reached) is `trouble`, and the caller then doesn't trust its answer: the presence check says it
//!   can't tell, and the child falls back to `lopdf`'s whole-file load, which repairs damaged files.

mod syntax;
mod xref;

use super::walk::{Got, Objects};
use lopdf::{Dictionary, Object, ObjectId};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    rc::Rc,
};
use syntax::{Cursor, Fail};
use xref::{MAX_SECTIONS, Place, Section};

/// Bytes of the file at an offset. Files are read with `seek_read` and never mapped, so a program saving the file
/// isn't blocked (`walk::read_file`).
pub(super) trait Bytes {
    /// Fills as much of `buf` as the file holds from `offset` on, and returns how much that was.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;
}

/// A file already in memory: the tests' crafted files.
impl Bytes for Vec<u8> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(self.len());
        let n = buf.len().min(self.len() - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}

impl Bytes for std::fs::File {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::fs::FileExt;
        let mut filled = 0;
        while filled < buf.len() {
            match self.seek_read(&mut buf[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(filled)
    }
}

/// How much one reader may do.
#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    /// Bytes read from the file (whole blocks of `BLOCK`).
    pub read: u64,
    /// Bytes decoded from streams: cross-reference streams and object streams.
    pub decoded: usize,
    /// Objects fetched.
    pub objects: usize,
    /// The longest object read: the window it parses from, in the file or in an object stream's data.
    pub object_bytes: usize,
    /// The most values the reader builds in all objects together (`syntax::MAX_VALUES` at most in any one).
    pub values: usize,
}

/// The presence check's limits, in Peep's own process. A textbook's check reads its tail, a cross-reference stream
/// or a table's few lines, and one or two object streams: well under a megabyte, and a few hundred values
/// (`docs/performance.md`, PDF Contents). The memory a hostile file can make it hold for a moment, all at once:
///
/// - the blocks read, 4 MiB, and one copy of a stream's data from them, 4 MiB;
/// - decoding, 12 MiB: the decoded streams kept and the two layers of the one decoding, together within twice
///   `decoded`, plus the slack of a growing buffer;
/// - parsed objects, about 6 MiB: 16,384 values at about 350 bytes each (a `lopdf::Object` and a dictionary entry,
///   with a vector's spare room), and string bytes, at most one window per object fetched (64 × 64 KiB = 4 MiB).
///
/// About 30 MiB in all, freed when the check ends.
pub(super) const PRESENCE: Limits =
    Limits { read: 4 << 20, decoded: 4 << 20, objects: 64, object_bytes: 64 << 10, values: 1 << 14 };
/// The outline child's limits, far above any real file's walk (a 10,000-page book's page tree and outline are a few
/// hundred thousand values); the child's job bounds the rest (`reader.rs`).
pub(super) const WALK: Limits =
    Limits { read: 256 << 20, decoded: 512 << 20, objects: 1 << 20, object_bytes: 4 << 20, values: 1 << 23 };

/// The file is read in aligned blocks of this size, kept for the reader's life, so the many small reads of a walk
/// (table rows, page dictionaries) cost a block each at most.
const BLOCK: usize = 16 << 10;
/// Where `%PDF-` may start: `lopdf` and other readers allow junk before it, and offsets count from it.
const HEADER_SEARCH: usize = 1024;
/// How much of the end is searched for `startxref`: writers put it in the last few dozen bytes, some with junk after.
const TAIL_SEARCH: usize = 4096;
/// The first window an object is parsed from, doubled up to `Limits::object_bytes` while the object runs past it.
const FIRST_WINDOW: usize = 4096;
/// The longest stream's data read: a cross-reference or object stream, still compressed. A file of a million objects
/// has a cross-reference stream of about 7 MiB decoded; this is far above that, and `Limits::read` applies first.
const MAX_STREAM_BYTES: usize = 64 << 20;
/// The most filters a stream may name, each one of `FILTERS`. Real cross-reference and object streams use one.
const MAX_FILTERS: usize = 2;
const FILTERS: [&[u8]; 4] = [b"FlateDecode", b"LZWDecode", b"ASCIIHexDecode", b"ASCII85Decode"];

/// Why the reader stopped trusting the file, for the log.
type Trouble = String;

/// A decoded object stream: its data, where the objects start, and each object's number and offset.
struct ObjStm {
    data: Vec<u8>,
    first: usize,
    pairs: Vec<(u32, usize)>,
}

/// Where an object stream's `Length` may be looked up: only a top-level one may follow a `Length` into another
/// object stream, so the nesting stops there.
#[derive(Clone, Copy, PartialEq)]
enum Length {
    MayBeCompressed,
    TopLevelOnly,
}

pub(super) struct Lazy<'a> {
    src: &'a dyn Bytes,
    len: u64,
    limits: Limits,
    blocks: RefCell<HashMap<u64, Rc<[u8]>>>,
    read: Cell<u64>,
    decoded: Cell<usize>,
    fetched: Cell<usize>,
    /// Values built, counted against `Limits::values`.
    values: Cell<usize>,
    /// Subsections read, counted against `xref::MAX_SUBSECTIONS`.
    subsections: Cell<usize>,
    /// Where `%PDF-` starts; every offset in the file counts from it.
    base: u64,
    sections: Vec<Section>,
    root: Option<ObjectId>,
    encrypted: bool,
    objects: RefCell<HashMap<ObjectId, Option<Rc<Object>>>>,
    streams: RefCell<HashMap<u32, Rc<ObjStm>>>,
    trouble: RefCell<Option<Trouble>>,
}

/// What the presence check found.
#[derive(Debug, PartialEq)]
pub(crate) enum Presence {
    /// The catalog's outline has a first item.
    Present,
    /// The file has no outline (or one with no items), read as written.
    Absent,
    /// The reader couldn't follow the file as written, and why.
    Unsure(String),
}

/// Whether the PDF in `src`, `len` bytes long, has an outline with a first item, as the walk would find it
/// (`walk::first_item`), within `PRESENCE`. Peep asks `presence_and_cost`, which logs the cost too.
#[cfg(test)]
pub(super) fn presence(src: &dyn Bytes, len: u64) -> Presence {
    presence_and_cost(src, len).0
}

/// `presence`, and what it cost, for the log.
pub(super) fn presence_and_cost(src: &dyn Bytes, len: u64) -> (Presence, String) {
    let lazy = match Lazy::open(src, len, PRESENCE) {
        Ok(lazy) => lazy,
        Err(why) => return (Presence::Unsure(why), String::new()),
    };
    let first = super::walk::first_item(&lazy);
    let found = match lazy.trouble() {
        Some(why) => Presence::Unsure(why),
        None if first.is_some() => Presence::Present,
        None => Presence::Absent,
    };
    (found, lazy.cost())
}

/// The text of a parse failure, for the log.
fn failed(fail: Fail, what: &str) -> Trouble {
    match fail {
        Fail::Short => format!("{what} runs past the file's end or the reader's window"),
        Fail::Bad(why) => format!("{what}: {why}"),
    }
}

fn integer(dict: &Dictionary, key: &[u8]) -> Option<i64> {
    dict.get(key).ok().and_then(|value| value.as_i64().ok())
}

impl<'a> Lazy<'a> {
    /// Opens the PDF in `src`, `len` bytes long: finds its header and `startxref` and reads every cross-reference
    /// section the trailers chain to. An error when any of that isn't where the file says.
    pub fn open(src: &'a dyn Bytes, len: u64, limits: Limits) -> Result<Lazy<'a>, Trouble> {
        let mut lazy = Lazy {
            src,
            len,
            limits,
            blocks: RefCell::default(),
            read: Cell::new(0),
            decoded: Cell::new(0),
            fetched: Cell::new(0),
            values: Cell::new(0),
            subsections: Cell::new(0),
            base: 0,
            sections: Vec::new(),
            root: None,
            encrypted: false,
            objects: RefCell::default(),
            streams: RefCell::default(),
            trouble: RefCell::default(),
        };
        let head = lazy.bytes(0, HEADER_SEARCH)?;
        let Some(base) = head.windows(5).position(|w| w == b"%PDF-") else { return Err("no %PDF- header".into()) };
        lazy.base = base as u64;
        let tail_start = len.saturating_sub(TAIL_SEARCH as u64);
        let mut tail = lazy.bytes(tail_start, TAIL_SEARCH)?;
        // So an offset that ends the file still ends with a delimiter.
        tail.push(b'\n');
        let Some(mark) = tail.windows(9).rposition(|w| w == b"startxref") else {
            return Err("no startxref near the end".into());
        };
        let mut cursor = Cursor::new(&tail, mark + 9);
        let start = cursor.unsigned().map_err(|fail| failed(fail, "the startxref offset"))?;
        let mut next = Some(start);
        let mut seen = HashSet::new();
        while let Some(offset) = next {
            // A `Prev` back to a section already read ends the chain; what was read is the whole of it.
            if !seen.insert(offset) {
                break;
            }
            if lazy.sections.len() >= MAX_SECTIONS {
                return Err(format!("more than {MAX_SECTIONS} cross-reference sections"));
            }
            let (section, trailer) = lazy.section_at(offset)?;
            lazy.sections.push(section);
            lazy.root = lazy.root.or_else(|| trailer.get(b"Root").ok().and_then(|root| root.as_reference().ok()));
            lazy.encrypted |= trailer.get(b"Encrypt").is_ok();
            next = integer(&trailer, b"Prev").and_then(|prev| u64::try_from(prev).ok());
        }
        Ok(lazy)
    }

    /// Whether the file is encrypted: its strings need decrypting, which only `lopdf`'s load does.
    pub fn encrypted(&self) -> bool {
        self.encrypted
    }

    /// What the reader read and decoded, for the log.
    pub fn cost(&self) -> String {
        let kib = |bytes: u64| bytes.div_ceil(1 << 10);
        format!("{} KiB read, {} KiB decoded", kib(self.read.get()), kib(self.decoded.get() as u64))
    }

    /// Why the reader stopped trusting the file, if it did.
    pub fn trouble(&self) -> Option<Trouble> {
        self.trouble.borrow().clone()
    }

    fn note(&self, why: Trouble) {
        self.trouble.borrow_mut().get_or_insert(why);
    }

    /// The file offset `offset` counts to from the header, or trouble when that is past any file.
    fn at_offset(&self, offset: u64) -> Result<u64, Trouble> {
        self.base.checked_add(offset).ok_or_else(|| format!("an offset past any file ({offset})"))
    }

    /// Up to `want` bytes from `offset` (fewer at the file's end), through the block cache. Every block counts
    /// against `Limits::read` once, so a request longer than all of it can't be met and is refused up front, and room
    /// is set aside only for what the budget has left.
    fn bytes(&self, offset: u64, want: usize) -> Result<Vec<u8>, Trouble> {
        let end = offset.saturating_add(want as u64).min(self.len);
        let length = end.saturating_sub(offset);
        if length > self.limits.read {
            return Err(format!("a read of {} KiB, more than the read budget ({} MiB)", length >> 10, self.limits.read >> 20));
        }
        let left = self.limits.read.saturating_sub(self.read.get());
        let mut out = Vec::with_capacity(length.min(left) as usize);
        let mut at = offset;
        while at < end {
            let block_start = at - at % BLOCK as u64;
            let block = self.block(block_start)?;
            let from = (at - block_start) as usize;
            let to = block.len().min((end - block_start) as usize);
            if from >= to {
                return Err("the file is shorter than it was".into());
            }
            out.extend_from_slice(&block[from..to]);
            at = block_start + to as u64;
        }
        Ok(out)
    }

    fn block(&self, start: u64) -> Result<Rc<[u8]>, Trouble> {
        if let Some(block) = self.blocks.borrow().get(&start) {
            return Ok(Rc::clone(block));
        }
        let read = self.read.get() + BLOCK as u64;
        if read > self.limits.read {
            return Err(format!("read more than the read budget ({} MiB)", self.limits.read >> 20));
        }
        self.read.set(read);
        let mut buf = vec![0; BLOCK.min((self.len - start) as usize)];
        let n = self.src.read_at(start, &mut buf).map_err(|error| format!("couldn't read the file ({error})"))?;
        buf.truncate(n);
        let block: Rc<[u8]> = buf.into();
        self.blocks.borrow_mut().insert(start, Rc::clone(&block));
        Ok(block)
    }

    /// A cursor on `bytes` from `at`, building no more values than `Limits::values` has left.
    fn cursor<'b>(&self, bytes: &'b [u8], at: usize) -> Cursor<'b> {
        Cursor::new(bytes, at).limit(self.limits.values.saturating_sub(self.values.get()))
    }

    /// Counts the values `cursor` built against `Limits::values`.
    fn built(&self, cursor: &Cursor) {
        self.values.set(self.values.get() + cursor.built);
    }

    /// Parses with `parse` from file offset `at`, on a window that doubles while the parse runs past it. The result
    /// and the offset where the parse ended.
    fn parse_at<T>(&self, at: u64, what: &str, parse: impl Fn(&mut Cursor) -> syntax::Parsed<T>) -> Result<(T, u64), Trouble> {
        let mut window = FIRST_WINDOW;
        loop {
            let bytes = self.bytes(at, window)?;
            let mut cursor = self.cursor(&bytes, 0);
            match parse(&mut cursor) {
                Ok(found) => {
                    self.built(&cursor);
                    return Ok((found, at + cursor.at as u64));
                }
                Err(Fail::Short) if bytes.len() == window && window < self.limits.object_bytes => window *= 2,
                Err(fail) => return Err(failed(fail, what)),
            }
        }
    }

    /// The indirect object at file offset `at`: its id, its value, and where its stream's data starts if it is one.
    fn object_at(&self, at: u64) -> Result<(ObjectId, Object, Option<u64>), Trouble> {
        let ((id, value, data), _) = self.parse_at(at, "an object", |c| {
            let id = c.object_header()?;
            let value = c.value()?;
            let data = if matches!(value, Object::Dictionary(_)) { c.stream_start()? } else { None };
            Ok((id, value, data))
        })?;
        Ok((id, value, data.map(|data| at + data as u64)))
    }

    /// A stream's data from `start`: `length` bytes, or, without a usable length, up to its `endstream`.
    fn stream_data(&self, start: u64, length: Option<u64>) -> Result<Vec<u8>, Trouble> {
        if let Some(length) = length.filter(|length| *length <= MAX_STREAM_BYTES as u64 && start + length <= self.len) {
            return self.bytes(start, length as usize);
        }
        let mut window = FIRST_WINDOW;
        loop {
            let bytes = self.bytes(start, window)?;
            if let Some(end) = bytes.windows(9).position(|w| w == b"endstream") {
                let data = bytes[..end].strip_suffix(b"\n").unwrap_or(&bytes[..end]);
                return Ok(data.strip_suffix(b"\r").unwrap_or(data).to_vec());
            }
            if bytes.len() < window || window >= MAX_STREAM_BYTES {
                return Err("a stream without a usable length or an endstream".into());
            }
            window *= 2;
        }
    }

    /// A stream's data decoded, within what `limits.decoded` has left.
    fn decode(&self, dict: &Dictionary, raw: Vec<u8>) -> Result<Vec<u8>, Trouble> {
        // `Filter` is one name or an array of names; an array item that isn't a name makes the stream undecodable.
        let filters: Vec<&[u8]> = match dict.get(b"Filter") {
            Err(_) => Vec::new(),
            Ok(Object::Name(name)) => vec![name.as_slice()],
            Ok(Object::Array(items)) => {
                items.iter().map(|item| item.as_name().ok()).collect::<Option<_>>().ok_or("a stream filter that isn't a name")?
            }
            Ok(_) => return Err("a stream filter that isn't a name".into()),
        };
        if filters.len() > MAX_FILTERS || !filters.iter().all(|filter| FILTERS.contains(filter)) {
            return Err("a stream with filters the reader doesn't take".into());
        }
        if matches!(dict.get(b"DecodeParms"), Ok(Object::Reference(_))) {
            return Err("a stream whose decode parameters are elsewhere".into());
        }
        let room = self.limits.decoded.saturating_sub(self.decoded.get());
        let data = lopdf::Stream::new(dict.clone(), raw)
            .get_plain_content_with_limit(room)
            .map_err(|error| format!("a stream that didn't decode ({error})"))?;
        self.decoded.set(self.decoded.get() + data.len());
        Ok(data)
    }

    /// Fetches object `id`, or None when the file has no such object or it is a stream (the walk never needs one).
    fn fetch(&self, id: ObjectId) -> Option<Rc<Object>> {
        if let Some(found) = self.objects.borrow().get(&id) {
            return found.clone();
        }
        let found = match self.load(id) {
            Ok(found) => found.map(Rc::new),
            Err(why) => {
                self.note(why);
                None
            }
        };
        self.objects.borrow_mut().insert(id, found.clone());
        found
    }

    fn load(&self, id: ObjectId) -> Result<Option<Object>, Trouble> {
        // Once something is wrong the answer is thrown away, so stop working on it.
        if self.trouble.borrow().is_some() {
            return Ok(None);
        }
        let fetched = self.fetched.get() + 1;
        if fetched > self.limits.objects {
            return Err(format!("more than {} objects", self.limits.objects));
        }
        self.fetched.set(fetched);
        match self.place(id.0)? {
            // No section lists it, or it is free: the file has no such object, which reads as null (7.3.10), and
            // the walk treats a missing object as one it can't follow.
            None | Some(Place::Free) => Ok(None),
            Some(Place::At(offset)) => {
                let (found, value, data) = self.object_at(self.at_offset(offset)?)?;
                // `lopdf` keys an object by its own header, so one with another generation isn't this one.
                if found.0 != id.0 {
                    return Err(format!("object {} isn't where the cross-reference data says", id.0));
                }
                Ok((found == id && data.is_none()).then_some(value))
            }
            // Objects in object streams have generation 0 (7.5.7).
            Some(Place::InStream { .. }) if id.1 != 0 => Ok(None),
            Some(Place::InStream { stream, index }) => {
                let stream = self.object_stream(stream, Length::MayBeCompressed)?;
                self.member(&stream, id.0, index).map(Some)
            }
        }
    }

    /// The object stream that is object `number`, decoded and cached.
    fn object_stream(&self, number: u32, length: Length) -> Result<Rc<ObjStm>, Trouble> {
        if let Some(stream) = self.streams.borrow().get(&number) {
            return Ok(Rc::clone(stream));
        }
        if self.encrypted {
            return Err("an object stream in an encrypted file".into());
        }
        let Some(Place::At(offset)) = self.place(number)? else {
            return Err(format!("object stream {number} isn't in the file"));
        };
        let (id, value, data) = self.object_at(self.at_offset(offset)?)?;
        let (Object::Dictionary(dict), Some(data), true) = (value, data, id.0 == number) else {
            return Err(format!("object stream {number} isn't a stream where the cross-reference data says"));
        };
        if !dict.has_type(b"ObjStm") {
            return Err(format!("object {number} holds objects but isn't an object stream"));
        }
        let raw = self.stream_data(data, self.length(&dict, length)?)?;
        let data = self.decode(&dict, raw)?;
        let count = integer(&dict, b"N").and_then(|n| usize::try_from(n).ok()).filter(|n| *n <= syntax::MAX_VALUES / 2);
        let first = integer(&dict, b"First").and_then(|f| usize::try_from(f).ok()).filter(|f| *f <= data.len());
        let (Some(count), Some(first)) = (count, first) else {
            return Err(format!("object stream {number} without a usable count or start"));
        };
        let mut cursor = Cursor::new(&data[..first], 0);
        let mut pairs = Vec::with_capacity(count.min(first / 4 + 1));
        for _ in 0..count {
            let (Ok(object), Ok(offset)) = (cursor.unsigned(), cursor.unsigned()) else {
                return Err(format!("object stream {number} with a short header"));
            };
            let (Ok(object), Ok(offset)) = (u32::try_from(object), usize::try_from(offset)) else {
                return Err(format!("object stream {number} with a header out of range"));
            };
            pairs.push((object, offset));
        }
        let stream = Rc::new(ObjStm { data, first, pairs });
        self.streams.borrow_mut().insert(number, Rc::clone(&stream));
        Ok(stream)
    }

    /// A stream's `Length`: direct, or the integer object it refers to. An object stream's may sit in another object
    /// stream only when `length` allows it, which the lookup there doesn't.
    fn length(&self, dict: &Dictionary, length: Length) -> Result<Option<u64>, Trouble> {
        let id = match dict.get(b"Length") {
            Ok(Object::Integer(n)) => return Ok(u64::try_from(*n).ok()),
            Ok(Object::Reference(id)) => *id,
            _ => return Ok(None),
        };
        let value = match self.place(id.0)? {
            Some(Place::At(offset)) => Some(self.object_at(self.at_offset(offset)?)?.1),
            Some(Place::InStream { stream, index }) if length == Length::MayBeCompressed => {
                let stream = self.object_stream(stream, Length::TopLevelOnly)?;
                Some(self.member(&stream, id.0, index)?)
            }
            _ => None,
        };
        Ok(value.and_then(|value| value.as_i64().ok()).and_then(|n| u64::try_from(n).ok()))
    }

    /// Object `number` of object stream `stream`, which the cross-reference data puts at `index` there. Trouble when
    /// the stream's header doesn't list it, since the cross-reference data says it does. It parses from a window of
    /// `Limits::object_bytes` at most, as an object outside a stream does.
    fn member(&self, stream: &ObjStm, number: u32, index: u32) -> Result<Object, Trouble> {
        let at_index = stream.pairs.get(index as usize).filter(|(n, _)| *n == number);
        let Some((_, offset)) = at_index.or_else(|| stream.pairs.iter().find(|(n, _)| *n == number)) else {
            return Err(format!("object {number} isn't in its object stream"));
        };
        let Some(start) = stream.first.checked_add(*offset).filter(|start| *start < stream.data.len()) else {
            return Err(format!("object {number} starts past its object stream's end"));
        };
        let end = start.saturating_add(self.limits.object_bytes).min(stream.data.len());
        let mut cursor = self.cursor(&stream.data[..end], start);
        if end == stream.data.len() {
            cursor = cursor.whole();
        }
        let value = cursor.value().map_err(|fail| failed(fail, &format!("object {number} in an object stream")))?;
        self.built(&cursor);
        Ok(value)
    }
}

impl Objects for Lazy<'_> {
    fn object(&self, id: ObjectId) -> Option<Got<'_>> {
        self.fetch(id).map(Got::Read)
    }

    fn root(&self) -> Option<ObjectId> {
        self.root
    }
}

#[cfg(test)]
mod tests;
