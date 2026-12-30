//! The NTFS change journal in pure code: `USN_RECORD_V2` parsing, the reason bits the follower acts on, grouping
//! of consecutive records, and when a gap in the journal forces a rebuild. Layouts and constants follow
//! Microsoft's `winioctl.h` (`USN_RECORD_V2`, `USN_REASON_*`, `USN_JOURNAL_DATA_V0`) and the
//! `FSCTL_READ_USN_JOURNAL` documentation.
use crate::names;
use anyhow::{Result, bail, ensure};

/// `USN_REASON_*` bits from `winioctl.h`.
pub const REASON_DATA_OVERWRITE: u32 = 0x0000_0001;
pub const REASON_DATA_EXTEND: u32 = 0x0000_0002;
pub const REASON_DATA_TRUNCATION: u32 = 0x0000_0004;
pub const REASON_NAMED_DATA_OVERWRITE: u32 = 0x0000_0010;
pub const REASON_NAMED_DATA_EXTEND: u32 = 0x0000_0020;
pub const REASON_NAMED_DATA_TRUNCATION: u32 = 0x0000_0040;
pub const REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const REASON_EA_CHANGE: u32 = 0x0000_0400;
pub const REASON_SECURITY_CHANGE: u32 = 0x0000_0800;
pub const REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const REASON_INDEXABLE_CHANGE: u32 = 0x0000_4000;
pub const REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const REASON_COMPRESSION_CHANGE: u32 = 0x0002_0000;
pub const REASON_ENCRYPTION_CHANGE: u32 = 0x0004_0000;
pub const REASON_OBJECT_ID_CHANGE: u32 = 0x0008_0000;
pub const REASON_CLOSE: u32 = 0x8000_0000;

/// Reasons that can't change a name, a parent, or the last write time, so a record carrying only these (plus
/// `CLOSE`) is skipped, except a folder's security change: the store keeps folders' security IDs
/// (`Store::folder_security`). Everything else makes the follower re-read the file's record.
pub const REASONS_IGNORED: u32 = REASON_EA_CHANGE
    | REASON_SECURITY_CHANGE
    | REASON_INDEXABLE_CHANGE
    | REASON_COMPRESSION_CHANGE
    | REASON_ENCRYPTION_CHANGE
    | REASON_OBJECT_ID_CHANGE
    | REASON_CLOSE;

/// `FILE_ATTRIBUTE_DIRECTORY`.
pub const ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// `USN_RECORD_V2` field offsets.
const V2_RECORD_LENGTH: usize = 0;
const V2_MAJOR_VERSION: usize = 4;
const V2_FILE_REFERENCE: usize = 8;
const V2_PARENT_REFERENCE: usize = 16;
const V2_USN: usize = 24;
const V2_TIMESTAMP: usize = 32;
const V2_REASON: usize = 40;
const V2_ATTRIBUTES: usize = 52;
const V2_NAME_LENGTH: usize = 56;
const V2_NAME_OFFSET: usize = 58;
/// The fixed part of a `USN_RECORD_V2`, before its name.
const V2_HEADER: usize = 60;
/// `READ_USN_JOURNAL_DATA_V0` always returns version 2 records.
const VERSION_2: u16 = 2;
/// A read's output starts with the USN to pass as the next read's `StartUsn`.
const NEXT_USN_BYTES: usize = 8;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// One change journal record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub usn: i64,
    /// File reference (record number and sequence) of the file or folder that changed.
    pub file: u64,
    /// File reference of the folder that holds `name`.
    pub parent: u64,
    pub reason: u32,
    pub attributes: u32,
    /// When NTFS wrote the record, as FILETIME ticks.
    pub timestamp: u64,
    /// The name this record is about: the new name for `RENAME_NEW_NAME`, the old one for `RENAME_OLD_NAME`.
    pub name: String,
}

impl Change {
    pub fn is_directory(&self) -> bool {
        self.attributes & ATTRIBUTE_DIRECTORY != 0
    }
}

/// The output of one `FSCTL_READ_USN_JOURNAL`: the USN to read from next and the records.
pub fn parse_read(bytes: &[u8]) -> Result<(i64, Vec<Change>)> {
    ensure!(
        bytes.len() >= NEXT_USN_BYTES,
        "journal read returned {} bytes",
        bytes.len()
    );
    let next = u64_at(bytes, 0).unwrap_or_default() as i64;
    let mut changes = Vec::new();
    let mut at = NEXT_USN_BYTES;
    while at < bytes.len() {
        let record = &bytes[at..];
        let Some(length) = u32_at(record, V2_RECORD_LENGTH).map(|l| l as usize) else {
            bail!("truncated journal record at byte {at}");
        };
        ensure!(
            length >= V2_HEADER && length <= record.len(),
            "bad journal record length {length} at byte {at}"
        );
        let record = &record[..length];
        let version = u16_at(record, V2_MAJOR_VERSION).unwrap_or_default();
        ensure!(
            version == VERSION_2,
            "journal record version {version} (only 2 is read)"
        );
        let name_length = u16_at(record, V2_NAME_LENGTH).unwrap_or_default() as usize;
        let name_offset = u16_at(record, V2_NAME_OFFSET).unwrap_or_default() as usize;
        let Some(raw) = record.get(name_offset..name_offset + name_length) else {
            bail!("journal record name runs past its record at byte {at}");
        };
        let units = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c));
        let name = names::from_utf16(units);
        changes.push(Change {
            usn: u64_at(record, V2_USN).unwrap_or_default() as i64,
            file: u64_at(record, V2_FILE_REFERENCE).unwrap_or_default(),
            parent: u64_at(record, V2_PARENT_REFERENCE).unwrap_or_default(),
            reason: u32_at(record, V2_REASON).unwrap_or_default(),
            attributes: u32_at(record, V2_ATTRIBUTES).unwrap_or_default(),
            timestamp: u64_at(record, V2_TIMESTAMP).unwrap_or_default(),
            name,
        });
        at += length;
    }
    Ok((next, changes))
}

/// Consecutive records about one file, applied as one change: the follower re-reads the file once and checks
/// every name the records mentioned. Everything collapses runs the same way (it skips a record whose file and
/// reason match the previous one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub file: u64,
    /// Every reason bit seen in the run.
    pub reason: u32,
    pub attributes: u32,
    /// Each distinct (parent reference, name) the run's records carried, in order.
    pub names: Vec<(u64, String)>,
    /// The newest record's timestamp, for measuring change-to-searchable latency.
    pub timestamp: u64,
}

/// Group consecutive records by file, dropping records whose reasons can't affect the index.
pub fn group(changes: Vec<Change>) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for change in changes {
        let folder_security = change.reason & REASON_SECURITY_CHANGE != 0 && change.is_directory();
        if change.reason & !REASONS_IGNORED == 0 && !folder_security {
            continue;
        }
        let entry = (change.parent, change.name);
        match groups.last_mut() {
            Some(last) if last.file == change.file => {
                last.reason |= change.reason;
                last.attributes = change.attributes;
                last.timestamp = last.timestamp.max(change.timestamp);
                if !last.names.contains(&entry) {
                    last.names.push(entry);
                }
            }
            _ => groups.push(Group {
                file: change.file,
                reason: change.reason,
                attributes: change.attributes,
                names: vec![entry],
                timestamp: change.timestamp,
            }),
        }
    }
    groups
}

/// The journal's state from `FSCTL_QUERY_USN_JOURNAL` (`USN_JOURNAL_DATA_V0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalInfo {
    pub id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    /// `MaximumSize`: the record bytes NTFS keeps at least. It trims `AllocationDelta` bytes from the front
    /// only once the journal grows past this plus that delta (32 MB and 8 MB on C:).
    pub maximum_size: u64,
}

/// Where the follower stands in one journal: the instance it reads and the next USN it hasn't applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub journal_id: u64,
    pub next_usn: i64,
}

/// Why the journal can no longer bring the index up to date, so it must be rebuilt from `$MFT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    /// The journal was deleted, or deleted and re-created: it has a new ID and missed changes in between.
    Replaced,
    /// Records the follower hasn't applied were overwritten (the journal is 32 MB on a laptop).
    Wrapped,
    /// The journal is behind the follower's position: the volume went back in time (a restored snapshot).
    RolledBack,
    /// The volume has no active journal.
    Inactive,
    /// A read at one position failed to parse `PARSE_FAILURES_BEFORE_REBUILD` times in a row, so the follower
    /// can't get past those bytes and rebuilds from the journal's current end instead.
    Unreadable,
    /// A change failed to apply `apply::MAX_APPLY_ATTEMPTS` times, so the store can't be trusted to hold it.
    ApplyFailed,
    /// The follower panicked partway through a pass. A batch may be half applied, so the store can't be
    /// trusted, whatever the journal says.
    Panicked,
}

/// Consecutive unparseable reads at one position before the follower gives up on it and rebuilds. Reads that
/// fail once are usually a torn read or a transient fault; the same bytes failing again and again are not.
pub const PARSE_FAILURES_BEFORE_REBUILD: u32 = 3;

/// Counts parse failures at one journal position, so a bad record can't stall the follower for as long as the
/// journal takes to wrap past it.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParseFailures {
    position: i64,
    count: u32,
}

impl ParseFailures {
    /// Note a failed parse at `position`; true once it has failed `PARSE_FAILURES_BEFORE_REBUILD` times in a
    /// row at that same position.
    pub fn record(&mut self, position: i64) -> bool {
        if self.count > 0 && self.position == position {
            self.count += 1;
        } else {
            *self = Self { position, count: 1 };
        }
        self.count >= PARSE_FAILURES_BEFORE_REBUILD
    }

    /// A read parsed, or the follower moved on.
    pub fn clear(&mut self) {
        self.count = 0;
    }
}

/// Compare the follower's position with the journal; None when reading can continue.
pub fn check(position: Position, journal: Option<JournalInfo>) -> Option<Gap> {
    let Some(journal) = journal else {
        return Some(Gap::Inactive);
    };
    if journal.id != position.journal_id {
        Some(Gap::Replaced)
    } else if position.next_usn < journal.first_usn.max(journal.lowest_valid_usn) {
        Some(Gap::Wrapped)
    } else if position.next_usn > journal.next_usn {
        Some(Gap::RolledBack)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `USN_RECORD_V2` as NTFS writes it, padded to 8 bytes.
    pub fn record_v2(
        file: u64,
        parent: u64,
        usn: i64,
        reason: u32,
        attributes: u32,
        name: &str,
    ) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let length = (V2_HEADER + 2 * units.len()).next_multiple_of(8);
        let mut r = vec![0u8; length];
        r[V2_RECORD_LENGTH..][..4].copy_from_slice(&(length as u32).to_le_bytes());
        r[V2_MAJOR_VERSION..][..2].copy_from_slice(&VERSION_2.to_le_bytes());
        r[V2_FILE_REFERENCE..][..8].copy_from_slice(&file.to_le_bytes());
        r[V2_PARENT_REFERENCE..][..8].copy_from_slice(&parent.to_le_bytes());
        r[V2_USN..][..8].copy_from_slice(&usn.to_le_bytes());
        r[V2_TIMESTAMP..][..8].copy_from_slice(&7u64.to_le_bytes());
        r[V2_REASON..][..4].copy_from_slice(&reason.to_le_bytes());
        r[V2_ATTRIBUTES..][..4].copy_from_slice(&attributes.to_le_bytes());
        r[V2_NAME_LENGTH..][..2].copy_from_slice(&((2 * units.len()) as u16).to_le_bytes());
        r[V2_NAME_OFFSET..][..2].copy_from_slice(&(V2_HEADER as u16).to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            r[V2_HEADER + 2 * i..][..2].copy_from_slice(&u.to_le_bytes());
        }
        r
    }

    #[test]
    fn lone_surrogates_in_a_name_keep_names_distinct() {
        let mut bytes = 4096i64.to_le_bytes().to_vec();
        for (usn, unit) in [(100, 0xD800u16), (160, 0xD801)] {
            let mut record = record_v2(40, 5, usn, REASON_FILE_CREATE, 0x20, "ab");
            record[V2_HEADER + 2..][..2].copy_from_slice(&unit.to_le_bytes());
            bytes.extend(record);
        }
        let (_, changes) = parse_read(&bytes).unwrap();
        assert_ne!(changes[0].name, changes[1].name);
        assert_eq!(names::to_utf16(&changes[1].name), [b'a' as u16, 0xD801]);
    }

    #[test]
    fn parses_a_read_and_groups_runs() {
        let mut bytes = 4096i64.to_le_bytes().to_vec();
        bytes.extend(record_v2(40, 5, 100, REASON_FILE_CREATE, 0x20, "a.txt"));
        bytes.extend(record_v2(
            40,
            5,
            160,
            REASON_FILE_CREATE | REASON_DATA_EXTEND,
            0x20,
            "a.txt",
        ));
        bytes.extend(record_v2(
            41,
            5,
            220,
            REASON_SECURITY_CHANGE | REASON_CLOSE,
            0x10,
            "dir",
        ));
        bytes.extend(record_v2(40, 5, 280, REASON_RENAME_OLD_NAME, 0x20, "a.txt"));
        bytes.extend(record_v2(
            40,
            9,
            340,
            REASON_RENAME_NEW_NAME,
            0x20,
            "Résumé.txt",
        ));
        let (next, changes) = parse_read(&bytes).unwrap();
        assert_eq!(next, 4096);
        assert_eq!(changes.len(), 5);
        assert_eq!(changes[4].name, "Résumé.txt");
        assert_eq!(changes[4].parent, 9);
        assert!(changes[2].is_directory());
        let changes_again = changes.clone();
        let groups = group(changes);
        // The folder's security-only record is kept, for its new security ID (`Store::folder_security`), and
        // splits file 40's records into a run on each side of it.
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[1].file, 41);
        assert_eq!(groups[1].reason, REASON_SECURITY_CHANGE | REASON_CLOSE);
        assert_eq!(groups[0].names, [(5, "a.txt".into())]);
        assert_eq!(groups[0].reason, REASON_FILE_CREATE | REASON_DATA_EXTEND);
        assert_eq!(
            groups[2].names,
            [(5, "a.txt".into()), (9, "Résumé.txt".into())]
        );
        assert_eq!(
            groups[2].reason,
            REASON_RENAME_OLD_NAME | REASON_RENAME_NEW_NAME
        );
        // A file's security-only record is still dropped.
        let mut file_only = changes_again;
        file_only[2].attributes = 0x20;
        assert_eq!(group(file_only).len(), 1);
    }

    #[test]
    fn rejects_malformed_reads() {
        assert!(parse_read(&[0; 4]).is_err());
        let mut bytes = 0i64.to_le_bytes().to_vec();
        let mut r = record_v2(1, 5, 1, REASON_FILE_CREATE, 0, "x");
        r[V2_NAME_LENGTH..][..2].copy_from_slice(&200u16.to_le_bytes());
        bytes.extend(r);
        assert!(parse_read(&bytes).is_err());
    }

    #[test]
    fn gaps() {
        let info = JournalInfo {
            id: 7,
            first_usn: 1000,
            next_usn: 5000,
            lowest_valid_usn: 1000,
            maximum_size: 4000,
        };
        let at = |id, next_usn| Position {
            journal_id: id,
            next_usn,
        };
        assert_eq!(check(at(7, 1000), Some(info)), None);
        assert_eq!(check(at(7, 5000), Some(info)), None);
        assert_eq!(check(at(8, 2000), Some(info)), Some(Gap::Replaced));
        assert_eq!(check(at(7, 999), Some(info)), Some(Gap::Wrapped));
        assert_eq!(check(at(7, 5001), Some(info)), Some(Gap::RolledBack));
        assert_eq!(check(at(7, 2000), None), Some(Gap::Inactive));
    }

    #[test]
    fn repeated_parse_failures_at_one_position_ask_for_a_rebuild() {
        // A record whose version isn't 2 never parses, however often it is read.
        let mut bad = 4096i64.to_le_bytes().to_vec();
        let mut record = record_v2(40, 5, 100, REASON_FILE_CREATE, 0x20, "a.txt");
        record[V2_MAJOR_VERSION..][..2].copy_from_slice(&3u16.to_le_bytes());
        bad.extend(record);
        assert!(parse_read(&bad).is_err());

        let mut failures = ParseFailures::default();
        for _ in 1..PARSE_FAILURES_BEFORE_REBUILD {
            assert!(!failures.record(100));
        }
        assert!(failures.record(100));
        // Still failing at the same place keeps asking; moving on starts the count again.
        assert!(failures.record(100));
        assert!(!failures.record(200));
        // A read that parsed clears the count, so scattered failures never add up.
        for _ in 2..PARSE_FAILURES_BEFORE_REBUILD {
            assert!(!failures.record(200));
        }
        failures.clear();
        for _ in 1..PARSE_FAILURES_BEFORE_REBUILD {
            assert!(!failures.record(100));
        }
        assert!(failures.record(100));
    }
}
