//! Live changes to a `Store`: find entries by parent and name, add and remove them, add, move, and remove
//! folders with their subtrees, and merge the delta into a new base.
//!
//! The rules that keep queries exact: removed entries are only flagged (a base entry in `Base`'s removal bitmap,
//! a delta entry by `FLAG_DELETED`; either reads back as `FLAG_DELETED` from `Store::entry`), so base ids never
//! shift; everything added goes into the delta, kept in `Store::order`; and anything whose place in that order
//! changes (a rename, a move, and every descendant of a moved folder, whose parent path changed) is removed and
//! added again. Dates don't affect the name order, so they change in place.
use crate::{
    arena::NameIndex,
    base::{Base, BaseBuilder},
    collate,
    exclude::Excludes,
    fold::fold,
    mft,
    store::{
        Entry, FLAG_ADDED_NAME, FLAG_ASCII, FLAG_DELETED, FLAG_DIRECTORY, Garbage, NONE,
        PackedName, Store,
    },
};
use anyhow::{Result, bail, ensure};
use std::{
    cmp::Ordering,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
};

/// Merge the delta into the base once it holds this many entries (about 1% of C:'s 3.1 M). Scanning it costs
/// little either way; the limit bounds the delta's sort upkeep and its share of memory.
const MERGE_DELTA_ENTRIES: usize = 32_768;
/// Merge once this many base entries are tombstones (21 bytes of columns each, dead weight in every scan).
const MERGE_TOMBSTONES: usize = 65_536;
/// Folder security changes `Store::security_log` keeps (16 B each, 64 KiB at most). An ACL change that more
/// folders than this inherit at once makes visibility drop every decision instead of the changed ones.
pub const SECURITY_LOG_MAX: usize = 4_096;
/// When the folder slot tables are full, they grow by their length over this (`push_slot`)...
const SLOT_GROWTH_DIVISOR: usize = 16;
/// ...and by at least this many slots, so a small store doesn't grow one slot at a time.
const MIN_SLOT_GROWTH: usize = 4096;
/// The folder a change wanted is inside the folder being moved: a stale view, since the disk can't hold that.
#[derive(Debug)]
pub struct MoveIntoChild;

impl std::fmt::Display for MoveIntoChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a folder can't move into its own subtree")
    }
}
impl std::error::Error for MoveIntoChild {}

/// A merged base built under a read lock, installed under the write lock (`Store::install`).
pub struct Merged {
    base: Base,
    names: Vec<u8>,
    /// Built here, under the read lock, so `install` only moves it in.
    name_index: NameIndex,
    folders: Vec<u32>,
    folder_parent: Vec<u32>,
    folder_reference: Vec<u64>,
    folder_security: Vec<u32>,
    folder_children: Vec<u32>,
    folder_by_record: HashMap<u32, u32>,
}

/// The live folder slots numbered in order with the dead ones dropped, as a merge leaves them (and a save, which
/// writes one): relative order is kept, so a parent's slot stays below its children's.
pub struct LiveSlots {
    /// Each slot's new number; `NONE` for a dead slot.
    pub renumber: Vec<u32>,
    /// A live slot's folder entry id to its new slot.
    pub slot_of_id: HashMap<u32, u32>,
    pub count: u32,
}

impl Store {
    /// Number the live folder slots for a merge or a save.
    pub fn live_slots(&self) -> LiveSlots {
        let mut renumber = vec![NONE; self.folders.len()];
        let mut slot_of_id = HashMap::with_capacity(self.folders.len());
        let mut count = 0u32;
        for (slot, &id) in self.folders.iter().enumerate() {
            if id != NONE {
                renumber[slot] = count;
                slot_of_id.insert(id, count);
                count += 1;
            }
        }
        LiveSlots {
            renumber,
            slot_of_id,
            count,
        }
    }

    /// The live folder slot of this exact file reference (record number and sequence).
    pub fn folder_slot(&self, reference: u64) -> Option<u32> {
        let slot = self.folder_slot_by_record(mft::record_number(reference))?;
        (self.folder_reference[slot as usize] == reference).then_some(slot)
    }

    /// The live folder slot of a record number, whatever its sequence. `$FILE_NAME` parent references are
    /// read without their sequence, and a folder can't be reused while it still has children.
    pub fn folder_slot_by_record(&self, record: u64) -> Option<u32> {
        let record = u32::try_from(record).ok()?;
        self.folder_by_record.get(&record).copied()
    }

    pub fn folder_reference(&self, slot: u32) -> u64 {
        self.folder_reference[slot as usize]
    }

    /// Set a folder slot's security ID (`Store::folder_security`), counting a change.
    pub fn set_folder_security(&mut self, slot: u32, security: u32) {
        let held = &mut self.folder_security[slot as usize];
        if *held != security {
            *held = security;
            self.security_changes += 1;
            if self.security_log.len() >= SECURITY_LOG_MAX {
                self.security_log.pop_front();
            }
            self.security_log.push_back((self.security_changes, slot));
        }
    }

    pub fn folder_parent(&self, slot: u32) -> u32 {
        self.folder_parent[slot as usize]
    }

    /// Whether `slot` is `root` or below it.
    pub fn is_within(&self, mut slot: u32, root: u32) -> bool {
        while slot != NONE {
            if slot == root {
                return true;
            }
            slot = self.folder_parent[slot as usize];
        }
        false
    }

    /// The live entry with this parent slot and exact name: a file, or a folder when `directory`.
    pub fn find(&self, directory: bool, parent: u32, name: &str) -> Option<u32> {
        let name = name.as_bytes();
        let is_match = |id: u32| {
            let e = self.entry(id);
            !e.is_deleted()
                && e.parent == parent
                && e.is_directory() == directory
                && self.name_bytes(&e) == name
        };
        // The same sort key's first two fields: folders first, then the collation. Every candidate sits in
        // the run of entries that tie with `name` there.
        let key = |e: &Entry| {
            directory
                .cmp(&e.is_directory())
                .then_with(|| collate::compare(self.name_bytes(e), name))
        };
        let len = self.base.len();
        let start = self.base_partition_point(0..len, |e| key(e) == Ordering::Less);
        let base = (start..len)
            .take_while(|&i| key(&self.base.entry(i)) == Ordering::Equal)
            .map(|i| i as u32)
            .find(|&id| is_match(id));
        if base.is_some() {
            return base;
        }
        // Entries added since the last settle are not in `delta_order` yet; their hash buckets stand in.
        let pending = self
            .pending_by_name
            .get(&pending_key(directory, parent, name))
            .into_iter()
            .flatten()
            .copied();
        let start = self
            .delta_order
            .partition_point(|&id| key(&self.entry(id)) == Ordering::Less);
        self.delta_order[start..]
            .iter()
            .copied()
            .take_while(|&id| key(&self.entry(id)) == Ordering::Equal)
            .chain(pending)
            .find(|&id| is_match(id))
    }

    /// A new delta entry, its name copied into the added-names arena.
    fn new_entry(
        &mut self,
        parent: u32,
        name: &str,
        directory: bool,
        modified: u64,
    ) -> Result<Entry> {
        let name_len = u16::try_from(name.len())?;
        let name_start = u32::try_from(self.added_names.len())?;
        self.added_names.extend_from_slice(name.as_bytes());
        let mut flags = FLAG_ADDED_NAME;
        if directory {
            flags |= FLAG_DIRECTORY;
        }
        if name.is_ascii() {
            flags |= FLAG_ASCII;
        }
        let mut entry = Entry {
            name_start,
            parent,
            modified_low: 0,
            modified_high: 0,
            size_low: 0,
            size_high: 0,
            name_len,
            flags,
        };
        entry.set_filetime(modified);
        Ok(entry)
    }

    /// Add an entry to the delta; it joins `delta_order` at the next `settle`, which the caller of a batch of
    /// changes runs once at the end (a walked folder or a moved subtree sorts all its entries in one pass).
    /// Nothing sorts while a batch is half done, so no comparison can meet a folder slot that has no entry yet.
    /// `find` still sees the entry at once, through `pending_by_name`.
    fn insert(&mut self, entry: Entry) -> Result<u32> {
        let id = u32::try_from(self.base.len() + self.delta.len())?;
        ensure!(id != NONE, "the index is full");
        if entry.parent != NONE {
            self.folder_children[entry.parent as usize] += 1;
        }
        let key = pending_key(entry.is_directory(), entry.parent, self.name_bytes(&entry));
        self.pending_by_name.entry(key).or_default().push(id);
        self.delta.push(entry);
        self.pending.push(id);
        self.live += 1;
        Ok(id)
    }

    /// Flag an entry deleted. `name_freed` says whether its name bytes became garbage (false when a copy that
    /// keeps the same name replaces it).
    fn retire(&mut self, id: u32, name_freed: bool) {
        let base = self.base.len();
        let entry = self.entry(id);
        if entry.is_deleted() {
            return;
        }
        match (id as usize).checked_sub(base) {
            None => self.base.remove(id as usize),
            Some(i) => self.delta[i].flags |= FLAG_DELETED,
        }
        let (parent, len) = (entry.parent, entry.name_len as usize);
        if parent != NONE {
            self.folder_children[parent as usize] -= 1;
        }
        if name_freed {
            self.garbage.name_bytes += len;
        }
        if (id as usize) < base {
            self.garbage.tombstones += 1;
        } else {
            self.garbage.delta_removed += 1;
        }
        self.live -= 1;
    }

    /// Add a file of `size` bytes under a folder slot.
    pub fn insert_file(
        &mut self,
        parent: u32,
        name: &str,
        modified: u64,
        size: u64,
    ) -> Result<u32> {
        let mut entry = self.new_entry(parent, name, false, modified)?;
        entry.set_size(size);
        self.insert(entry)
    }

    /// Remove a file entry. Folders go through `remove_folder`, which takes their subtree too.
    pub fn remove_file(&mut self, id: u32) {
        debug_assert!(!self.entry(id).is_directory());
        self.retire(id, true);
    }

    pub fn set_modified(&mut self, id: u32, modified: u64) {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.modified[id as usize] = modified,
            Some(i) => self.delta[i].set_filetime(modified),
        }
    }

    pub fn set_size(&mut self, id: u32, size: u64) {
        match (id as usize).checked_sub(self.base.len()) {
            None => self.base.size.set(id as usize, size),
            Some(i) => self.delta[i].set_size(size),
        }
    }

    /// Add an empty folder under `parent` and return its new slot.
    pub fn add_folder(
        &mut self,
        parent: u32,
        name: &str,
        reference: u64,
        modified: u64,
    ) -> Result<u32> {
        let record = u32::try_from(mft::record_number(reference))?;
        let slot = self.push_slot(parent, reference, 0)?;
        let entry = self.new_entry(parent, name, true, modified)?;
        self.folders[slot as usize] = self.insert(entry)?;
        self.folder_by_record.insert(record, slot);
        Ok(slot)
    }

    fn push_slot(&mut self, parent: u32, reference: u64, security: u32) -> Result<u32> {
        let slot = u32::try_from(self.folders.len())?;
        ensure!(slot != NONE, "too many folders");
        if self.folders.len() == self.folders.capacity() {
            // A loaded or merged store's tables are exactly full, so a plain push would double all five (14 MiB
            // of slack on a desktop PC's 702,903 folders, measured through `status`). Grow them by a sixteenth
            // instead: still geometric, so copies stay rare.
            let more = (self.folders.len() / SLOT_GROWTH_DIVISOR).max(MIN_SLOT_GROWTH);
            self.folders.reserve_exact(more);
            self.folder_parent.reserve_exact(more);
            self.folder_reference.reserve_exact(more);
            self.folder_security.reserve_exact(more);
            self.folder_children.reserve_exact(more);
        }
        self.folders.push(NONE);
        self.folder_parent.push(parent);
        self.folder_reference.push(reference);
        self.folder_security.push(security);
        self.folder_children.push(0);
        Ok(slot)
    }

    /// Which slots from `root` up are inside its subtree, indexed by `slot - root`. A slot's parent is always
    /// below it, so one forward pass finds them all.
    fn subtree(&self, root: u32) -> Vec<bool> {
        let start = root as usize;
        let mut inside = vec![false; self.folders.len() - start];
        inside[0] = true;
        for s in start + 1..self.folders.len() {
            let parent = self.folder_parent[s];
            inside[s - start] = self.folders[s] != NONE
                && parent != NONE
                && parent as usize >= start
                && inside[parent as usize - start];
        }
        inside
    }

    /// Live entry ids whose parent slot is in the subtree mask (`inside`, from `subtree(root)`).
    fn ids_under(&self, root: u32, inside: &[bool]) -> Vec<u32> {
        let below = |e: &Entry| {
            !e.is_deleted()
                && e.parent != NONE
                && (e.parent as usize)
                    .checked_sub(root as usize)
                    .is_some_and(|k| inside[k])
        };
        let base = self.base.len() as u32;
        let mut ids: Vec<u32> = (0..base)
            .filter(|&i| below(&self.base.entry(i as usize)))
            .collect();
        ids.extend(
            self.delta
                .iter()
                .enumerate()
                .filter(|(_, e)| below(e))
                .map(|(i, _)| base + i as u32),
        );
        ids
    }

    /// Mark a slot dead and drop it from the record map if it still points there.
    fn kill_slot(&mut self, slot: u32) {
        let record = mft::record_number(self.folder_reference[slot as usize]) as u32;
        if self.folder_by_record.get(&record) == Some(&slot) {
            self.folder_by_record.remove(&record);
        }
        self.folders[slot as usize] = NONE;
        self.garbage.dead_slots += 1;
    }

    /// Remove a folder and everything under it.
    pub fn remove_folder(&mut self, slot: u32) {
        let inside = if self.folder_children[slot as usize] == 0 {
            vec![true]
        } else {
            let inside = self.subtree(slot);
            for id in self.ids_under(slot, &inside) {
                self.retire(id, true);
            }
            inside
        };
        self.retire(self.folders[slot as usize], true);
        for (k, _) in inside.iter().enumerate().filter(|(_, in_tree)| **in_tree) {
            self.kill_slot(slot + k as u32);
        }
    }

    /// Move or rename a folder: it and its whole subtree get fresh slots under `new_parent`, and every entry
    /// below it is added again, since all their paths changed. Descendant folders that a full-path exclusion
    /// now matches are dropped with their contents. Returns the moved folders' new slots, root first.
    pub fn move_folder(
        &mut self,
        slot: u32,
        new_parent: u32,
        name: &str,
        modified: u64,
        excludes: &Excludes,
    ) -> Result<Vec<u32>> {
        if self.is_within(new_parent, slot) {
            bail!(MoveIntoChild);
        }
        let start = slot as usize;
        let empty = self.folder_children[start] == 0;
        let inside = if empty {
            vec![true]
        } else {
            self.subtree(slot)
        };
        // Fresh slots in the same order, so parents stay below children. With full-path exclusions, carry
        // each moved folder's new folded path to test its descendants.
        let check_paths = excludes.has_path_patterns();
        let mut fresh = vec![NONE; inside.len()];
        let mut paths: Vec<String> =
            vec![String::new(); if check_paths { inside.len() } else { 0 }];
        let mut moved = Vec::new();
        for (k, _) in inside.iter().enumerate().filter(|(_, in_tree)| **in_tree) {
            let old = start + k;
            let parent = if k == 0 {
                new_parent
            } else {
                fresh[self.folder_parent[old] as usize - start]
            };
            if parent == NONE {
                continue;
            }
            if check_paths {
                let folded_name = if k == 0 {
                    fold(name)
                } else {
                    fold(self.name(&self.entry(self.folders[old])))
                };
                let parent_path = if k == 0 {
                    fold(&self.folder_path(new_parent))
                } else {
                    paths[self.folder_parent[old] as usize - start].clone()
                };
                let path = format!("{}\\{folded_name}", parent_path.trim_end_matches('\\'));
                if k > 0 && excludes.excludes(&folded_name, Some(&path)) {
                    continue;
                }
                paths[k] = path;
            }
            fresh[k] = self.push_slot(
                parent,
                self.folder_reference[old],
                self.folder_security[old],
            )?;
            moved.push(fresh[k]);
        }
        // The moved folders' own entries, by id, to find which slot each re-added folder entry fills.
        let folder_of: HashMap<u32, usize> = inside
            .iter()
            .enumerate()
            .filter(|(_, in_tree)| **in_tree)
            .map(|(k, _)| (self.folders[start + k], k))
            .collect();
        let ids = if empty {
            Vec::new()
        } else {
            self.ids_under(slot, &inside)
        };
        for id in ids {
            let mut entry = self.entry(id);
            let new_parent = fresh[entry.parent as usize - start];
            let own_slot = folder_of.get(&id).map(|&k| fresh[k]);
            let keep = new_parent != NONE && own_slot != Some(NONE);
            self.retire(id, !keep);
            if !keep {
                continue;
            }
            entry.parent = new_parent;
            let new_id = self.insert(entry)?;
            if let Some(s) = own_slot {
                self.folders[s as usize] = new_id;
            }
        }
        self.retire(self.folders[start], true);
        let root_entry = self.new_entry(new_parent, name, true, modified)?;
        self.folders[fresh[0] as usize] = self.insert(root_entry)?;
        for (k, _) in inside.iter().enumerate().filter(|(_, in_tree)| **in_tree) {
            self.kill_slot(slot + k as u32);
            if fresh[k] != NONE {
                let record = mft::record_number(self.folder_reference[fresh[k] as usize]) as u32;
                self.folder_by_record.insert(record, fresh[k]);
            }
        }
        Ok(moved)
    }

    /// Fold the entries added since the last call into `delta_order` and drop removed ones. Call after each
    /// batch of changes, before queries see the store again.
    pub fn settle(&mut self) {
        if self.garbage.delta_removed > 0 {
            let delta = &self.delta;
            let base = self.base.len();
            self.delta_order
                .retain(|&id| !delta[id as usize - base].is_deleted());
        }
        if self.pending.is_empty() {
            return;
        }
        self.settle_sorts += 1;
        let mut pending = std::mem::take(&mut self.pending);
        self.pending_by_name = HashMap::new();
        pending.retain(|&id| !self.entry(id).is_deleted());
        pending.sort_unstable_by(|&a, &b| self.order(&self.entry(a), &self.entry(b)));
        let old = std::mem::take(&mut self.delta_order);
        let mut merged = Vec::with_capacity(old.len() + pending.len());
        let (mut i, mut j) = (0, 0);
        while i < old.len() && j < pending.len() {
            if self.order(&self.entry(old[i]), &self.entry(pending[j])) == Ordering::Greater {
                merged.push(pending[j]);
                j += 1;
            } else {
                merged.push(old[i]);
                i += 1;
            }
        }
        merged.extend_from_slice(&old[i..]);
        merged.extend_from_slice(&pending[j..]);
        self.delta_order = merged;
        pending.clear();
        self.pending = pending;
    }

    /// Whether the delta or the tombstones have grown enough to merge.
    pub fn needs_merge(&self) -> bool {
        self.delta.len() >= MERGE_DELTA_ENTRIES || self.garbage.tombstones >= MERGE_TOMBSTONES
    }

    /// Build the merged base: live entries in order, dead folder slots dropped (live slots keep their relative
    /// order, so parents stay below children), and the live names packed into one fresh arena in entry order,
    /// equal neighbours sharing their bytes (`Store::packed_names`), which the arena scan needs (`arena.rs`).
    /// The copy briefly holds two arenas (one more arena's worth, about 67 MB on C: before names were shared), but
    /// merges are rare (`needs_merge`). Takes `&self` so it can run under a read lock while queries continue.
    pub fn merged(&self) -> Result<Merged> {
        ensure!(self.pending.is_empty(), "merge before settle");
        let LiveSlots {
            renumber,
            slot_of_id,
            count,
        } = self.live_slots();
        let live_slots = count as usize;
        let mut folders = vec![NONE; live_slots];
        let mut folder_parent = Vec::with_capacity(live_slots);
        let mut folder_reference = Vec::with_capacity(live_slots);
        let mut folder_security = Vec::with_capacity(live_slots);
        let mut folder_children = Vec::with_capacity(live_slots);
        let mut folder_by_record = HashMap::with_capacity(live_slots);
        for (slot, &id) in self.folders.iter().enumerate() {
            if id == NONE {
                continue;
            }
            let parent = self.folder_parent[slot];
            folder_parent.push(if parent == NONE {
                NONE
            } else {
                renumber[parent as usize]
            });
            folder_reference.push(self.folder_reference[slot]);
            folder_security.push(self.folder_security[slot]);
            folder_children.push(self.folder_children[slot]);
            let record = mft::record_number(self.folder_reference[slot]) as u32;
            folder_by_record.insert(record, renumber[slot]);
        }
        let ids: Vec<u32> = self.ids().collect();
        let mut names = Vec::with_capacity(usize::try_from(self.packed_name_bytes(&ids))?);
        let mut base = BaseBuilder::with_capacity(self.live);
        for PackedName { id, start, new } in self.packed_names(&ids) {
            let mut entry = self.entry(id);
            if entry.parent != NONE {
                entry.parent = renumber[entry.parent as usize];
            }
            if new {
                names.extend_from_slice(self.name_bytes(&entry));
            }
            let name = &names[start as usize..][..entry.name_len as usize];
            entry.name_start = u32::try_from(start)?;
            entry.flags &= !FLAG_ADDED_NAME;
            if let Some(&slot) = slot_of_id.get(&id) {
                folders[slot as usize] = base.len() as u32;
            }
            base.push(&entry, name);
        }
        let base = base.finish();
        let name_index = NameIndex::new(&base, &names);
        Ok(Merged {
            base,
            names,
            name_index,
            folders,
            folder_parent,
            folder_reference,
            folder_security,
            folder_children,
            folder_by_record,
        })
    }

    /// Replace the base with a merge built from this same store.
    pub fn install(&mut self, merged: Merged) {
        self.live = merged.base.len();
        self.base = merged.base;
        self.delta = Vec::new();
        self.delta_order = Vec::new();
        self.folders = merged.folders;
        self.folder_parent = merged.folder_parent;
        self.folder_reference = merged.folder_reference;
        self.folder_security = merged.folder_security;
        // The slots are renumbered, so the logged ones mean nothing now (visibility drops every decision on a
        // new layout anyway).
        self.security_log.clear();
        self.folder_children = merged.folder_children;
        self.folder_by_record = merged.folder_by_record;
        self.names = merged.names.into();
        self.added_names = Vec::new();
        self.garbage = Garbage::default();
        self.name_index = merged.name_index;
    }
}

/// The bucket of a pending entry (`Store::pending_by_name`): a hash of what `find` matches on. A collision only
/// adds a candidate that `find` then rejects.
fn pending_key(directory: bool, parent: u32, name: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    (directory, parent, name).hash(&mut hasher);
    hasher.finish()
}

/// Whether a folder with this name, at this full path, is excluded; the path test runs only when a full-path
/// pattern exists.
pub fn folder_excluded(excludes: &Excludes, parent_path: &str, name: &str) -> bool {
    let folded_name = fold(name);
    if !excludes.has_path_patterns() {
        return excludes.excludes(&folded_name, None);
    }
    let path = format!(
        "{}\\{folded_name}",
        fold(parent_path).trim_end_matches('\\')
    );
    excludes.excludes(&folded_name, Some(&path))
}
