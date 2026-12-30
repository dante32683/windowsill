//! The payloads: the search request, the results reply, the error reply, and the status reply (UTF-8 JSON).
//! Every decoder checks each length against the bytes left and the protocol's limits before it allocates, and
//! rejects invalid UTF-8, a NUL, an unknown enum value, an unknown flag, and bytes left over. Decoders return the
//! reason as a `String`, which the server sends back with `ErrorCode::BadRequest`.
use crate::{
    HEADER_BYTES, Header, MAX_CAP, MAX_EXTENSIONS, MAX_REPLY_BYTES, MAX_SKIP, MAX_TERM_BYTES,
    MAX_TERMS, flags, kind,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Everything's name order.
    Name,
    /// Newest modified first.
    RecentFirst,
}

/// What a type filter keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Any,
    Folders,
    Files,
    /// Files whose name ends in `.` plus one of these.
    Extensions(Vec<String>),
}

/// How a term constrains a result: Scout's `search::Role`, one for one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Must appear in the name, or in the full path when it holds a `\`.
    Name,
    /// Must appear somewhere in the full path.
    Path,
    /// Must not appear anywhere in the full path.
    Excluded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub role: Role,
    pub text: String,
}

/// A search request (kind 1). No query language crosses the pipe: the terms are Scout's, already parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Search {
    pub wait_current: bool,
    pub order: Order,
    pub kind: Kind,
    /// At most this many rows, the first in `order`.
    pub cap: u32,
    pub terms: Vec<Term>,
    /// Keep only files of this size (`flags::SIZE`); folders have none.
    pub size: Option<SizeRange>,
}

/// File sizes from `min` to `max` bytes, both included, as Scout's `size:` word gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeRange {
    pub min: u64,
    pub max: u64,
}

/// The index's freshness, on every results reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    /// Loaded from the saved file; the follower hasn't reached the journal's end yet.
    CatchingUp,
    /// A rebuild runs; the answers come from the old store.
    Rebuilding,
    /// The answers may be wrong: the follower stopped, stalled, or keeps failing, or the store misses changes.
    Stale,
}

/// One result: the full path, with the name its last `path.len() - name_start` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Unix seconds; None when the index has no date.
    pub modified: Option<i64>,
    pub directory: bool,
    pub path: String,
    pub name_start: usize,
}

impl Row {
    pub fn name(&self) -> &str {
        &self.path[self.name_start..]
    }
}

/// A results reply (kind 129).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Results {
    /// Matches remain past the rows sent.
    pub more: bool,
    pub state: State,
    pub lag_ms: u32,
    /// Every match, not only the rows sent.
    pub total: u64,
    pub rows: Vec<Row>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    BadRequest = 1,
    /// The server closes the connection after this one.
    TooLarge = 2,
    /// The server closes after this one; the reply carries the versions it accepts.
    UnsupportedVersion = 3,
    /// No store yet (the first build is running) or the volume can't be indexed; the message says which.
    Unavailable = 4,
    /// Every instance this user may hold is taken, or the query slots are; try again shortly.
    Busy = 5,
    /// A query panicked; the server caught it and keeps serving.
    Internal = 6,
}

/// An error reply (kind 255).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorReply {
    pub code: ErrorCode,
    /// The lowest and highest versions the server accepts, with `UnsupportedVersion` only.
    pub versions: Option<(u16, u16)>,
    pub message: String,
}

/// The largest error reply: a code, two versions, and a short message.
pub const MAX_ERROR_BYTES: u32 = 4 << 10;

/// The payload limit for each reply kind, which a client checks on the header before reading the payload.
pub fn reply_limit(reply_kind: u8) -> Option<u32> {
    match reply_kind {
        kind::RESULTS => Some(MAX_REPLY_BYTES),
        kind::STATUS_REPLY => Some(crate::MAX_STATUS_BYTES),
        kind::ERROR => Some(MAX_ERROR_BYTES),
        _ => None,
    }
}

/// Bytes of a row before its path: modified (8), attributes (1), path length (4), name length (2).
pub const ROW_FIXED: usize = 15;
/// `Row` attribute bit: a folder.
const ATTRIBUTE_DIRECTORY: u8 = 0x1;
/// A row's date when the index has none.
const NO_DATE: i64 = -1;

/// Reads little-endian fields from a payload, failing on anything short.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        if n > self.bytes.len() {
            return Err(format!("the payload ends inside {what}"));
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn u8(&mut self, what: &str) -> Result<u8, String> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &str) -> Result<u16, String> {
        let b = self.take(2, what)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, what: &str) -> Result<u32, String> {
        let b = self.take(4, what)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self, what: &str) -> Result<u64, String> {
        let b = self.take(8, what)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap_or_default()))
    }

    /// `n` bytes of UTF-8 with no NUL.
    fn text(&mut self, n: usize, what: &str) -> Result<&'a str, String> {
        let text =
            std::str::from_utf8(self.take(n, what)?).map_err(|_| format!("{what} is not UTF-8"))?;
        if text.contains('\0') {
            return Err(format!("{what} holds a NUL"));
        }
        Ok(text)
    }

    fn finish(self) -> Result<(), String> {
        match self.bytes.len() {
            0 => Ok(()),
            n => Err(format!("{n} bytes left over")),
        }
    }
}

fn order_byte(order: Order) -> u8 {
    match order {
        Order::Name => 0,
        Order::RecentFirst => 1,
    }
}

fn role_byte(role: Role) -> u8 {
    match role {
        Role::Name => 0,
        Role::Path => 1,
        Role::Excluded => 2,
    }
}

impl Search {
    /// The payload and its header flags. Checks the same limits the server does, so a client finds out before
    /// it sends.
    pub fn encode(&self) -> Result<(u8, Vec<u8>), String> {
        if self.cap > MAX_CAP {
            return Err(format!("cap {} is over {MAX_CAP}", self.cap));
        }
        if self.terms.len() > MAX_TERMS {
            return Err(format!("{} terms is over {MAX_TERMS}", self.terms.len()));
        }
        let mut b = vec![order_byte(self.order)];
        let extensions: &[String] = match &self.kind {
            Kind::Any => {
                b.push(0);
                &[]
            }
            Kind::Folders => {
                b.push(1);
                &[]
            }
            Kind::Files => {
                b.push(2);
                &[]
            }
            Kind::Extensions(list) => {
                b.push(3);
                list
            }
        };
        b.extend_from_slice(&self.cap.to_le_bytes());
        if extensions.len() > MAX_EXTENSIONS {
            return Err(format!(
                "{} extensions is over {MAX_EXTENSIONS}",
                extensions.len()
            ));
        }
        b.push(extensions.len() as u8);
        for ext in extensions {
            let len =
                u8::try_from(ext.len()).map_err(|_| format!("extension {ext:?} is too long"))?;
            b.push(len);
            b.extend_from_slice(ext.as_bytes());
        }
        b.push(self.terms.len() as u8);
        for term in &self.terms {
            if term.text.len() > MAX_TERM_BYTES {
                return Err(format!(
                    "a {}-byte term is over {MAX_TERM_BYTES}",
                    term.text.len()
                ));
            }
            if term.text.contains('\0') {
                return Err("a term holds a NUL".into());
            }
            b.push(role_byte(term.role));
            b.extend_from_slice(&(term.text.len() as u16).to_le_bytes());
            b.extend_from_slice(term.text.as_bytes());
        }
        let mut flags = 0;
        if let Some(size) = self.size {
            if size.min > size.max {
                return Err(format!(
                    "a size range from {} down to {}",
                    size.min, size.max
                ));
            }
            b.extend_from_slice(&size.min.to_le_bytes());
            b.extend_from_slice(&size.max.to_le_bytes());
            flags |= flags::SIZE;
        }
        if b.len() > crate::MAX_REQUEST_BYTES as usize {
            return Err(format!(
                "a {}-byte request is over {}",
                b.len(),
                crate::MAX_REQUEST_BYTES
            ));
        }
        if self.wait_current {
            flags |= flags::WAIT_CURRENT;
        }
        Ok((flags, b))
    }

    pub fn decode(header_flags: u8, payload: &[u8]) -> Result<Self, String> {
        if header_flags & !(flags::WAIT_CURRENT | flags::SIZE) != 0 {
            return Err(format!("unknown search flags {header_flags:#x}"));
        }
        let mut r = Reader { bytes: payload };
        let order = match r.u8("the order")? {
            0 => Order::Name,
            1 => Order::RecentFirst,
            n => return Err(format!("unknown order {n}")),
        };
        let kind_byte = r.u8("the kind")?;
        let cap = r.u32("the cap")?;
        if cap > MAX_CAP {
            return Err(format!("cap {cap} is over {MAX_CAP}"));
        }
        let count = r.u8("the extension count")? as usize;
        if count > MAX_EXTENSIONS {
            return Err(format!("{count} extensions is over {MAX_EXTENSIONS}"));
        }
        if count > 0 && kind_byte != 3 {
            return Err("extensions without the extensions kind".into());
        }
        let mut extensions = Vec::with_capacity(count);
        for _ in 0..count {
            let len = r.u8("an extension's length")? as usize;
            extensions.push(r.text(len, "an extension")?.to_owned());
        }
        let kind = match kind_byte {
            0 => Kind::Any,
            1 => Kind::Folders,
            2 => Kind::Files,
            3 => Kind::Extensions(extensions),
            n => return Err(format!("unknown kind {n}")),
        };
        let count = r.u8("the term count")? as usize;
        if count > MAX_TERMS {
            return Err(format!("{count} terms is over {MAX_TERMS}"));
        }
        let mut terms = Vec::with_capacity(count);
        for _ in 0..count {
            let role = match r.u8("a term's role")? {
                0 => Role::Name,
                1 => Role::Path,
                2 => Role::Excluded,
                n => return Err(format!("unknown term role {n}")),
            };
            let len = r.u16("a term's length")? as usize;
            if len > MAX_TERM_BYTES {
                return Err(format!("a {len}-byte term is over {MAX_TERM_BYTES}"));
            }
            terms.push(Term {
                role,
                text: r.text(len, "a term")?.to_owned(),
            });
        }
        let size = if header_flags & flags::SIZE != 0 {
            let size = SizeRange {
                min: r.u64("the smallest size")?,
                max: r.u64("the largest size")?,
            };
            if size.min > size.max {
                return Err(format!(
                    "a size range from {} down to {}",
                    size.min, size.max
                ));
            }
            Some(size)
        } else {
            None
        };
        r.finish()?;
        Ok(Self {
            wait_current: header_flags & flags::WAIT_CURRENT != 0,
            order,
            kind,
            cap,
            terms,
            size,
        })
    }
}

/// A paged search request (kind 3): `search`'s matches in its order, starting after the first `skip`. A client
/// that needs a whole match set (Scout's content search reads every file under a folder) asks for it one
/// `MAX_CAP` page at a time, so the service never holds more than one page of paths and a client that stops
/// asking has cancelled. The index is live, so a file that changes between two pages can shift the rest by one
/// place: a caller may see a path twice or miss one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PagedSearch {
    pub skip: u64,
    pub search: Search,
}

/// Bytes of `PagedSearch::skip` at the start of the payload; the search payload follows.
const SKIP_BYTES: usize = 8;

impl PagedSearch {
    /// The payload (`skip` as 8 little-endian bytes, then the search payload) and its header flags.
    pub fn encode(&self) -> Result<(u8, Vec<u8>), String> {
        if self.skip > MAX_SKIP {
            return Err(format!("skip {} is over {MAX_SKIP}", self.skip));
        }
        let (flags, search) = self.search.encode()?;
        let mut payload = Vec::with_capacity(SKIP_BYTES + search.len());
        payload.extend_from_slice(&self.skip.to_le_bytes());
        payload.extend_from_slice(&search);
        if payload.len() > crate::MAX_REQUEST_BYTES as usize {
            return Err(format!(
                "a {}-byte request is over {}",
                payload.len(),
                crate::MAX_REQUEST_BYTES
            ));
        }
        Ok((flags, payload))
    }

    pub fn decode(header_flags: u8, payload: &[u8]) -> Result<Self, String> {
        let mut r = Reader { bytes: payload };
        let skip = r.u64("the skip")?;
        if skip > MAX_SKIP {
            return Err(format!("skip {skip} is over {MAX_SKIP}"));
        }
        Ok(Self {
            skip,
            search: Search::decode(header_flags, r.bytes)?,
        })
    }
}

fn state_byte(state: State) -> u8 {
    match state {
        State::Ready => 0,
        State::CatchingUp => 1,
        State::Rebuilding => 2,
        State::Stale => 3,
    }
}

/// Builds a whole results frame, header included, in a buffer the server reuses: rows are written in place, the
/// path straight from the index's name slices, and the counts patched in at the end.
pub struct ResultsWriter<'a> {
    frame: &'a mut Vec<u8>,
    rows: u32,
    full: bool,
}

/// Where the patched fields sit in the frame: the payload starts with state (1 byte), lag (4), total (8), and
/// the row count (4), then the rows.
const STATE_AT: usize = HEADER_BYTES;
const TOTAL_AT: usize = HEADER_BYTES + 5;
const ROWS_AT: usize = HEADER_BYTES + 13;

impl<'a> ResultsWriter<'a> {
    pub fn new(frame: &'a mut Vec<u8>, state: State, lag_ms: u32) -> Self {
        frame.clear();
        frame.extend_from_slice(&[0u8; HEADER_BYTES]);
        frame.push(state_byte(state));
        frame.extend_from_slice(&lag_ms.to_le_bytes());
        frame.extend_from_slice(&0u64.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        Self {
            frame,
            rows: 0,
            full: false,
        }
    }

    /// Add a row whose path `write_path` appends; its name is the last `name_len` bytes of that path. Returns
    /// false, adding nothing, when the row would take the payload past `MAX_REPLY_BYTES`: the reply is full,
    /// and `finish` sets `MORE`.
    pub fn row(
        &mut self,
        modified: Option<i64>,
        directory: bool,
        name_len: usize,
        write_path: impl FnOnce(&mut Vec<u8>),
    ) -> bool {
        if self.full {
            return false;
        }
        let start = self.frame.len();
        self.frame
            .extend_from_slice(&modified.unwrap_or(NO_DATE).to_le_bytes());
        self.frame
            .push(if directory { ATTRIBUTE_DIRECTORY } else { 0 });
        self.frame.extend_from_slice(&[0u8; 6]);
        let path_start = self.frame.len();
        write_path(self.frame);
        let path_len = self.frame.len() - path_start;
        if self.frame.len() - HEADER_BYTES > MAX_REPLY_BYTES as usize {
            self.frame.truncate(start);
            self.full = true;
            return false;
        }
        // A name is at most 765 bytes (255 UTF-16 units), so neither clamp changes a real row.
        let name_len = name_len.min(path_len).min(u16::MAX as usize) as u16;
        self.frame[start + 9..start + 13].copy_from_slice(&(path_len as u32).to_le_bytes());
        self.frame[start + 13..start + 15].copy_from_slice(&name_len.to_le_bytes());
        self.rows += 1;
        true
    }

    pub fn rows(&self) -> u32 {
        self.rows
    }

    /// Replace the state given to `new`, for a writer that learns while writing rows that the reply is less
    /// current than it said (the index's visibility checks, `serve/visible.rs`).
    pub fn set_state(&mut self, state: State) {
        self.frame[STATE_AT] = state_byte(state);
    }

    /// Patch in the total and row count and the header; the frame is then ready to write. `total` counts every
    /// match and `skipped` those a paged search left out before the first row, so `MORE` is set exactly when
    /// matches remain after the last row.
    pub fn finish(self, total: u64, skipped: u64) {
        let more = self.full || total > skipped.saturating_add(u64::from(self.rows));
        self.frame[TOTAL_AT..TOTAL_AT + 8].copy_from_slice(&total.to_le_bytes());
        self.frame[ROWS_AT..ROWS_AT + 4].copy_from_slice(&self.rows.to_le_bytes());
        let length = (self.frame.len() - HEADER_BYTES) as u32;
        let header = Header::new(kind::RESULTS, if more { flags::MORE } else { 0 }, length);
        self.frame[..HEADER_BYTES].copy_from_slice(&header.to_bytes());
    }
}

impl Results {
    pub fn decode(header_flags: u8, payload: &[u8]) -> Result<Self, String> {
        if header_flags & !flags::MORE != 0 {
            return Err(format!("unknown results flags {header_flags:#x}"));
        }
        let mut r = Reader { bytes: payload };
        let state = match r.u8("the state")? {
            0 => State::Ready,
            1 => State::CatchingUp,
            2 => State::Rebuilding,
            3 => State::Stale,
            n => return Err(format!("unknown state {n}")),
        };
        let lag_ms = r.u32("the lag")?;
        let total = r.u64("the total")?;
        let count = r.u32("the row count")? as usize;
        // Each row takes at least ROW_FIXED bytes, so a count the payload can't hold is caught before allocating.
        if count > r.bytes.len() / ROW_FIXED {
            return Err(format!("{count} rows can't fit in {} bytes", r.bytes.len()));
        }
        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let modified = r.u64("a row's date")? as i64;
            let attributes = r.u8("a row's attributes")?;
            if attributes & !ATTRIBUTE_DIRECTORY != 0 {
                return Err(format!("unknown row attributes {attributes:#x}"));
            }
            let path_len = r.u32("a row's path length")? as usize;
            let name_len = r.u16("a row's name length")? as usize;
            let path = r.text(path_len, "a row's path")?;
            let name_start = path_len
                .checked_sub(name_len)
                .filter(|&start| path.is_char_boundary(start))
                .ok_or_else(|| "a row's name isn't the end of its path".to_string())?;
            rows.push(Row {
                modified: (modified != NO_DATE).then_some(modified),
                directory: attributes & ATTRIBUTE_DIRECTORY != 0,
                path: path.to_owned(),
                name_start,
            });
        }
        r.finish()?;
        if total < rows.len() as u64 {
            return Err(format!(
                "total {total} is below the {} rows sent",
                rows.len()
            ));
        }
        Ok(Self {
            more: header_flags & flags::MORE != 0,
            state,
            lag_ms,
            total,
            rows,
        })
    }
}

impl ErrorCode {
    fn from_u16(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::BadRequest,
            2 => Self::TooLarge,
            3 => Self::UnsupportedVersion,
            4 => Self::Unavailable,
            5 => Self::Busy,
            6 => Self::Internal,
            _ => return None,
        })
    }

    /// Whether the server closes the connection after sending this.
    pub fn closes(self) -> bool {
        matches!(self, Self::TooLarge | Self::UnsupportedVersion)
    }
}

/// The longest message an error reply carries; longer ones are cut at a character boundary.
const MAX_ERROR_MESSAGE: usize = 1 << 10;

impl ErrorReply {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let versions =
            (code == ErrorCode::UnsupportedVersion).then_some((crate::VERSION, crate::VERSION));
        Self {
            code,
            versions,
            message: message.into(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = (self.code as u16).to_le_bytes().to_vec();
        if let Some((low, high)) = self.versions {
            b.extend_from_slice(&low.to_le_bytes());
            b.extend_from_slice(&high.to_le_bytes());
        }
        let mut end = self.message.len().min(MAX_ERROR_MESSAGE);
        while !self.message.is_char_boundary(end) {
            end -= 1;
        }
        b.extend_from_slice(self.message[..end].replace('\0', " ").as_bytes());
        b
    }

    pub fn decode(header_flags: u8, payload: &[u8]) -> Result<Self, String> {
        if header_flags != 0 {
            return Err(format!("unknown error flags {header_flags:#x}"));
        }
        let mut r = Reader { bytes: payload };
        let raw = r.u16("the error code")?;
        let code = ErrorCode::from_u16(raw).ok_or_else(|| format!("unknown error code {raw}"))?;
        let versions = if code == ErrorCode::UnsupportedVersion {
            Some((r.u16("the lowest version")?, r.u16("the highest version")?))
        } else {
            None
        };
        let message = r.text(r.bytes.len(), "the error message")?.to_owned();
        Ok(Self {
            code,
            versions,
            message,
        })
    }
}

/// The status reply's payload: UTF-8 JSON, for people and scripts.
pub fn decode_status(header_flags: u8, payload: &[u8]) -> Result<String, String> {
    if header_flags != 0 {
        return Err(format!("unknown status flags {header_flags:#x}"));
    }
    String::from_utf8(payload.to_vec()).map_err(|_| "the status is not UTF-8".into())
}
