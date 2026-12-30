//! The pipe protocol between the SYSTEM index service (`scout-index.exe`) and its clients (Scout, `scout files`,
//! `ff -m`): one request, one reply, in order, on a connection that may carry many. Little-endian. The spec is
//! `apps/scout/index/docs/plan.md`, stage 3, "The protocol"; this crate is its single implementation, so the
//! service and every client agree byte for byte.
//!
//! `frame` is the 12-byte header and reading or writing whole frames; `message` encodes and decodes the
//! payloads, checking every limit before it allocates; `client` (Windows) connects with a deadline and checks
//! the pipe's owner.
#[cfg(windows)]
pub mod client;
pub mod frame;
pub mod message;
#[cfg(windows)]
pub mod os;

#[cfg(test)]
mod tests;

#[cfg(windows)]
pub use client::{BUSY_RETRY, Client, ClientError, QUERY_DEADLINE, is_trusted_owner};
pub use frame::{
    FrameError, HEADER_BYTES, Header, MAGIC, read_frame, read_frame_with, write_frame,
};
pub use message::{
    ErrorCode, ErrorReply, Kind, MAX_ERROR_BYTES, Order, PagedSearch, Results, ResultsWriter, Role,
    Row, Search, SizeRange, State, Term, decode_status, reply_limit,
};

/// The installed service's pipe. Tests and `scout-index console --pipe` use other names, so they never meet it.
pub const PIPE_NAME: &str = r"\\.\pipe\ScoutIndex";

/// The `Unavailable` message while the first build runs, which clients tell apart from a volume that can't be
/// indexed (Scout's status slot says "Index is building").
pub const BUILDING_MESSAGE: &str = "index is building";

/// The protocol version this build speaks. Bump it for any change to a payload; the header never changes.
pub const VERSION: u16 = 1;

/// Frame kinds (`Header::kind`). Requests are below 128, replies at or above.
pub mod kind {
    pub const SEARCH: u8 = 1;
    pub const STATUS: u8 = 2;
    /// A search that starts after its first `skip` matches (`message::PagedSearch`), answered with `RESULTS`.
    /// Added after version 1 shipped without a version bump: a service that predates it answers `BadRequest`
    /// ("unknown request kind 3"), which a client reads as "this service has no paging".
    pub const SEARCH_FROM: u8 = 3;
    pub const RESULTS: u8 = 129;
    pub const STATUS_REPLY: u8 = 130;
    pub const ERROR: u8 = 255;
}

/// Flag bits per kind (`Header::flags`). Any other bit is `BadRequest`.
pub mod flags {
    /// On a search: first wait, at most `WAIT_CURRENT_LIMIT`, until the follower has applied the journal as it
    /// stood when the request arrived, for a caller that just changed a file.
    pub const WAIT_CURRENT: u8 = 0x1;
    /// On a search: the payload ends with a size range (`message::SizeRange`). Added after version 1 shipped
    /// without a version bump, like `kind::SEARCH_FROM`: a service that predates it answers `BadRequest`
    /// ("unknown search flags"), so only a search with a `size:` word needs a current service.
    pub const SIZE: u8 = 0x2;
    /// On results: matches remain past the rows sent (Scout reports it as truncation).
    pub const MORE: u8 = 0x1;
}

/// The limits, checked before anything is allocated. Requests are small (a few words); 4 KiB leaves room for a
/// pasted path in every term.
pub const MAX_REQUEST_BYTES: u32 = 4 << 10;
/// A results reply: Scout's 10,000-row pool is about 1 MiB (96 bytes a row, `docs/performance.md`), so 8 MiB holds
/// it with long paths to spare. Rows past it are cut and `MORE` set.
pub const MAX_REPLY_BYTES: u32 = 8 << 20;
/// The status reply's JSON.
pub const MAX_STATUS_BYTES: u32 = 64 << 10;
/// Rows a search may ask for: Scout's pool size (`scout::MAX_POOL_SIZE`).
pub const MAX_CAP: u32 = 10_000;
/// Matches a paged search may skip. Entry ids are 32-bit (`store::NONE` is `u32::MAX`), so no volume the index
/// holds has more matches than this.
pub const MAX_SKIP: u64 = u32::MAX as u64;
/// Terms in one search. The index tests path-scoped terms with one bit each in a 32-bit mask
/// (`query::MAX_PATH_TERMS`), so capping all terms at 32 caps those too.
pub const MAX_TERMS: usize = 32;
/// Extensions in one type filter; Scout's largest chip (`code`) has 24.
pub const MAX_EXTENSIONS: usize = 64;
/// Bytes in one term.
pub const MAX_TERM_BYTES: usize = 1 << 10;

/// The longest a search with `WAIT_CURRENT` waits for the follower before answering anyway: the target for a
/// change to become searchable is 0.5 s (plan.md, Decisions).
pub const WAIT_CURRENT_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);
