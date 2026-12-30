//! The frame: a 12-byte header, then `length` bytes of payload.
//!
//! | Bytes | Field |
//! |---|---|
//! | 0..4 | `magic`, `SCIX` |
//! | 4..6 | `version: u16`, the sender's protocol version |
//! | 6 | `kind: u8` (`crate::kind`) |
//! | 7 | `flags: u8` (`crate::flags`) |
//! | 8..12 | `length: u32`, payload bytes |
//!
//! This layout never changes in any version, so builds that disagree on everything else can still say so.
use std::io::{self, Read, Write};

pub const MAGIC: [u8; 4] = *b"SCIX";
pub const HEADER_BYTES: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub version: u16,
    pub kind: u8,
    pub flags: u8,
    pub length: u32,
}

/// Why a frame couldn't be read. The server answers `TooLarge` and `Version` with an error frame and closes; it
/// closes without a word on the others.
#[derive(Debug)]
pub enum FrameError {
    /// The first four bytes weren't `MAGIC`: not this protocol.
    BadMagic,
    /// A version this build doesn't speak; the header is otherwise read.
    Version(Header),
    /// `length` is over the limit the reader passed; the payload was not read.
    TooLarge(Header),
    /// A kind the reader has no limit for; the payload was not read.
    UnknownKind(Header),
    /// The stream ended inside a header or payload.
    Truncated,
    Io(io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadMagic => write!(f, "not an index service frame"),
            Self::Version(h) => write!(
                f,
                "protocol version {} (this build speaks {})",
                h.version,
                crate::VERSION
            ),
            Self::TooLarge(h) => write!(f, "a {}-byte payload is over the limit", h.length),
            Self::UnknownKind(h) => write!(f, "unknown frame kind {}", h.kind),
            Self::Truncated => write!(f, "the connection ended mid-frame"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl Header {
    pub fn new(kind: u8, flags: u8, length: u32) -> Self {
        Self {
            version: crate::VERSION,
            kind,
            flags,
            length,
        }
    }

    pub fn to_bytes(self) -> [u8; HEADER_BYTES] {
        let mut b = [0u8; HEADER_BYTES];
        b[0..4].copy_from_slice(&MAGIC);
        b[4..6].copy_from_slice(&self.version.to_le_bytes());
        b[6] = self.kind;
        b[7] = self.flags;
        b[8..12].copy_from_slice(&self.length.to_le_bytes());
        b
    }

    /// Parse a header. The version is returned as read; `check` judges it.
    pub fn from_bytes(b: &[u8; HEADER_BYTES]) -> Result<Self, FrameError> {
        if b[0..4] != MAGIC {
            return Err(FrameError::BadMagic);
        }
        Ok(Self {
            version: u16::from_le_bytes([b[4], b[5]]),
            kind: b[6],
            flags: b[7],
            length: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        })
    }

    /// The version and the length limit, in that order: a frame from another version is reported as such
    /// whatever its length.
    pub fn check(self, max_length: u32) -> Result<Self, FrameError> {
        if self.version != crate::VERSION {
            return Err(FrameError::Version(self));
        }
        if self.length > max_length {
            return Err(FrameError::TooLarge(self));
        }
        Ok(self)
    }
}

/// Fill `buf` from `r`, or `Truncated` when the stream ends first.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<(), FrameError> {
    r.read_exact(buf).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => FrameError::Truncated,
        _ => FrameError::Io(e),
    })
}

/// Read one frame whose payload may be at most `max_length` bytes. The payload is allocated only after the
/// header has passed `Header::check`.
pub fn read_frame(r: &mut impl Read, max_length: u32) -> Result<(Header, Vec<u8>), FrameError> {
    read_frame_with(r, |_| Some(max_length))
}

/// Read one frame whose payload limit depends on its kind (`message::reply_limit` for a client); a kind with
/// no limit is `UnknownKind`, and its payload isn't read.
pub fn read_frame_with(
    r: &mut impl Read,
    limit: impl Fn(u8) -> Option<u32>,
) -> Result<(Header, Vec<u8>), FrameError> {
    let mut head = [0u8; HEADER_BYTES];
    read_full(r, &mut head)?;
    let header = Header::from_bytes(&head)?;
    let max_length = limit(header.kind).ok_or(FrameError::UnknownKind(header))?;
    let header = header.check(max_length)?;
    let mut payload = vec![0u8; header.length as usize];
    read_full(r, &mut payload)?;
    Ok((header, payload))
}

/// Write a header and its payload as one write (a byte-mode pipe would deliver two writes as one stream anyway,
/// but one call is one overlapped operation for the server's timeout).
pub fn write_frame(w: &mut impl Write, kind: u8, flags: u8, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "payload over 4 GiB"))?;
    let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&Header::new(kind, flags, length).to_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}
