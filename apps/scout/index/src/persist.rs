//! The saved index: one volume's store in a file (`%ProgramData%\Scout\<letter>.<generation>.index`,
//! `Generations`), so a restart loads it in well under a second and catches up from the change journal instead of
//! reading `$MFT` again (6 to 8 s and about 430 MiB peak on C:). A loaded store maps its file and reads the
//! base's columns and names from it in place (`base::Column`), so they cost no private memory; a checkpoint
//! (`follow/save.rs`) writes the next generation and swaps it in.
//!
//! A file holds the store as a merge would leave it (no delta, no tombstones, live folder slots only, one name
//! arena with equal neighbouring names stored once), the journal position the store is complete up to
//! (`Store::position`), and what the store was built under. Loading trusts nothing, since queries index the
//! arrays directly and an unchecked file could panic the service. `read` checks, in order: the magic, the format
//! version, the collation version, the exclusions' fingerprint, the volume's GUID path and serial, that the
//! journal still covers the saved position, the file's length against its counts, a CRC-32 over every byte, and
//! that the padding between sections is zero, and then every index in the body (`assemble`). Arrays sized by the
//! header's counts are allocated fallibly, so a count too large for memory is a rejection, not an abort. Any
//! failure is a `Reject`, and the caller deletes the file and tries the next older generation, then rebuilds.
//! The body's checks include each parent's slot being in range and before its children's, so walking up from an
//! entry always ends.
//!
//! Layout (format version 4: version 2, `docs/performance.md`, The proposed layout, plus file sizes in 3 and
//! folder security IDs in 4),
//! little-endian. The header is followed
//! by sections at places computed from its counts (`Layout`), each starting on an 8-byte boundary
//! (`SECTION_ALIGN`, zero padding between), so a mapped file can read every column as a typed slice:
//!
//! | Bytes | Field |
//! |---|---|
//! | 8 | `MAGIC` |
//! | 4 | `FORMAT_VERSION` |
//! | 4 | `collate::COLLATION_VERSION` |
//! | 4 | `Excludes::fingerprint` |
//! | 8 | NTFS volume serial |
//! | 8 | journal ID |
//! | 8 | next USN |
//! | 4 | entries (E) |
//! | 4 | name bytes (N) |
//! | 4 | folder slots (F) |
//! | 4 | extensions in the table (X) |
//! | 4 | bytes of the table's extensions (XB) |
//! | 4 | files of `LARGE_SIZE` bytes or more (L) |
//! | 2 + 2 | byte lengths of the volume name and the volume GUID path, at most `MAX_TEXT` each |
//! | varies | the volume name (`C:`), then the GUID path (`\\?\Volume{...}\`), UTF-8 |
//! | 4 E | each entry's name start, in name order (every entry column is in this order) |
//! | 4 E | each entry's parent slot |
//! | 2 E | each entry's name length |
//! | 2 E | each entry's extension id (`NO_EXTENSION`, a table index plus one, or `OTHER_EXTENSION`) |
//! | 1 E | each entry's flags (`SAVED_FLAGS`) |
//! | 8 E | each entry's last write time (FILETIME ticks, 0 when unknown) |
//! | 4 E | each entry's size in bytes (0 for a folder), or `LARGE_SIZE` for one in the side table |
//! | N | the names; an entry whose name equals the previous entry's shares its bytes (same start and length) |
//! | 4 F | each folder slot's entry |
//! | 4 F | each folder slot's parent slot |
//! | 8 F | each folder slot's file reference |
//! | 4 F | each folder slot's NTFS security ID, 0 when unknown (`Store::folder_security`) |
//! | 4 L | each large file's entry, ascending |
//! | 8 L | each large file's size, in the same order |
//! | X | each table extension's length, at most `MAX_EXTENSION_BYTES` |
//! | XB | the table's extensions: ASCII-lowercased, distinct, in the order of their ids |
//! | 4 | CRC-32 (IEEE, `crc32fast`) of every byte before it, padding included |
//!
//! `folder_children` and `folder_by_record` are rebuilt from these on load, so they can't disagree with them.
//! The extension column is checked against the names and kept in the base, where `Kind::Extensions` reads it.
use crate::{
    arena::NameIndex,
    base::{
        Backing, Base, Column, ColumnSet, Extensions, MAX_EXTENSION_BYTES, MAX_EXTENSIONS,
        NO_EXTENSION, OTHER_EXTENSION, Plain, SAVED_FLAGS, Sizes, extension_key,
    },
    collate::COLLATION_VERSION,
    edit::LiveSlots,
    journal::{self, Gap, JournalInfo, Position},
    mft,
    store::{Garbage, NONE, PackedName, ROOT_RECORD, ROOT_SLOT, Store},
};
use anyhow::{Context, Result, ensure};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    io::{self, Write},
    sync::Arc,
};

mod write;
pub use write::write;

/// The first bytes of every index file.
pub const MAGIC: [u8; 8] = *b"SCOUTIDX";
/// Bump when the layout above, the meaning of an entry's fields or flags, or `Store::order`'s tie-breaks change.
/// A file of another version is rejected (`Reject::Version`), deleted, and rebuilt from `$MFT` once, and the
/// service's log says so (3 added sizes, 4 folder security IDs).
pub const FORMAT_VERSION: u32 = 4;
/// The longest volume name or GUID path a file may hold. A GUID path is 49 bytes; this only bounds a corrupt one.
const MAX_TEXT: usize = 256;
/// Every section after the header starts at a multiple of this: the widest column element (u64).
const SECTION_ALIGN: u64 = 8;
/// Where each field of the header's fixed part starts, in the layout table's order.
mod header_at {
    pub const MAGIC: usize = 0;
    pub const FORMAT: usize = MAGIC + super::MAGIC.len();
    pub const COLLATION: usize = FORMAT + 4;
    pub const EXCLUSIONS: usize = COLLATION + 4;
    pub const SERIAL: usize = EXCLUSIONS + 4;
    pub const JOURNAL_ID: usize = SERIAL + 8;
    pub const NEXT_USN: usize = JOURNAL_ID + 8;
    pub const ENTRIES: usize = NEXT_USN + 8;
    pub const NAME_BYTES: usize = ENTRIES + 4;
    pub const FOLDERS: usize = NAME_BYTES + 4;
    pub const EXTENSIONS: usize = FOLDERS + 4;
    pub const EXTENSION_BYTES: usize = EXTENSIONS + 4;
    pub const LARGE_SIZES: usize = EXTENSION_BYTES + 4;
    pub const VOLUME_LEN: usize = LARGE_SIZES + 4;
    pub const GUID_LEN: usize = VOLUME_LEN + 2;
    /// The fixed part's length (72 bytes).
    pub const END: usize = GUID_LEN + 2;
}
const FIXED_HEADER: usize = header_at::END;
const CHECKSUM_BYTES: u64 = 4;
/// Bytes per write: large enough that a 140 MB file takes about 140 calls, small enough to cost nothing.
const IO_CHUNK: usize = 1 << 20;
/// Which volume a store belongs to. A drive letter can move to another volume, and a reformatted volume keeps its
/// letter, so a saved index is matched by these instead (Everything 1.5's fixes for indexes applied to the wrong
/// volume at a shared letter).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// `\\?\Volume{GUID}\` (`os::volume_guid_path`).
    pub guid_path: String,
    /// The NTFS serial number (`os::NtfsGeometry::serial`), new with each format.
    pub serial: u64,
}

/// What a saved index must match to be loaded.
pub struct Expected<'a> {
    pub identity: &'a Identity,
    /// `Excludes::fingerprint` of the exclusions in force now.
    pub exclusions: u32,
    /// The volume's journal as it is now; None when it has none.
    pub journal: Option<JournalInfo>,
}

/// Why a saved index wasn't loaded. Every case ends the same way: delete the file and rebuild from `$MFT`.
#[derive(Debug)]
pub enum Reject {
    Missing,
    Unreadable(io::Error),
    Magic,
    Version(u32),
    Collation(u32),
    /// Saved under other exclusions, so it holds folders that are excluded now or misses ones that aren't.
    Exclusions,
    /// Saved from another volume, or from this one before it was formatted again.
    Volume,
    /// The journal no longer covers the saved position, or it was replaced.
    Journal(Gap),
    Length {
        expected: u64,
        actual: u64,
    },
    Checksum,
    /// The bytes passed the checksum but break the store's invariants: a bad writer, not a torn file.
    Corrupt(String),
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str("no saved index"),
            Self::Unreadable(e) => write!(f, "the saved index can't be read: {e}"),
            Self::Magic => f.write_str("not an index file (bad magic)"),
            Self::Version(v) => write!(
                f,
                "saved in index format {v} by another build; this one reads {FORMAT_VERSION}, so it rebuilds once"
            ),
            Self::Collation(v) => write!(f, "saved with collation {v}, not {COLLATION_VERSION}"),
            Self::Exclusions => f.write_str("saved under other exclusions"),
            Self::Volume => f.write_str("saved from another volume (GUID or serial differs)"),
            Self::Journal(gap) => write!(
                f,
                "the journal no longer covers the saved position ({gap:?})"
            ),
            Self::Length { expected, actual } => {
                write!(f, "the file is {actual} bytes; its header says {expected}")
            }
            Self::Checksum => f.write_str("checksum mismatch"),
            Self::Corrupt(why) => write!(f, "corrupt index: {why}"),
        }
    }
}

impl std::error::Error for Reject {}

impl From<io::Error> for Reject {
    fn from(e: io::Error) -> Self {
        Self::Unreadable(e)
    }
}

/// Where a section starts in the file and how many bytes it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Section {
    at: u64,
    len: u64,
}

/// Every section's place in a file, computed from the header's counts, so the writer and the loader can't
/// disagree and a file can't put a section anywhere else. Each starts on the first `SECTION_ALIGN` boundary
/// after the one before, except the text, which follows the fixed header directly.
#[derive(Debug)]
struct Layout {
    text: Section,
    name_start: Section,
    parent: Section,
    name_len: Section,
    extension: Section,
    flags: Section,
    modified: Section,
    size: Section,
    names: Section,
    folder_entry: Section,
    folder_parent: Section,
    folder_reference: Section,
    folder_security: Section,
    large_entry: Section,
    large_size: Section,
    extension_lengths: Section,
    extension_bytes: Section,
    /// Where the checksum starts; the file ends `CHECKSUM_BYTES` later.
    checksum: u64,
}

impl Layout {
    fn new(h: &Header) -> Self {
        let (entries, folders) = (h.entries as u64, h.folders as u64);
        let mut at = FIXED_HEADER as u64;
        let mut next = |len: u64| {
            let section = Section { at, len };
            at = (at + len).next_multiple_of(SECTION_ALIGN);
            section
        };
        Self {
            text: next(h.volume_len as u64 + h.guid_len as u64),
            name_start: next(4 * entries),
            parent: next(4 * entries),
            name_len: next(2 * entries),
            extension: next(2 * entries),
            flags: next(entries),
            modified: next(8 * entries),
            size: next(4 * entries),
            names: next(h.name_bytes as u64),
            folder_entry: next(4 * folders),
            folder_parent: next(4 * folders),
            folder_reference: next(8 * folders),
            folder_security: next(4 * folders),
            large_entry: next(4 * h.large_sizes as u64),
            large_size: next(8 * h.large_sizes as u64),
            extension_lengths: next(h.extensions as u64),
            extension_bytes: next(h.extension_bytes as u64),
            checksum: at,
        }
    }

    fn file_len(&self) -> u64 {
        self.checksum + CHECKSUM_BYTES
    }

    /// The byte ranges between sections (and between the last one and the checksum), which must be zero.
    fn padding(&self) -> impl Iterator<Item = (u64, u64)> {
        let sections = [
            self.text,
            self.name_start,
            self.parent,
            self.name_len,
            self.extension,
            self.flags,
            self.modified,
            self.size,
            self.names,
            self.folder_entry,
            self.folder_parent,
            self.folder_reference,
            self.folder_security,
            self.large_entry,
            self.large_size,
            self.extension_lengths,
            self.extension_bytes,
        ];
        let next_starts: Vec<u64> = sections[1..]
            .iter()
            .map(|s| s.at)
            .chain([self.checksum])
            .collect();
        (sections.into_iter().zip(next_starts)).map(|(s, next)| (s.at + s.len, next))
    }
}

/// The header's fixed part, after the magic.
#[derive(Debug, PartialEq, Eq)]
struct Header {
    format: u32,
    collation: u32,
    exclusions: u32,
    serial: u64,
    position: Position,
    entries: u32,
    name_bytes: u32,
    folders: u32,
    extensions: u32,
    extension_bytes: u32,
    large_sizes: u32,
    volume_len: u16,
    guid_len: u16,
}

impl Header {
    fn to_bytes(&self) -> [u8; FIXED_HEADER] {
        let mut b = [0u8; FIXED_HEADER];
        b[header_at::MAGIC..header_at::FORMAT].copy_from_slice(&MAGIC);
        set_u32(&mut b, header_at::FORMAT, self.format);
        set_u32(&mut b, header_at::COLLATION, self.collation);
        set_u32(&mut b, header_at::EXCLUSIONS, self.exclusions);
        set_u64(&mut b, header_at::SERIAL, self.serial);
        set_u64(&mut b, header_at::JOURNAL_ID, self.position.journal_id);
        set_u64(&mut b, header_at::NEXT_USN, self.position.next_usn as u64);
        set_u32(&mut b, header_at::ENTRIES, self.entries);
        set_u32(&mut b, header_at::NAME_BYTES, self.name_bytes);
        set_u32(&mut b, header_at::FOLDERS, self.folders);
        set_u32(&mut b, header_at::EXTENSIONS, self.extensions);
        set_u32(&mut b, header_at::EXTENSION_BYTES, self.extension_bytes);
        set_u32(&mut b, header_at::LARGE_SIZES, self.large_sizes);
        set_u16(&mut b, header_at::VOLUME_LEN, self.volume_len);
        set_u16(&mut b, header_at::GUID_LEN, self.guid_len);
        b
    }

    /// The fields after the magic, which the caller checks first.
    fn from_bytes(b: &[u8; FIXED_HEADER]) -> Self {
        Self {
            format: u32_at(b, header_at::FORMAT),
            collation: u32_at(b, header_at::COLLATION),
            exclusions: u32_at(b, header_at::EXCLUSIONS),
            serial: u64_at(b, header_at::SERIAL),
            position: Position {
                journal_id: u64_at(b, header_at::JOURNAL_ID),
                next_usn: u64_at(b, header_at::NEXT_USN) as i64,
            },
            entries: u32_at(b, header_at::ENTRIES),
            name_bytes: u32_at(b, header_at::NAME_BYTES),
            folders: u32_at(b, header_at::FOLDERS),
            extensions: u32_at(b, header_at::EXTENSIONS),
            extension_bytes: u32_at(b, header_at::EXTENSION_BYTES),
            large_sizes: u32_at(b, header_at::LARGE_SIZES),
            volume_len: u16_at(b, header_at::VOLUME_LEN),
            guid_len: u16_at(b, header_at::GUID_LEN),
        }
    }
}

fn set_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn set_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn set_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    (u32_at(b, at + 4) as u64) << 32 | u32_at(b, at) as u64
}

/// The items of `SIZE` bytes in `bytes`, decoded by `decode`, allocated as `reserve` does: for the parts a
/// loaded store copies out of the file (dates and folder tables), since live changes write them.
fn items<T, const SIZE: usize>(
    bytes: &[u8],
    decode: impl Fn(&[u8; SIZE]) -> T,
) -> Result<Vec<T>, Reject> {
    let (chunks, _) = bytes.as_chunks::<SIZE>();
    let mut items = reserve(chunks.len())?;
    items.extend(chunks.iter().map(decode));
    Ok(items)
}

/// An empty vector with room for `count` items, or a rejection when there isn't the memory. The counts come from
/// the file, and its length bounds them only as far as the disk does (a sparse file can claim terabytes), so a
/// count too large must reject the file rather than abort the service.
fn reserve<T>(count: usize) -> Result<Vec<T>, Reject> {
    let mut items = Vec::new();
    if items.try_reserve_exact(count).is_err() {
        return Err(Reject::Corrupt(format!(
            "{count} items of {} bytes don't fit in memory",
            size_of::<T>()
        )));
    }
    Ok(items)
}

/// Load an index file from its bytes (a mapped file, or a file's bytes in memory), checking everything the module
/// header lists before the store is used. The base's columns and names view `backing` in place (`base::Column`);
/// dates and the folder tables are copied out, since live changes write them.
pub fn read(backing: Arc<dyn Backing>, expected: &Expected) -> Result<Store, Reject> {
    let bytes = backing.bytes();
    let file_len = bytes.len() as u64;
    if file_len < (FIXED_HEADER as u64) + CHECKSUM_BYTES {
        return Err(Reject::Length {
            expected: FIXED_HEADER as u64 + CHECKSUM_BYTES,
            actual: file_len,
        });
    }
    let (header_bytes, _) = bytes
        .split_first_chunk::<FIXED_HEADER>()
        .ok_or(Reject::Magic)?;
    if header_bytes[header_at::MAGIC..header_at::FORMAT] != MAGIC {
        return Err(Reject::Magic);
    }
    let header = Header::from_bytes(header_bytes);
    if header.format != FORMAT_VERSION {
        return Err(Reject::Version(header.format));
    }
    if header.collation != COLLATION_VERSION {
        return Err(Reject::Collation(header.collation));
    }
    if header.exclusions != expected.exclusions {
        return Err(Reject::Exclusions);
    }
    let (serial, position) = (header.serial, header.position);
    let (volume_len, guid_len) = (header.volume_len as usize, header.guid_len as usize);
    if volume_len > MAX_TEXT || guid_len > MAX_TEXT {
        return Err(Reject::Corrupt(
            "the volume name or GUID path is too long".into(),
        ));
    }
    // The extension table's counts have hard limits, checked before anything is allocated from them.
    let extension_room = header.extensions as u64 * MAX_EXTENSION_BYTES as u64;
    if header.extensions as usize > MAX_EXTENSIONS || header.extension_bytes as u64 > extension_room
    {
        return Err(Reject::Corrupt(format!(
            "an extension table of {} extensions in {} bytes",
            header.extensions, header.extension_bytes
        )));
    }
    if header.large_sizes > header.entries {
        return Err(Reject::Corrupt(format!(
            "{} large sizes for {} entries",
            header.large_sizes, header.entries
        )));
    }
    let layout = Layout::new(&header);
    if layout.file_len() != file_len {
        return Err(Reject::Length {
            expected: layout.file_len(),
            actual: file_len,
        });
    }
    // The file is exactly the layout's length, so every section lies inside it.
    let section = |s: Section| &bytes[s.at as usize..][..s.len as usize];
    let text = section(layout.text);
    let guid = &text[volume_len..];
    if serial != expected.identity.serial || guid != expected.identity.guid_path.as_bytes() {
        return Err(Reject::Volume);
    }
    // Checked before the body is read: a stale position is the common reason to rebuild, and costs nothing here.
    if let Some(gap) = journal::check(position, expected.journal) {
        return Err(Reject::Journal(gap));
    }
    // Every byte before the checksum; hashing a mapped file also reads it into the cache once.
    let checksum_at = layout.checksum as usize;
    let stored = u32::from_le_bytes([0, 1, 2, 3].map(|i| bytes[checksum_at + i]));
    if crc32fast::hash(&bytes[..checksum_at]) != stored {
        return Err(Reject::Checksum);
    }
    // Checked after the checksum, so a torn file still reads as a checksum mismatch; a sealed file with nonzero
    // padding had a bad writer.
    if layout
        .padding()
        .any(|(from, to)| bytes[from as usize..to as usize].iter().any(|&b| b != 0))
    {
        return Err(Reject::Corrupt(
            "the padding between sections isn't zero".into(),
        ));
    }
    let Ok(volume) = String::from_utf8(text[..volume_len].to_vec()) else {
        return Err(Reject::Corrupt("the volume name is not UTF-8".into()));
    };

    // The unchanging columns and the names view the file; the layout put them inside it, so a view can't fail.
    let count = header.entries as usize;
    let columns = ColumnSet {
        name_start: view(&backing, layout.name_start, count)?,
        parent: view(&backing, layout.parent, count)?,
        name_len: view(&backing, layout.name_len, count)?,
        extension: view(&backing, layout.extension, count)?,
        flags: view(&backing, layout.flags, count)?,
        modified: items(section(layout.modified), |b: &[u8; 8]| {
            u64::from_le_bytes(*b)
        })?,
        size: Sizes::checked(
            items(section(layout.size), |b: &[u8; 4]| u32::from_le_bytes(*b))?,
            &items(section(layout.large_entry), |b: &[u8; 4]| {
                u32::from_le_bytes(*b)
            })?,
            &items(section(layout.large_size), |b: &[u8; 8]| {
                u64::from_le_bytes(*b)
            })?,
        )
        .map_err(Reject::Corrupt)?,
    };
    let names = view(&backing, layout.names, header.name_bytes as usize)?;
    let u32s = |s: Section| items(section(s), |b: &[u8; 4]| u32::from_le_bytes(*b));
    assemble(Parts {
        volume,
        position,
        columns,
        names,
        extension_lengths: section(layout.extension_lengths),
        extension_bytes: section(layout.extension_bytes),
        folders: u32s(layout.folder_entry)?,
        folder_parent: u32s(layout.folder_parent)?,
        folder_reference: items(section(layout.folder_reference), |b: &[u8; 8]| {
            u64::from_le_bytes(*b)
        })?,
        folder_security: u32s(layout.folder_security)?,
    })
    .map_err(Reject::Corrupt)
}

/// A section's `len` items as a column viewing the file (`base::Column`).
fn view<T: Plain>(backing: &Arc<dyn Backing>, s: Section, len: usize) -> Result<Column<T>, Reject> {
    Column::in_backing(backing, s.at as usize, len)
        .ok_or_else(|| Reject::Corrupt("a section runs past the file".into()))
}

/// A file's arrays, checksummed but not yet checked.
struct Parts<'a> {
    volume: String,
    position: Position,
    columns: ColumnSet,
    names: Column<u8>,
    extension_lengths: &'a [u8],
    extension_bytes: &'a [u8],
    folders: Vec<u32>,
    folder_parent: Vec<u32>,
    folder_reference: Vec<u64>,
    folder_security: Vec<u32>,
}

/// The extension table's entries by id minus one, checked: each at most `MAX_EXTENSION_BYTES`, ASCII-lowercased
/// as `extension_key` makes them, distinct (a query looks one up by its text), and filling the bytes exactly.
fn extension_table<'a>(lengths: &[u8], bytes: &'a [u8]) -> Result<Vec<&'a [u8]>, String> {
    if lengths.len() > MAX_EXTENSIONS {
        return Err(format!("{} extensions in the table", lengths.len()));
    }
    let mut table = Vec::with_capacity(lengths.len());
    let mut seen = HashSet::with_capacity(lengths.len());
    let mut at = 0usize;
    for (i, &len) in lengths.iter().enumerate() {
        let len = len as usize;
        let Some(ext) = bytes
            .get(at..at + len)
            .filter(|_| len <= MAX_EXTENSION_BYTES)
        else {
            return Err(format!(
                "table extension {i} is too long or runs past the table"
            ));
        };
        if ext.iter().any(u8::is_ascii_uppercase) || !seen.insert(ext) {
            return Err(format!(
                "table extension {i} isn't lowercased or repeats one"
            ));
        }
        table.push(ext);
        at += len;
    }
    if at != bytes.len() {
        return Err("the extension table's lengths don't fill its bytes".into());
    }
    Ok(table)
}

/// Check every index the queries and edits will follow, then make the store and check the entries' name order:
/// each entry strictly before the next in `Store::order`. The checksum only proves the bytes are the ones
/// written; the order is the writer's invariant, which queries (base ids are name order) and edits (`find`'s
/// binary search) rely on, so a wrong one would give wrong answers and then duplicate or lose entries.
/// Checking neighbours is one comparison per entry, after the folder checks have made `order`'s parent walks
/// safe; an equal pair would be a duplicate, which NTFS can't hold.
fn assemble(parts: Parts) -> Result<Store, String> {
    let Parts {
        volume,
        position,
        columns,
        names,
        extension_lengths,
        extension_bytes,
        folders,
        folder_parent,
        folder_reference,
        folder_security,
    } = parts;
    if folders.is_empty() {
        return Err("no root folder".into());
    }
    if columns.flags.iter().any(|&f| f as u16 & !SAVED_FLAGS != 0) {
        return Err("an entry has flags a saved index can't hold".into());
    }
    let mut extensions = Extensions::default();
    for ext in extension_table(extension_lengths, extension_bytes)? {
        extensions.push(ext.to_vec());
    }
    let base = Base::from_columns(columns, extensions);
    let count = base.len();
    // Each slot names its own folder entry and a parent slot below itself. The second rule is the store's
    // invariant (`edit.rs`): folder slots only grow, so parents are numbered first. It also means no parent
    // chain can loop, which is what `Builder::finish`'s walk from the root guarantees for a fresh build.
    let mut has_slot = vec![false; count];
    for (slot, (&id, &parent)) in folders.iter().zip(&folder_parent).enumerate() {
        if id as usize >= count {
            return Err(format!("folder slot {slot} names entry {id} of {count}"));
        }
        let entry = base.entry(id as usize);
        if !entry.is_directory() || std::mem::replace(&mut has_slot[id as usize], true) {
            return Err(format!(
                "folder slot {slot} names entry {id}, a file or another slot's folder"
            ));
        }
        let parent_ok = if slot == ROOT_SLOT as usize {
            parent == NONE
        } else {
            (parent as usize) < slot
        };
        if !parent_ok {
            return Err(format!(
                "folder slot {slot} has parent {parent}, not a slot below it: a cycle or a forward reference"
            ));
        }
        if entry.parent != parent {
            return Err(format!(
                "folder slot {slot}'s entry has parent {}, the slot {parent}",
                entry.parent
            ));
        }
    }
    let root = folders[ROOT_SLOT as usize];
    let mut folder_children = vec![0u32; folders.len()];
    let mut directories = 0usize;
    // Names must be packed in entry order, as a merge leaves them: each right after the previous name, or
    // sharing the previous entry's start and length. The arena scan reads a run of entries as one stretch of the
    // arena (`arena.rs`).
    let table = base.extensions.list();
    let mut key = Vec::new();
    let (mut packed_end, mut previous) = (0usize, None::<(u32, u16)>);
    for id in 0..count {
        let e = base.entry(id);
        let start = e.name_start as usize;
        let shares = previous == Some((e.name_start, e.name_len));
        if start != packed_end && !shares {
            return Err(format!(
                "entry {id}'s name starts at {start}, not right after the previous name ({packed_end}) or at its start"
            ));
        }
        packed_end = start + e.name_len as usize;
        previous = Some((e.name_start, e.name_len));
        let Some(name) = names.get(start..start + e.name_len as usize) else {
            return Err(format!(
                "entry {id}'s name runs past the {} name bytes",
                names.len()
            ));
        };
        let Ok(name) = std::str::from_utf8(name) else {
            return Err(format!("entry {id}'s name is not UTF-8"));
        };
        if name.is_ascii() != e.is_ascii() {
            return Err(format!("entry {id}'s ASCII flag is wrong"));
        }
        // The extension id must say what the name does, so a query on the column finds what one on the names
        // would. `OTHER_EXTENSION` sends a query to the name, so it only needs an extension to exist.
        let has_extension = extension_key(&e, name.as_bytes(), &mut key);
        let ext = base.extension[id];
        let agrees = match ext {
            NO_EXTENSION => !has_extension,
            OTHER_EXTENSION => has_extension,
            ext => has_extension && table.get(ext as usize - 1) == Some(&key),
        };
        if !agrees {
            return Err(format!(
                "entry {id}'s extension id {ext} doesn't match its name"
            ));
        }
        if e.is_directory() && base.size.get(id) != 0 {
            return Err(format!("folder entry {id} has a size"));
        }
        directories += usize::from(e.is_directory());
        if e.parent == NONE {
            if id != root as usize {
                return Err(format!("entry {id} has no parent but isn't the root"));
            }
        } else if let Some(count) = folder_children.get_mut(e.parent as usize) {
            *count += 1;
        } else {
            return Err(format!(
                "entry {id}'s parent {} is past the {} folder slots",
                e.parent,
                folders.len()
            ));
        }
    }
    // Every name byte belongs to an entry, so a file has one form and a mapped arena holds nothing else.
    if packed_end != names.len() {
        return Err(format!(
            "the names end at {packed_end} of {} name bytes",
            names.len()
        ));
    }
    if directories != folders.len() {
        return Err(format!(
            "{directories} folder entries for {} folder slots",
            folders.len()
        ));
    }
    let root_entry = base.entry(root as usize);
    let root_name = &names[root_entry.name_start as usize..][..root_entry.name_len as usize];
    if root_name != volume.as_bytes() {
        return Err("the root's name isn't the volume's".into());
    }
    let mut folder_by_record = HashMap::with_capacity(folders.len());
    for (slot, &reference) in folder_reference.iter().enumerate() {
        let record = u32::try_from(mft::record_number(reference))
            .ok()
            .filter(|&r| r != NONE);
        let Some(record) = record else {
            return Err(format!("folder slot {slot}'s record number overflows"));
        };
        if folder_by_record.insert(record, slot as u32).is_some() {
            return Err(format!("two folder slots hold record {record}"));
        }
    }
    // Changes under the volume's root name it by its record; a root under another record would lose them all.
    if folder_by_record.get(&ROOT_RECORD) != Some(&ROOT_SLOT) {
        return Err(format!("the root slot doesn't hold record {ROOT_RECORD}"));
    }
    let mut store = Store {
        volume,
        names,
        added_names: Vec::new(),
        live: count,
        base,
        delta: Vec::new(),
        delta_order: Vec::new(),
        pending: Vec::new(),
        pending_by_name: HashMap::new(),
        settle_sorts: 0,
        folders,
        folder_parent,
        folder_reference,
        folder_security,
        security_changes: 0,
        security_log: Default::default(),
        folder_children,
        folder_by_record,
        garbage: Garbage::default(),
        position: Some(position),
        name_index: NameIndex::default(),
    };
    let base = &store.base;
    if let Some(at) = (1..count)
        .map(|i| i - 1)
        .find(|&i| store.order(&base.entry(i), &base.entry(i + 1)) != Ordering::Less)
    {
        // The paths say which writer or build broke the order; folder parents were checked for cycles above.
        let (a, b) = (at as u32, at as u32 + 1);
        return Err(format!(
            "entries {at} and {} are out of name order (`{}` and `{}`)",
            at + 1,
            store.full_path(a),
            store.full_path(b)
        ));
    }
    store.index_names();
    Ok(store)
}

#[cfg(windows)]
mod file;

#[cfg(windows)]
pub use file::{Generations, Written, flush_existing, load, save, write_file};

#[cfg(test)]
pub(crate) mod tests;
