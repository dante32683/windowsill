//! The in-memory index: every kept name of one volume in name order (`Store::order`), with a parent-folder slot
//! per entry. Full paths are never stored; they are rebuilt by walking parents.
//!
//! Layout per entry: a 20-byte `Entry` plus its UTF-8 name in a shared arena (about 23 bytes on a laptop),
//! plus about 20 bytes per folder for the slot tables and the folder lookup by file reference. No sorted arrays are
//! kept beside them: entries are stored in name order, so a scan yields name-ordered results directly.
//!
//! Live changes (`edit.rs`) keep the sorted base as it is and collect changes beside it: a removed entry is
//! flagged deleted in place, and an added or re-keyed one goes into the delta, a small list kept in the same
//! order and scanned with the base. A merge folds the delta into a new base. Folder slots only ever grow
//! (a moved folder gets fresh slots for its whole subtree), so a parent's slot stays below its children's.
use crate::{
    arena::NameIndex,
    base::{Base, BaseBuilder, Column},
    collate, fold,
    journal::Position,
    mft,
};
use anyhow::{Result, ensure};
use rayon::prelude::*;
use std::{cmp::Ordering, collections::HashMap, ops::Range};

mod build;
pub use build::{BuildStats, Builder};

/// Marks a missing index (no parent, no date, no directory link, a dead folder slot).
pub const NONE: u32 = u32::MAX;
/// NTFS gives the volume's root directory record number 5 (`.`), fixed by the format.
pub const ROOT_RECORD: u32 = 5;
/// The root folder's slot: the build's depth-first walk starts there.
pub const ROOT_SLOT: u32 = 0;
/// NTFS reserves records 0 to 15 for metadata files (`$MFT`, `$Bitmap`, `$Extend`, ...); Everything doesn't
/// list them or what sits under `$Extend`.
pub const FIRST_USER_RECORD: u32 = 16;
/// FILETIME ticks (100 ns since 1601) at the Unix epoch, and per second.
pub const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
pub const FILETIME_TICKS_PER_SECOND: u64 = 10_000_000;

/// `Entry::flags` bits.
pub const FLAG_DIRECTORY: u16 = 0x1;
/// The name is pure ASCII, so matching can fold bytes instead of Unicode.
pub const FLAG_ASCII: u16 = 0x2;
/// Removed by a live change; the entry stays in place until the next merge.
pub const FLAG_DELETED: u16 = 0x4;
/// The name lives in `Store::added_names` (added after the build) rather than `Store::names`.
pub const FLAG_ADDED_NAME: u16 = 0x8;

/// The heap bytes of a `HashMap` with this `capacity()` and pairs of `pair` bytes, by hashbrown's layout: a
/// power-of-two count of buckets, at most 7/8 of them usable, each a pair and one control byte, plus one group
/// of 16 control bytes at the end.
fn map_bytes(capacity: usize, pair: usize) -> usize {
    const CONTROL_GROUP: usize = 16;
    if capacity == 0 {
        return 0;
    }
    let buckets = (capacity * 8).div_ceil(7).next_power_of_two();
    buckets * (pair + 1) + CONTROL_GROUP
}

/// One step of `Store::packed_names`.
pub(crate) struct PackedName {
    pub id: u32,
    /// The name's offset in the packed arena.
    pub start: u64,
    /// Whether the name adds its bytes to the arena; false when it shares the previous entry's.
    pub new: bool,
}

/// What `Kind::Extensions` compares for a file: the bytes after the name's last dot (empty when it ends in one).
/// None for a folder or a name without a dot. Everything's `ext:` skips folders.
pub fn extension<'a>(entry: &Entry, name: &'a [u8]) -> Option<&'a [u8]> {
    if entry.is_directory() {
        return None;
    }
    let dot = name.iter().rposition(|&b| b == b'.')?;
    Some(&name[dot + 1..])
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Entry {
    /// Byte offset of the name in `Store::names`, or in `Store::added_names` with `FLAG_ADDED_NAME`.
    pub name_start: u32,
    /// Folder slot of the parent; NONE for the volume root.
    pub parent: u32,
    /// Last write time as FILETIME ticks, split in two u32 halves so the entry stays 4-byte aligned at 20
    /// bytes; 0 when unknown. Full precision matters: Everything orders newest-first by the exact time, and
    /// files written in one burst differ by microseconds.
    pub modified_low: u32,
    pub modified_high: u32,
    /// A file's size in bytes (`mft::Record::size`), split the same way; 0 for a folder or when unknown.
    pub size_low: u32,
    pub size_high: u32,
    pub name_len: u16,
    pub flags: u16,
}

impl Entry {
    pub fn is_directory(&self) -> bool {
        self.flags & FLAG_DIRECTORY != 0
    }
    pub fn is_ascii(&self) -> bool {
        self.flags & FLAG_ASCII != 0
    }
    pub fn is_deleted(&self) -> bool {
        self.flags & FLAG_DELETED != 0
    }
    pub fn has_added_name(&self) -> bool {
        self.flags & FLAG_ADDED_NAME != 0
    }
    pub fn filetime(&self) -> u64 {
        (self.modified_high as u64) << 32 | self.modified_low as u64
    }
    pub fn set_filetime(&mut self, t: u64) {
        self.modified_low = t as u32;
        self.modified_high = (t >> 32) as u32;
    }
    pub fn size(&self) -> u64 {
        (self.size_high as u64) << 32 | self.size_low as u64
    }
    pub fn set_size(&mut self, size: u64) {
        self.size_low = size as u32;
        self.size_high = (size >> 32) as u32;
    }
    /// Unix seconds, or None when unknown or before 1970, as Scout's Everything backend reports it.
    pub fn unix_seconds(&self) -> Option<u64> {
        let t = self.filetime();
        (t >= FILETIME_UNIX_EPOCH).then(|| (t - FILETIME_UNIX_EPOCH) / FILETIME_TICKS_PER_SECOND)
    }
}

/// Counts of what live changes left behind since the last merge.
#[derive(Clone, Copy, Debug, Default)]
pub struct Garbage {
    /// Base entries flagged deleted.
    pub tombstones: usize,
    /// Delta entries flagged deleted.
    pub delta_removed: usize,
    /// Folder slots no entry uses any more.
    pub dead_slots: usize,
    /// Name bytes of removed entries: an upper bound on the bytes no live entry points at, since a removed base
    /// entry may have shared its name with a live neighbour.
    pub name_bytes: usize,
}

pub struct Store {
    /// The volume's name as Everything shows its root ("C:").
    pub volume: String,
    /// The base's names: its own arena after a build or merge, a view of the mapped file after a load.
    pub(crate) names: Column<u8>,
    pub(crate) added_names: Vec<u8>,
    /// The base, in name order, as columns (`base.rs`). Ids below `base.len()` index it; ids above index `delta`.
    pub(crate) base: Base,
    pub(crate) delta: Vec<Entry>,
    /// Live delta ids in name order.
    pub(crate) delta_order: Vec<u32>,
    /// Delta ids added since the last `settle`, not yet in `delta_order`. Empty outside a batch of changes.
    pub(crate) pending: Vec<u32>,
    /// The pending ids by `edit::pending_key` of their (kind, parent, name), so `find` sees them without
    /// scanning the whole list. Emptied with `pending` at each `settle`.
    pub(crate) pending_by_name: HashMap<u64, Vec<u32>>,
    /// How many times `settle` sorted a non-empty pending list, so tests can check a bulk change sorts once.
    pub(crate) settle_sorts: u64,
    /// Folder slot to entry id; NONE for a dead slot.
    pub(crate) folders: Vec<u32>,
    /// Folder slot to its parent's slot, kept apart from `entries` so per-query passes over folders stay
    /// sequential. Always below the slot itself.
    pub(crate) folder_parent: Vec<u32>,
    /// Folder slot to its file reference (record number and sequence).
    pub(crate) folder_reference: Vec<u64>,
    /// Folder slot to its `$STANDARD_INFORMATION` security ID (`mft::Record::security`), 0 when unknown:
    /// folders with one ID share one descriptor, so visibility checks each ID once (`serve::visible`).
    pub(crate) folder_security: Vec<u32>,
    /// How many times `set_folder_security` changed a folder's ID since this store was built or loaded: a new
    /// count drops the visibility decisions made before it (`serve::visible`).
    pub(crate) security_changes: u64,
    /// The latest folder security changes: (the `security_changes` count it made, the slot), oldest first, at
    /// most `edit::SECURITY_LOG_MAX`, so visibility re-decides only those folders and what is below them.
    pub(crate) security_log: std::collections::VecDeque<(u64, u32)>,
    /// Folder slot to its number of live children, so removing or moving an empty folder skips the scan.
    pub(crate) folder_children: Vec<u32>,
    /// Record number to live folder slot.
    pub(crate) folder_by_record: HashMap<u32, u32>,
    /// Live entries, base and delta.
    pub(crate) live: usize,
    pub(crate) garbage: Garbage,
    /// The journal position this store is complete up to: every change before it is applied, so replaying the
    /// journal from here converges on the volume. It lives in the store, under the same lock, so a saved index
    /// (`persist.rs`) always pairs a store with a position that matches it. None for a store not built from a
    /// live volume. The follower leaves it behind while changes wait for a retry.
    pub(crate) position: Option<Position>,
    /// What the arena scan needs for this base (`arena.rs`); rebuilt by `index_names` whenever the base changes.
    pub(crate) name_index: NameIndex,
}

impl Store {
    /// The entry behind an id, in the base (assembled from its columns) or the delta.
    pub fn entry(&self, id: u32) -> Entry {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.entry(id as usize),
            Some(i) => self.delta[i],
        }
    }

    /// The base's entries as one array, for tests that look at the layout.
    #[cfg(test)]
    pub(crate) fn base_entries(&self) -> Vec<Entry> {
        (0..self.base.len()).map(|i| self.base.entry(i)).collect()
    }

    /// The entry behind an id without its date (0) when it is a base entry, for match tests (`Base::entry_undated`).
    pub(crate) fn entry_undated(&self, id: u32) -> Entry {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.entry_undated(id as usize),
            Some(i) => self.delta[i],
        }
    }

    /// Whether the base is a view of a mapped file (after a load or a checkpoint) rather than heap arrays.
    pub fn base_is_mapped(&self) -> bool {
        self.base.is_mapped()
    }

    /// The name behind an id, read from the base's name columns alone for a base id.
    pub(crate) fn name_of(&self, id: u32) -> &[u8] {
        match (id as usize).checked_sub(self.base.len()) {
            None => {
                let (i, names) = (id as usize, &self.names[..]);
                &names[self.base.name_start[i] as usize..][..self.base.name_len[i] as usize]
            }
            Some(i) => self.name_bytes(&self.delta[i]),
        }
    }

    /// One field of an id's entry: from its base column alone for a base id, so a pass that needs one field
    /// (a save writes one column per pass) doesn't assemble whole entries.
    pub(crate) fn field<T: Copy>(
        &self,
        id: u32,
        column: impl Fn(&Base) -> &[T],
        of_delta: impl Fn(&Entry) -> T,
    ) -> T {
        match (id as usize).checked_sub(self.base.len()) {
            None => column(&self.base)[id as usize],
            Some(i) => of_delta(&self.delta[i]),
        }
    }

    /// The size of an id in bytes, 0 for a folder or when unknown, read from the size column alone.
    pub fn size(&self, id: u32) -> u64 {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.size.get(id as usize),
            Some(i) => self.delta[i].size(),
        }
    }

    /// The date of an id as FILETIME ticks, 0 when unknown, read from the date column alone.
    pub fn filetime(&self, id: u32) -> u64 {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.modified[id as usize],
            Some(i) => self.delta[i].filetime(),
        }
    }

    /// The first base index in `range` where `before` stops holding, `before` being true for a prefix of the
    /// range and false after it (`slice::partition_point` over base entries).
    pub(crate) fn base_partition_point(
        &self,
        range: Range<usize>,
        before: impl Fn(&Entry) -> bool,
    ) -> usize {
        let (mut low, mut high) = (range.start, range.end);
        while low < high {
            let middle = low + (high - low) / 2;
            if before(&self.base.entry(middle)) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    pub fn name_bytes(&self, entry: &Entry) -> &[u8] {
        let arena: &[u8] = if entry.flags & FLAG_ADDED_NAME != 0 {
            &self.added_names
        } else {
            &self.names
        };
        let start = entry.name_start as usize;
        &arena[start..start + entry.name_len as usize]
    }

    pub fn name(&self, entry: &Entry) -> &str {
        // Names enter the arenas only from Rust strings, so they are valid UTF-8.
        std::str::from_utf8(self.name_bytes(entry)).unwrap_or_default()
    }

    /// The entry of a live folder slot.
    pub fn folder_entry(&self, slot: u32) -> Entry {
        self.entry(self.folders[slot as usize])
    }

    /// The full path as Scout shows it: `C:\` for the root, `C:\Users\x` below it.
    pub fn full_path(&self, id: u32) -> String {
        let entry = self.entry(id);
        if entry.parent == NONE {
            return format!("{}\\", self.name(&entry));
        }
        let mut parts = vec![self.name(&entry)];
        let mut slot = entry.parent;
        while slot != NONE {
            parts.push(self.name(&self.folder_entry(slot)));
            slot = self.folder_parent[slot as usize];
        }
        parts.reverse();
        parts.join("\\")
    }

    /// Append `id`'s full path, spelled as `full_path` spells it (a root as `C:\`), straight from the name
    /// bytes.
    pub fn write_path(&self, id: u32, out: &mut Vec<u8>) {
        let entry = self.entry(id);
        let name = self.name_bytes(&entry);
        if entry.parent == NONE {
            out.extend_from_slice(name);
            out.push(b'\\');
            return;
        }
        // Measure, then fill from the end, so no list of parts is allocated per row.
        let mut length = name.len();
        let mut slot = entry.parent;
        while slot != NONE {
            length += 1 + self.name_bytes(&self.folder_entry(slot)).len();
            slot = self.folder_parent[slot as usize];
        }
        let start = out.len();
        out.resize(start + length, 0);
        let mut end = start + length;
        out[end - name.len()..end].copy_from_slice(name);
        end -= name.len();
        slot = entry.parent;
        while slot != NONE {
            end -= 1;
            out[end] = b'\\';
            let part = self.name_bytes(&self.folder_entry(slot));
            out[end - part.len()..end].copy_from_slice(part);
            end -= part.len();
            slot = self.folder_parent[slot as usize];
        }
    }

    /// A folder slot's full path, as `full_path` gives it for the folder's entry.
    pub fn folder_path(&self, slot: u32) -> String {
        self.full_path(self.folders[slot as usize])
    }

    /// The journal position this store is complete up to, if it can be trusted (`Store::position`'s field).
    pub fn position(&self) -> Option<Position> {
        self.position
    }

    /// Say how far the store is complete, or None when it can't be trusted to replay from anywhere (a pass
    /// panicked mid-edit, or a rebuild is owed), which also keeps it from being saved.
    pub fn set_position(&mut self, position: Option<Position>) {
        self.position = position;
    }

    /// Live entries, base and delta.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Entries in the delta, live or removed since the last merge.
    pub fn delta_len(&self) -> usize {
        self.delta.len()
    }

    pub fn garbage(&self) -> Garbage {
        self.garbage
    }

    /// Live folders.
    pub fn folder_count(&self) -> usize {
        self.folder_by_record.len()
    }

    /// Folder slots, dead ones included: one more than the highest slot.
    pub fn folder_slots(&self) -> usize {
        self.folders.len()
    }

    /// A folder slot's file reference (record number and sequence).
    pub fn folder_reference_of(&self, slot: u32) -> u64 {
        self.folder_reference[slot as usize]
    }

    /// How many folder security IDs changed since this store was built or loaded (`security_changes`).
    pub fn security_changes(&self) -> u64 {
        self.security_changes
    }

    /// The folder slots whose security ID changed after count `since`, or None when the log no longer reaches
    /// back that far (more than `edit::SECURITY_LOG_MAX` changes since, or a merge cleared it).
    pub fn security_changed_since(&self, since: u64) -> Option<Vec<u32>> {
        let reaches = match self.security_log.front() {
            Some(&(first, _)) => first <= since + 1,
            None => self.security_changes == since,
        };
        reaches.then(|| {
            self.security_log
                .iter()
                .filter(|&&(count, _)| count > since)
                .map(|&(_, slot)| slot)
                .collect()
        })
    }

    /// A folder slot's security ID, 0 when unknown (`folder_security`).
    pub fn folder_security_of(&self, slot: u32) -> u32 {
        self.folder_security[slot as usize]
    }

    /// Whether a folder slot holds a live folder.
    pub fn folder_is_live(&self, slot: u32) -> bool {
        self.folders
            .get(slot as usize)
            .is_some_and(|&id| id != NONE)
    }

    /// Every live entry id in name order: the base and the delta merged. Each delta entry's place in the base is
    /// found by binary search (`base_place`), so a pass costs a few comparisons per delta entry rather than one
    /// per base entry: comparing every base entry with the delta's head took about 0.3 s per pass on C:, and a
    /// save (two passes, under the read lock) held the follower off for 0.67 s while churn kept a delta.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        let base = &self.base;
        let mut delta = self
            .delta_order
            .iter()
            .copied()
            .filter(|&i| !self.entry(i).is_deleted());
        let mut head = delta.next();
        // Base entries below `limit` come before the delta's head.
        let mut limit = head.map_or(base.len(), |d| self.base_place(0, &self.entry(d)));
        let mut at = 0usize;
        std::iter::from_fn(move || {
            loop {
                if at < limit {
                    at += 1;
                    if !base.is_removed(at - 1) {
                        return Some(at as u32 - 1);
                    }
                } else {
                    let d = head?;
                    head = delta.next();
                    limit = head.map_or(base.len(), |next| self.base_place(at, &self.entry(next)));
                    return Some(d);
                }
            }
        })
    }

    /// Where `entry` goes among the base entries from `from` on: before the first live one that `order` puts
    /// after it. The search narrows to the run that ties with it on `name_key` first, so `order`, which walks
    /// parent slots, only meets live entries (a tombstone's parent slot may be dead).
    fn base_place(&self, from: usize, entry: &Entry) -> usize {
        let len = self.base.len();
        let start =
            self.base_partition_point(from..len, |b| self.name_key(b, entry) == Ordering::Less);
        let end =
            self.base_partition_point(start..len, |b| self.name_key(b, entry) != Ordering::Greater);
        let first_after = (start..end).find(|&i| {
            let b = self.base.entry(i);
            !b.is_deleted() && self.order(&b, entry) == Ordering::Greater
        });
        first_after.unwrap_or(end)
    }

    /// `order`'s first two fields, folders first and then the collation, which depend on the entries alone.
    fn name_key(&self, a: &Entry, b: &Entry) -> Ordering {
        b.is_directory()
            .cmp(&a.is_directory())
            .then_with(|| collate::compare(self.name_bytes(a), self.name_bytes(b)))
    }

    /// Each of `ids` (live ids in `ids()` order, collected once by the caller, since a pass of `ids()` costs a
    /// binary search per delta entry) with where a merge or a save puts its name in the new arena: right after
    /// the previous name, or at the previous name's offset when the two are byte-equal (shared names). Shared
    /// names stay ascending, so the arena scan reads them as one stretch (`arena.rs`).
    pub(crate) fn packed_names<'a>(
        &'a self,
        ids: &'a [u32],
    ) -> impl Iterator<Item = PackedName> + 'a {
        let mut previous: Option<&[u8]> = None;
        let (mut start, mut next) = (0u64, 0u64);
        ids.iter().map(move |&id| {
            let name = self.name_of(id);
            let new = previous != Some(name);
            if new {
                start = next;
                next += name.len() as u64;
            }
            previous = Some(name);
            PackedName { id, start, new }
        })
    }

    /// The length of the arena `packed_names` lays out.
    pub(crate) fn packed_name_bytes(&self, ids: &[u32]) -> u64 {
        self.packed_names(ids)
            .filter(|p| p.new)
            .map(|p| self.name_of(p.id).len() as u64)
            .sum()
    }

    /// Bytes of names in both arenas, garbage included.
    pub fn names_len(&self) -> usize {
        self.names.len() + self.added_names.len()
    }

    /// Bytes held by the store's own arrays (capacity, not length): the sum of `memory`.
    pub fn heap_bytes(&self) -> usize {
        self.memory().iter().map(|&(_, bytes)| bytes).sum()
    }

    /// The store's heap bytes by part, as `status` reports them, so the service's private bytes can be
    /// accounted for (`docs/performance.md`, Memory budget). Vectors count their capacity; maps their buckets.
    pub fn memory(&self) -> Vec<(&'static str, usize)> {
        let u32s = |v: &Vec<u32>| v.capacity() * size_of::<u32>();
        let pending_lists: usize = self.pending_by_name.values().map(u32s).sum();
        let mut parts = vec![
            ("names", self.names.heap_bytes()),
            ("added_names", self.added_names.capacity()),
        ];
        self.base.memory(&mut parts);
        parts.extend([
            ("name_index", self.name_index.heap_bytes()),
            ("delta", self.delta.capacity() * size_of::<Entry>()),
            ("delta_order", u32s(&self.delta_order)),
            ("pending", u32s(&self.pending)),
            (
                "pending_by_name",
                map_bytes(
                    self.pending_by_name.capacity(),
                    size_of::<(u64, Vec<u32>)>(),
                ) + pending_lists,
            ),
            ("folder_entry", u32s(&self.folders)),
            ("folder_parent", u32s(&self.folder_parent)),
            ("folder_children", u32s(&self.folder_children)),
            ("folder_security", u32s(&self.folder_security)),
            (
                "security_log",
                self.security_log.capacity() * size_of::<(u64, u32)>(),
            ),
            (
                "folder_reference",
                self.folder_reference.capacity() * size_of::<u64>(),
            ),
            (
                "folder_by_record",
                map_bytes(self.folder_by_record.capacity(), size_of::<(u32, u32)>()),
            ),
        ]);
        parts
    }

    /// Bytes of the base the store views in its mapped file (columns and names), which count as file-backed
    /// memory rather than private bytes.
    pub fn mapped_bytes(&self) -> usize {
        let names = if self.names.is_view() {
            self.names.len()
        } else {
            0
        };
        self.base.mapped_bytes() + names
    }

    /// The name order, the one Everything's SDK returns results in: folders before files, then names in Windows'
    /// order (`collate.rs`), then the parent's path, then the exact bytes.
    pub fn order(&self, a: &Entry, b: &Entry) -> Ordering {
        let (an, bn) = (self.name_bytes(a), self.name_bytes(b));
        b.is_directory()
            .cmp(&a.is_directory())
            .then_with(|| collate::compare(an, bn))
            .then_with(|| self.compare_paths(a.parent, b.parent))
            .then_with(|| an.cmp(bn))
    }

    fn depth(&self, mut slot: u32) -> usize {
        let mut depth = 0;
        while slot != NONE {
            slot = self.folder_parent[slot as usize];
            depth += 1;
        }
        depth
    }

    /// Path order of two folder slots: the order a depth-first walk with children in `compare_names` order
    /// visits them, an ancestor before its descendants. NONE, the root's missing parent, comes first. The
    /// build numbers its slots in exactly this order; slots added live are not, so this walks the chains.
    pub fn compare_paths(&self, a: u32, b: u32) -> Ordering {
        if a == b {
            return Ordering::Equal;
        }
        if a == NONE {
            return Ordering::Less;
        }
        if b == NONE {
            return Ordering::Greater;
        }
        let parent = |s: u32| self.folder_parent[s as usize];
        let (mut x, mut y) = (a, b);
        let (mut dx, mut dy) = (self.depth(a), self.depth(b));
        while dx > dy {
            x = parent(x);
            dx -= 1;
            if x == y {
                return Ordering::Greater;
            }
        }
        while dy > dx {
            y = parent(y);
            dy -= 1;
            if y == x {
                return Ordering::Less;
            }
        }
        while parent(x) != parent(y) {
            x = parent(x);
            y = parent(y);
        }
        compare_names(
            self.name_bytes(&self.folder_entry(x)),
            self.name_bytes(&self.folder_entry(y)),
        )
    }
}

/// Sibling order: Everything's collation, then exact bytes.
pub fn compare_names(a: &[u8], b: &[u8]) -> Ordering {
    collate::compare(a, b).then_with(|| a.cmp(b))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        exclude::Excludes,
        mft::{Name, Record},
    };

    const DAY_2024: u64 = FILETIME_UNIX_EPOCH + 1_704_067_200 * FILETIME_TICKS_PER_SECOND;

    pub(crate) fn record(dir: bool, names: &[(u64, &str)]) -> Record {
        Record {
            base: None,
            sequence: 1,
            is_directory: dir,
            modified: Some(DAY_2024),
            security: None,
            size: Some(if dir { 0 } else { 100 }),
            names: names
                .iter()
                .map(|&(parent, name)| Name {
                    parent,
                    name: name.into(),
                })
                .collect(),
            attribute_list: None,
        }
    }

    /// A small tree:
    /// C:\Users\ellis\dev\scout\Cargo.toml, ...\scout\target\x.rs (excluded by path), C:\proj\.git\HEAD
    /// (excluded by name), a hard link C:\Users\README.md == C:\proj\readme.MD, and an orphan.
    pub fn sample() -> Store {
        let mut b = Builder::with_capacity(64);
        b.add(5, record(true, &[(5, ".")])).unwrap();
        b.add(20, record(true, &[(5, "Users")])).unwrap();
        b.add(21, record(true, &[(20, "ellis")])).unwrap();
        b.add(22, record(true, &[(21, "dev")])).unwrap();
        b.add(23, record(true, &[(22, "scout")])).unwrap();
        b.add(24, record(false, &[(23, "Cargo.toml")])).unwrap();
        b.add(25, record(true, &[(23, "target")])).unwrap();
        b.add(26, record(false, &[(25, "x.rs")])).unwrap();
        b.add(30, record(true, &[(5, "proj")])).unwrap();
        b.add(31, record(true, &[(30, ".git")])).unwrap();
        b.add(32, record(false, &[(31, "HEAD")])).unwrap();
        b.add(33, record(false, &[(20, "README.md"), (30, "readme.MD")]))
            .unwrap();
        b.add(34, record(false, &[(99, "orphan.txt")])).unwrap();
        b.add(35, record(false, &[(30, "Résumé.pdf")])).unwrap();
        let excludes = Excludes::from_ini("exclude_folders=.git,C:\\Users\\ellis\\dev\\*\\target");
        let (store, stats) = b.finish("C:", &excludes).unwrap();
        assert_eq!(stats.excluded_folders, 2);
        // ".", x.rs, HEAD, and orphan.txt, plus the two excluded folders.
        assert_eq!(stats.dropped_names, 6);
        assert_eq!(stats.entries, 10);
        store
    }

    /// A merged store's folder tables are exactly full; adding folders then grows them by a sixteenth (at least
    /// 4,096 slots), never by doubling, and `memory` reports what they hold.
    #[test]
    fn full_folder_tables_grow_by_a_sixteenth() {
        let mut store = sample();
        let merged = store.merged().unwrap();
        store.install(merged);
        assert_eq!(store.folders.capacity(), store.folders.len());
        let mut grew = 0;
        for i in 0..70_000u64 {
            let before = store.folders.capacity();
            let len = store.folders.len();
            store
                .add_folder(ROOT_SLOT, &format!("f{i}"), 1_000 + i, 0)
                .unwrap();
            let after = store.folders.capacity();
            if after != before {
                grew += 1;
                assert!(after - len <= (len / 16).max(4096), "{len} grew to {after}");
                for capacity in [
                    store.folder_parent.capacity(),
                    store.folder_reference.capacity(),
                    store.folder_security.capacity(),
                    store.folder_children.capacity(),
                ] {
                    assert_eq!(capacity, after);
                }
            }
        }
        assert!(grew > 1);
        let parts = store.memory();
        let part = |name| parts.iter().find(|(n, _)| *n == name).unwrap().1;
        assert_eq!(part("folder_entry"), store.folders.capacity() * 4);
        assert_eq!(
            part("folder_reference"),
            store.folder_reference.capacity() * 8
        );
        assert_eq!(store.heap_bytes(), parts.iter().map(|p| p.1).sum::<usize>());
    }

    /// Two file records holding one name in one folder (one deleted and the other created while `$MFT` was
    /// read) build to one entry, so the store and its saved file stay strictly ordered.
    #[test]
    fn a_name_two_records_hold_in_one_folder_is_stored_once() {
        let mut b = Builder::with_capacity(8);
        b.add(5, record(true, &[(5, ".")])).unwrap();
        b.add(20, record(true, &[(5, "Users")])).unwrap();
        b.add(40, record(false, &[(20, "notes.txt")])).unwrap();
        b.add(41, record(false, &[(20, "notes.txt")])).unwrap();
        b.add(42, record(false, &[(5, "notes.txt")])).unwrap();
        let (store, stats) = b.finish("C:", &Excludes::default()).unwrap();
        let paths: Vec<_> = store.ids().map(|i| store.full_path(i)).collect();
        assert_eq!(
            paths,
            ["C:\\", "C:\\Users", "C:\\notes.txt", "C:\\Users\\notes.txt"]
        );
        assert_eq!(stats.entries, 4);
        assert_eq!(store.len(), 4);
        let ids: Vec<u32> = store.ids().collect();
        assert!(
            ids.windows(2)
                .all(|w| store.order(&store.entry(w[0]), &store.entry(w[1])) == Ordering::Less)
        );
    }

    #[test]
    fn builds_name_ordered_entries_with_parent_paths() {
        let store = sample();
        let paths: Vec<_> = store.ids().map(|i| store.full_path(i)).collect();
        assert_eq!(
            paths,
            [
                "C:\\",
                "C:\\Users\\ellis\\dev",
                "C:\\Users\\ellis",
                "C:\\proj",
                "C:\\Users\\ellis\\dev\\scout",
                "C:\\Users",
                "C:\\Users\\ellis\\dev\\scout\\Cargo.toml",
                "C:\\proj\\readme.MD",
                "C:\\Users\\README.md",
                "C:\\proj\\Résumé.pdf",
            ]
        );
        let readme = store.entry(8);
        assert!(!readme.is_directory());
        assert_eq!(readme.unix_seconds(), Some(1_704_067_200));
        assert!(store.entry(0).is_directory());
        assert!(!store.entry(9).is_ascii());
    }

    #[test]
    fn dates_before_1970_are_unknown() {
        let entry = |t: u64| Entry {
            name_start: 0,
            parent: NONE,
            modified_low: t as u32,
            modified_high: (t >> 32) as u32,
            size_low: 0,
            size_high: 0,
            name_len: 0,
            flags: 0,
        };
        assert_eq!(entry(FILETIME_UNIX_EPOCH - 1).unix_seconds(), None);
        assert_eq!(entry(0).unix_seconds(), None);
        assert_eq!(entry(FILETIME_UNIX_EPOCH).unix_seconds(), Some(0));
        assert_eq!(
            entry(DAY_2024 + 9_999_999).unix_seconds(),
            Some(1_704_067_200)
        );
    }
}
