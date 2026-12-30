//! Applies change journal records to a `Store`.
//!
//! A record says which file changed and which name it was about, not the whole new state, and the follower may
//! read it late (catching up after a build, or after a burst). So each group of records re-reads the file's
//! record as it is now and reconciles: names the records mentioned that the file no longer has are removed, and
//! every name it has under an indexed folder is added or has its date refreshed. Replaying a record twice, or out
//! of date, converges on the disk's state, which is what lets the follower start from the journal position taken
//! before the `$MFT` read.
//!
//! Folders are found by file reference, so creates, deletes, renames, and moves of folders are exact. Files are
//! found by parent and name. A name a file lost is removed only if no other file holds it now, which covers a
//! late delete record arriving after a new file took the name (POSIX deletes free the name before the last
//! handle closes, and editors save by delete-and-rename). A folder that appears from somewhere the index doesn't
//! cover (an excluded folder such as Temp, or under an excluded name) has its contents walked on disk, the case
//! Everything misses.
use crate::{
    edit::{MoveIntoChild, folder_excluded},
    exclude::Excludes,
    fold::fold,
    journal::{
        ATTRIBUTE_DIRECTORY, Group, REASON_FILE_CREATE, REASON_FILE_DELETE,
        REASON_HARD_LINK_CHANGE, REASON_RENAME_NEW_NAME, REASON_RENAME_OLD_NAME,
    },
    mft::{self, Record},
    store::{FIRST_USER_RECORD, NONE, ROOT_RECORD, Store},
};
use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};

/// Most groups applied in one hold of the store's write lock. The follower splits a bigger batch into slices
/// of this size and releases the lock between them so queries can run. Everything's ledger entry suggests
/// 2,000 (prior-art review, "Disk reads under the store's write lock"): a slice of store edits with no disk
/// reads takes well under a millisecond per hundred groups.
pub const GROUPS_PER_LOCK: usize = 2_000;
/// Stop starting another folder's prefetch once this many records are cached. A folder's complete child
/// list is read before checking again, so this is a soft threshold, not a memory bound. A bigger subtree
/// falls back to live reads under the write lock (scout-index-2; `apply/health_bench.rs` measures that path).
const PREFETCH_RECORD_CAP: usize = 100_000;

/// Reasons that add or remove a name in a folder, which moves the folder's own last write time. NTFS writes
/// no record for the folder itself, so its date is re-read whenever a record with one of these names it.
const REASONS_NAME_CHANGE: u32 = REASON_FILE_CREATE
    | REASON_FILE_DELETE
    | REASON_RENAME_OLD_NAME
    | REASON_RENAME_NEW_NAME
    | REASON_HARD_LINK_CHANGE;

/// What the follower reads from the volume, so the logic here runs against a fake in tests.
pub trait VolumeState {
    /// The file's record as it is now, with names from its extension records too. None when the file is gone
    /// or its record holds another file (its sequence number moved on).
    fn record(&mut self, reference: u64) -> Result<Option<Record>>;
    /// File references of a folder's children on disk.
    fn children(&mut self, folder: u64) -> Result<Vec<u64>>;
    /// The file reference of whatever holds this name in the folder with this reference now. Looked up
    /// by the folder's reference, not a path, so a swapped ancestor can't redirect the lookup.
    fn holder(&mut self, parent: u64, name: &str) -> Option<u64>;
    /// A folder's last write time now. Its record's date by default.
    fn modified(&mut self, reference: u64) -> Option<u64> {
        self.record(reference)
            .ok()
            .flatten()
            .and_then(|r| r.modified)
    }
}

/// Counts of what applying changes did, for the host's status and the reports.
#[derive(Clone, Debug, Default)]
pub struct ApplyStats {
    pub groups: u64,
    /// Volume reads that the prefetch missed, made while the write lock was held.
    pub reads_under_lock: u64,
    pub files_added: u64,
    pub files_removed: u64,
    pub dates_changed: u64,
    pub sizes_changed: u64,
    pub folders_added: u64,
    pub folders_removed: u64,
    pub folders_moved: u64,
    /// Folders whose contents were walked on disk because they appeared from outside the index.
    pub folders_walked: u64,
    /// Removals skipped because another file holds the name now.
    pub kept_for_holder: u64,
    /// Folder moves into their own subtree that re-reading the folders between couldn't resolve.
    pub unresolved_moves: u64,
    pub errors: u64,
    pub last_error: Option<String>,
}

/// Attempts (the first included) a change gets before the follower stops retrying it and rebuilds instead.
/// A failure is usually transient (a file busy or deleted mid-read, a cancelled call), so one more pass fixes
/// it; one that keeps failing means the store can't be repaired by replaying this change.
pub const MAX_APPLY_ATTEMPTS: u32 = 3;

/// Changes that failed to apply, kept to be applied again before the next batch. Applying a change re-reads
/// the file as it is now, so a late retry converges on the disk's state like any replay does.
#[derive(Clone, Debug, Default)]
pub struct Retries {
    /// Each failed group with the number of attempts it has used.
    failed: Vec<(Group, u32)>,
}

impl Retries {
    pub fn is_empty(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn len(&self) -> usize {
        self.failed.len()
    }

    /// Forget the failures, once a rebuild has made the store right without them.
    pub fn clear(&mut self) {
        self.failed.clear();
    }

    /// The failures a rebuild's catch-up left, handed to the live follower with fresh attempts: the new store
    /// misses them until they apply, so they are retried like any failed change instead of being dropped.
    pub fn carried_over(mut self) -> Self {
        for (_, used) in &mut self.failed {
            *used = 0;
        }
        self
    }

    /// Apply the earlier failures, then `new`. Groups that fail again are kept with one more attempt used.
    /// Returns true when one of them has now used all `MAX_APPLY_ATTEMPTS`: the caller must rebuild.
    pub fn apply<V: VolumeState>(
        &mut self,
        store: &mut Store,
        excludes: &Excludes,
        volume: &mut V,
        stats: &mut ApplyStats,
        new: Vec<Group>,
    ) -> bool {
        let pending = self.begin(new);
        self.apply_chunk(store, excludes, volume, stats, &pending)
    }

    /// Take the earlier failures out, followed by `new`, each with the attempts it has used. The caller applies
    /// them in slices with `apply_chunk`, which puts the ones that fail again back.
    pub fn begin(&mut self, new: Vec<Group>) -> Vec<(Group, u32)> {
        let mut pending = std::mem::take(&mut self.failed);
        pending.extend(new.into_iter().map(|group| (group, 0)));
        pending
    }

    /// Apply one slice of what `begin` returned. Returns true when a failed group has used all its attempts.
    pub fn apply_chunk<V: VolumeState>(
        &mut self,
        store: &mut Store,
        excludes: &Excludes,
        volume: &mut V,
        stats: &mut ApplyStats,
        chunk: &[(Group, u32)],
    ) -> bool {
        let groups: Vec<Group> = chunk.iter().map(|(group, _)| group.clone()).collect();
        let mut exhausted = false;
        for index in Applier::new(store, excludes, volume, stats).apply_all(&groups) {
            let used = chunk[index].1 + 1;
            exhausted |= used >= MAX_APPLY_ATTEMPTS;
            self.failed.push((groups[index].clone(), used));
        }
        exhausted
    }
}

/// What a slice of groups needs from the volume, read before the store's write lock is taken. The follower is
/// the only writer, so reading under a read lock (which only the follower's own write waits for) stalls no
/// query, and `Prefetched` then answers `Applier`'s reads from it. Anything it didn't gather is read live,
/// under the lock, as before: the gather is a guess at what `apply` will ask, never a promise, so a wrong
/// guess costs time and not correctness. The reads are a moment older than they would have been, which a
/// replay absorbs the same way it absorbs the journal read being older.
#[derive(Default)]
pub struct Gathered {
    records: HashMap<u64, Result<Option<Record>, String>>,
    children: HashMap<u64, Result<Vec<u64>, String>>,
    modified: HashMap<u64, Option<u64>>,
    holders: HashMap<(u64, String), Option<u64>>,
}

/// Read what `groups` will need: each group's record, the dates of the folders it touches, the holder of each
/// name it removes, and the contents of any folder it adds that the store doesn't have yet (the walk).
pub fn gather<'g, V: VolumeState>(
    volume: &mut V,
    store: &Store,
    excludes: &Excludes,
    groups: impl IntoIterator<Item = &'g Group>,
) -> Gathered {
    let mut gatherer = Gatherer {
        gathered: Gathered::default(),
        volume,
        store,
        excludes,
    };
    for group in groups {
        gatherer.group(group);
    }
    gatherer.gathered
}

struct Gatherer<'a, V: VolumeState> {
    gathered: Gathered,
    volume: &'a mut V,
    store: &'a Store,
    excludes: &'a Excludes,
}

impl<V: VolumeState> Gatherer<'_, V> {
    /// The record, read once. None when it failed (the failure is cached for `apply` to hit) or is gone.
    fn record(&mut self, reference: u64) -> Option<Record> {
        if !self.gathered.records.contains_key(&reference) {
            let read = self.volume.record(reference).map_err(|e| format!("{e:#}"));
            self.gathered.records.insert(reference, read);
        }
        self.gathered.records[&reference].clone().ok().flatten()
    }

    fn children(&mut self, folder: u64) -> Option<Vec<u64>> {
        if !self.gathered.children.contains_key(&folder) {
            let read = self.volume.children(folder).map_err(|e| format!("{e:#}"));
            self.gathered.children.insert(folder, read);
        }
        self.gathered.children[&folder].clone().ok()
    }

    /// The date of the indexed folder holding record `record`, which `finish` re-reads if the group touched it.
    fn folder_date(&mut self, record: u64) {
        let Some(slot) = self.store.folder_slot_by_record(record) else {
            return;
        };
        self.date_of(self.store.folder_reference(slot));
    }

    /// The date of the folder with this file reference, read once.
    fn date_of(&mut self, reference: u64) {
        if !self.gathered.modified.contains_key(&reference) {
            let modified = self.volume.modified(reference);
            self.gathered.modified.insert(reference, modified);
        }
    }

    /// Who holds `name` in the indexed folder with record `parent`, and that holder's record, as `remove_name`
    /// will ask when the store has the entry.
    fn holder(&mut self, parent: u64, name: &str) {
        let Some(slot) = self.store.folder_slot_by_record(mft::record_number(parent)) else {
            return;
        };
        if self.store.find(false, slot, name).is_none() {
            return;
        }
        let key = (self.store.folder_reference(slot), name.to_string());
        if self.gathered.holders.contains_key(&key) {
            return;
        }
        let holder = self.volume.holder(key.0, name);
        self.gathered.holders.insert(key, holder);
        if let Some(holder) = holder {
            self.record(holder);
        }
    }

    fn group(&mut self, group: &Group) {
        let number = mft::record_number(group.file);
        if number < FIRST_USER_RECORD as u64 && number != ROOT_RECORD as u64 {
            return;
        }
        if group.reason & REASONS_NAME_CHANGE != 0 {
            for (parent, _) in &group.names {
                self.folder_date(mft::record_number(*parent));
            }
        }
        if let Some(slot) = self.store.folder_slot(group.file)
            && self.store.folder_parent(slot) != NONE
        {
            let parent = self.store.folder_reference(self.store.folder_parent(slot));
            self.folder_date(mft::record_number(parent));
        }
        let state = self.record(group.file);
        if matches!(self.gathered.records.get(&group.file), Some(Err(_))) {
            // `apply` will hit the cached failure and the group will be retried; nothing else to gather.
            return;
        }
        match &state {
            None => {
                if group.attributes & ATTRIBUTE_DIRECTORY == 0 {
                    for (parent, name) in &group.names {
                        self.holder(*parent, name);
                    }
                }
            }
            Some(state) if state.is_directory => self.walk(group.file, state),
            Some(state) => {
                for name in &state.names {
                    self.folder_date(name.parent);
                }
                for (parent, name) in &group.names {
                    let kept = state
                        .names
                        .iter()
                        .any(|n| n.parent == mft::record_number(*parent) && n.name == *name);
                    if !kept {
                        self.holder(*parent, name);
                    }
                }
            }
        }
    }

    /// Read a folder the store doesn't have, and what is under it, when `place_folder` will add it. Folders
    /// under an excluded name are left for a live read in case `apply` decides differently.
    fn walk(&mut self, reference: u64, state: &Record) {
        if self.store.folder_slot(reference).is_some() {
            return;
        }
        let Some(name) = state.names.first() else {
            return;
        };
        let Some(parent) = self.store.folder_slot_by_record(name.parent) else {
            return;
        };
        let parent_path = self.store.folder_path(parent);
        if folder_excluded(self.excludes, &parent_path, &name.name) {
            return;
        }
        let mut queue = VecDeque::from([(
            reference,
            format!("{}\\{}", parent_path.trim_end_matches('\\'), name.name),
        )]);
        while let Some((folder, path)) = queue.pop_front() {
            if self.gathered.records.len() >= PREFETCH_RECORD_CAP {
                return;
            }
            // Adding the folder's files touches it, and `finish` then re-reads its date.
            self.date_of(folder);
            let Some(children) = self.children(folder) else {
                continue;
            };
            for child in children {
                let Some(state) = self.record(child) else {
                    continue;
                };
                if state.is_directory
                    && let Some(name) = state.names.first()
                    && !folder_excluded(self.excludes, &path, &name.name)
                {
                    queue.push_back((child, format!("{path}\\{}", name.name)));
                }
            }
        }
    }
}

/// A volume whose reads come from what `gather` read, and from `volume` for anything it missed.
pub struct Prefetched<'a, V: VolumeState> {
    gathered: Gathered,
    volume: &'a mut V,
    /// Reads that went to `volume`: each is disk time under the write lock.
    pub live_reads: u64,
}

impl<'a, V: VolumeState> Prefetched<'a, V> {
    pub fn new(gathered: Gathered, volume: &'a mut V) -> Self {
        Self {
            gathered,
            volume,
            live_reads: 0,
        }
    }
}

impl<V: VolumeState> VolumeState for Prefetched<'_, V> {
    fn record(&mut self, reference: u64) -> Result<Option<Record>> {
        if let Some(read) = self.gathered.records.get(&reference) {
            return read.clone().map_err(|e| anyhow::anyhow!(e));
        }
        self.live_reads += 1;
        self.volume.record(reference)
    }

    fn children(&mut self, folder: u64) -> Result<Vec<u64>> {
        if let Some(read) = self.gathered.children.get(&folder) {
            return read.clone().map_err(|e| anyhow::anyhow!(e));
        }
        self.live_reads += 1;
        self.volume.children(folder)
    }

    fn holder(&mut self, parent: u64, name: &str) -> Option<u64> {
        if let Some(&holder) = self.gathered.holders.get(&(parent, name.to_string())) {
            return holder;
        }
        self.live_reads += 1;
        self.volume.holder(parent, name)
    }

    fn modified(&mut self, reference: u64) -> Option<u64> {
        if let Some(&modified) = self.gathered.modified.get(&reference) {
            return modified;
        }
        self.live_reads += 1;
        self.volume.modified(reference)
    }
}

/// Where a folder record put the folder.
enum Placed {
    /// It wasn't indexed before and now is: its contents have to be walked.
    Added,
    Kept,
    Gone,
}

/// One batch of changes applied to a store.
pub struct Applier<'a, V: VolumeState> {
    store: &'a mut Store,
    excludes: &'a Excludes,
    volume: &'a mut V,
    stats: &'a mut ApplyStats,
    /// Folders whose list of children changed: their own dates moved too, which NTFS records no change for,
    /// so they are re-read once at the end of the batch.
    touched: HashSet<u64>,
    /// Guards the move-into-child repair against recursing into itself.
    repairing: bool,
}

impl<'a, V: VolumeState> Applier<'a, V> {
    pub fn new(
        store: &'a mut Store,
        excludes: &'a Excludes,
        volume: &'a mut V,
        stats: &'a mut ApplyStats,
    ) -> Self {
        Self {
            store,
            excludes,
            volume,
            stats,
            touched: HashSet::new(),
            repairing: false,
        }
    }

    /// Apply a batch, then refresh the touched folders' dates and settle the store for queries.
    /// Returns the positions in `groups` of the groups that failed. Each is a change the store doesn't hold
    /// now; `Retries` keeps them for another try.
    pub fn apply_all(mut self, groups: &[Group]) -> Vec<usize> {
        let mut failed = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            self.stats.groups += 1;
            if let Err(e) = self.apply(group) {
                self.stats.errors += 1;
                self.stats.last_error = Some(format!("{:#x}: {e:#}", group.file));
                failed.push(index);
            }
        }
        self.finish();
        failed
    }

    fn finish(mut self) {
        for reference in std::mem::take(&mut self.touched) {
            let Some(slot) = self.store.folder_slot(reference) else {
                continue;
            };
            if let Some(modified) = self.volume.modified(reference) {
                let id = self.store.folders[slot as usize];
                if self.store.entry(id).filetime() != modified {
                    self.store.set_modified(id, modified);
                    self.stats.dates_changed += 1;
                }
            }
        }
        self.store.settle();
    }

    fn touch(&mut self, slot: u32) {
        if slot != NONE {
            self.touched.insert(self.store.folder_reference(slot));
        }
    }

    fn apply(&mut self, group: &Group) -> Result<()> {
        let record = mft::record_number(group.file);
        if record < FIRST_USER_RECORD as u64 && record != ROOT_RECORD as u64 {
            return Ok(());
        }
        if group.reason & REASONS_NAME_CHANGE != 0 {
            for (parent, _) in &group.names {
                if let Some(slot) = self
                    .store
                    .folder_slot_by_record(mft::record_number(*parent))
                {
                    self.touch(slot);
                }
            }
        }
        match self.volume.record(group.file)? {
            None => self.gone(group),
            Some(state) if state.is_directory => {
                if let Placed::Added = self.place_folder(group.file, &state)? {
                    self.walk_or_undo(group.file)?;
                }
                Ok(())
            }
            Some(state) => {
                self.drop_stale_folder(group.file);
                self.file(group.file, &state, &group.names)
            }
        }
    }

    /// Remove a folder the store still has in this record under an older sequence: the folder was deleted and
    /// the record reused, and its delete record was never seen (it predates the `$MFT` read or a rebuild).
    fn drop_stale_folder(&mut self, reference: u64) {
        if self.store.folder_slot(reference).is_none()
            && let Some(stale) = self
                .store
                .folder_slot_by_record(mft::record_number(reference))
        {
            self.touch(self.store.folder_parent(stale));
            self.store.remove_folder(stale);
            self.stats.folders_removed += 1;
        }
    }

    /// The file or folder no longer exists.
    fn gone(&mut self, group: &Group) -> Result<()> {
        if let Some(slot) = self.store.folder_slot(group.file) {
            self.touch(self.store.folder_parent(slot));
            self.store.remove_folder(slot);
            self.stats.folders_removed += 1;
        } else if group.attributes & ATTRIBUTE_DIRECTORY == 0 {
            for (parent, name) in &group.names {
                self.remove_name(*parent, name, group.file)?;
            }
        }
        Ok(())
    }

    /// Reconcile a file's names: drop the ones the records mentioned that it lost, and add or refresh every
    /// name it has under an indexed folder (hard links share one date).
    fn file(&mut self, reference: u64, state: &Record, mentioned: &[(u64, String)]) -> Result<()> {
        let has = |parent: u64, name: &str| {
            state
                .names
                .iter()
                .any(|n| n.parent == mft::record_number(parent) && n.name == name)
        };
        for (parent, name) in mentioned {
            if !has(*parent, name) {
                self.remove_name(*parent, name, reference)?;
            }
        }
        let modified = state.modified.unwrap_or(0);
        let size = state.size.unwrap_or(0);
        for name in &state.names {
            let Some(slot) = self.store.folder_slot_by_record(name.parent) else {
                continue;
            };
            match self.store.find(false, slot, &name.name) {
                Some(id) => {
                    if self.store.entry(id).filetime() != modified {
                        self.store.set_modified(id, modified);
                        self.stats.dates_changed += 1;
                    }
                    if self.store.size(id) != size {
                        self.store.set_size(id, size);
                        self.stats.sizes_changed += 1;
                    }
                }
                None => {
                    self.store.insert_file(slot, &name.name, modified, size)?;
                    self.stats.files_added += 1;
                    self.touch(slot);
                }
            }
        }
        Ok(())
    }

    /// Remove the file entry (parent, name) unless another file holds that exact name now.
    fn remove_name(&mut self, parent: u64, name: &str, reference: u64) -> Result<()> {
        let Some(slot) = self.store.folder_slot_by_record(mft::record_number(parent)) else {
            return Ok(());
        };
        let Some(id) = self.store.find(false, slot, name) else {
            return Ok(());
        };
        if let Some(holder) = self.volume.holder(self.store.folder_reference(slot), name)
            && holder != reference
            && let Some(other) = self.volume.record(holder)?
            && !other.is_directory
            && other
                .names
                .iter()
                .any(|n| n.parent == mft::record_number(parent) && n.name == name)
        {
            self.stats.kept_for_holder += 1;
            return Ok(());
        }
        self.store.remove_file(id);
        self.stats.files_removed += 1;
        self.touch(slot);
        Ok(())
    }

    /// Put a folder where its record says: add it, move or rename it with its subtree, or drop it when it left
    /// the indexed tree (into an excluded folder, or under an excluded name). A folder that stays takes its
    /// record's security ID, which a descriptor change replaces (`serve::visible`).
    fn place_folder(&mut self, reference: u64, state: &Record) -> Result<Placed> {
        let placed = self.place_folder_slot(reference, state)?;
        if let Some(slot) = self.store.folder_slot(reference) {
            self.store
                .set_folder_security(slot, state.security.unwrap_or(0));
        }
        Ok(placed)
    }

    fn place_folder_slot(&mut self, reference: u64, state: &Record) -> Result<Placed> {
        let record = mft::record_number(reference);
        let modified = state.modified.unwrap_or(0);
        if record == ROOT_RECORD as u64 {
            if let Some(slot) = self.store.folder_slot_by_record(record) {
                let id = self.store.folders[slot as usize];
                self.store.set_modified(id, modified);
            }
            return Ok(Placed::Kept);
        }
        self.drop_stale_folder(reference);
        let existing = self.store.folder_slot(reference);
        let target = state.names.first().and_then(|name| {
            let parent = self.store.folder_slot_by_record(name.parent)?;
            let excluded =
                folder_excluded(self.excludes, &self.store.folder_path(parent), &name.name);
            (!excluded).then_some((parent, name.name.as_str()))
        });
        match (existing, target) {
            (None, None) => Ok(Placed::Gone),
            (None, Some((parent, name))) => {
                self.store.add_folder(parent, name, reference, modified)?;
                self.stats.folders_added += 1;
                self.touch(parent);
                Ok(Placed::Added)
            }
            (Some(slot), None) => {
                self.touch(self.store.folder_parent(slot));
                self.store.remove_folder(slot);
                self.stats.folders_removed += 1;
                Ok(Placed::Gone)
            }
            (Some(slot), Some((parent, name))) => {
                let id = self.store.folders[slot as usize];
                if self.store.folder_parent(slot) == parent
                    && self.store.name(&self.store.entry(id)) == name
                {
                    if self.store.entry(id).filetime() != modified {
                        self.store.set_modified(id, modified);
                        self.stats.dates_changed += 1;
                    }
                    return Ok(Placed::Kept);
                }
                if self.store.is_within(parent, slot) {
                    return self.place_after_repair(reference, state, slot, parent);
                }
                self.move_folder(slot, parent, name, modified)?;
                Ok(Placed::Kept)
            }
        }
    }

    /// The store still has a folder's new parent inside the folder, so a folder between them moved out and
    /// its record hasn't been read yet (or was never seen). Place those folders from their records first, then
    /// place this one again: the repair gave the moved folders fresh slots.
    fn place_after_repair(
        &mut self,
        reference: u64,
        state: &Record,
        slot: u32,
        parent: u32,
    ) -> Result<Placed> {
        if self.repairing {
            self.stats.unresolved_moves += 1;
            anyhow::bail!(MoveIntoChild);
        }
        self.repair_chain(parent, slot)?;
        self.repairing = true;
        let placed = self.place_folder(reference, state);
        self.repairing = false;
        placed
    }

    fn move_folder(&mut self, slot: u32, parent: u32, name: &str, modified: u64) -> Result<()> {
        let old_path = fold(&self.store.folder_path(slot));
        self.touch(self.store.folder_parent(slot));
        self.touch(parent);
        let moved = self
            .store
            .move_folder(slot, parent, name, modified, self.excludes)?;
        self.stats.folders_moved += 1;
        if self.excludes.may_exclude_below(&old_path) {
            // A full-path pattern may have hidden folders under the old location that the new one doesn't.
            for &slot in &moved {
                if let Err(e) = self.uncover(slot) {
                    // The move is done, so a retry of this group wouldn't uncover again. Drop the moved
                    // folder instead: the retry then finds it absent and walks it whole.
                    self.store.remove_folder(moved[0]);
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Re-place every folder on the store's chain from `from` up to (not including) `stop` from its current
    /// record. The caller has checked that no repair is running.
    fn repair_chain(&mut self, from: u32, stop: u32) -> Result<()> {
        self.repairing = true;
        let mut chain = Vec::new();
        let mut slot = from;
        while slot != stop && slot != NONE {
            chain.push(self.store.folder_reference(slot));
            slot = self.store.folder_parent(slot);
        }
        let mut result = Ok(());
        for reference in chain.into_iter().rev() {
            match self.volume.record(reference) {
                Ok(Some(state)) if state.is_directory => {
                    if let Err(e) = self.place_folder(reference, &state) {
                        result = Err(e);
                        break;
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        self.repairing = false;
        result
    }

    /// `walk` a folder `place_folder` just added. When the walk fails partway, the folder goes out of the store
    /// again, so the group's retry places it as new and walks it whole; left in, it would count as already
    /// placed and its unlisted children would stay missing.
    fn walk_or_undo(&mut self, reference: u64) -> Result<()> {
        let walked = self.walk(reference);
        if walked.is_err()
            && let Some(slot) = self.store.folder_slot(reference)
        {
            self.touch(self.store.folder_parent(slot));
            self.store.remove_folder(slot);
            self.stats.folders_removed += 1;
        }
        walked
    }

    /// Add whatever a newly indexed folder holds on disk, breadth first.
    fn walk(&mut self, reference: u64) -> Result<()> {
        let mut queue = VecDeque::from([reference]);
        while let Some(folder) = queue.pop_front() {
            self.stats.folders_walked += 1;
            for child in self.volume.children(folder)? {
                let Some(state) = self.volume.record(child)? else {
                    continue;
                };
                if state.is_directory {
                    if let Placed::Added = self.place_folder(child, &state)? {
                        queue.push_back(child);
                    }
                } else {
                    self.file(child, &state, &[])?;
                }
            }
        }
        Ok(())
    }

    /// Add child folders of a moved folder that a full-path exclusion hid at its old location.
    fn uncover(&mut self, slot: u32) -> Result<()> {
        let reference = self.store.folder_reference(slot);
        for child in self.volume.children(reference)? {
            if self.store.folder_slot(child).is_some() {
                continue;
            }
            if let Some(state) = self.volume.record(child)?
                && state.is_directory
                && let Placed::Added = self.place_folder(child, &state)?
            {
                self.walk_or_undo(child)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[path = "apply/health_bench.rs"]
mod health_bench;
