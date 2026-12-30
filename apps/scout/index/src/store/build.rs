//! Building a `Store` from a full `$MFT` read: `Builder` collects every record's names, then `finish` walks the
//! tree from the root, drops excluded folders, and lays the entries out in Everything's name order.
use super::*;
use crate::{base::Sizes, exclude::Excludes};

/// One name of a record, as read from the MFT.
#[derive(Clone, Copy)]
struct Link {
    record: u32,
    parent: u32,
    start: u32,
    len: u16,
}

/// Collects records while the MFT is read, then builds the `Store`.
#[derive(Default)]
pub struct Builder {
    names: Vec<u8>,
    links: Vec<Link>,
    /// By record number: FILETIME of the last write (0 when unknown).
    record_modified: Vec<u64>,
    /// By record number: the unnamed stream's size (0 when unknown), at 4 bytes a record like the base's column.
    record_size: Sizes,
    /// By record number: whether it is a directory.
    record_directory: Vec<bool>,
    /// By record number: its sequence number, which with the record number makes its file reference.
    record_sequence: Vec<u16>,
    /// By record number: its security ID (0 when unknown), kept for folders (`Store::folder_security`).
    record_security: Vec<u32>,
}

/// What a build kept and dropped, for the oracle's report.
#[derive(Debug, Default, Clone)]
pub struct BuildStats {
    pub records_with_names: u64,
    pub links: u64,
    pub entries: u64,
    pub folders: u64,
    /// Folders dropped by the exclude rules, with everything under them.
    pub excluded_folders: u64,
    /// Names not stored: excluded subtrees, the root's own `.`, orphans whose parent chain doesn't reach the
    /// root, and a second file under the same name in the same folder (`$MFT` read during a replace).
    pub dropped_names: u64,
}

impl Builder {
    pub fn with_capacity(records: usize) -> Self {
        Self {
            names: Vec::with_capacity(records * 24),
            links: Vec::with_capacity(records + records / 8),
            record_modified: vec![0; records],
            record_size: {
                let mut sizes = Sizes::with_capacity(records);
                sizes.resize(records);
                sizes
            },
            record_directory: vec![false; records],
            record_sequence: vec![0; records],
            record_security: vec![0; records],
        }
    }

    pub fn add(&mut self, number: u64, record: mft::Record) -> Result<()> {
        let owner = record.base.unwrap_or(number);
        let owner = u32::try_from(owner).ok().filter(|&n| n != NONE);
        ensure!(
            owner.is_some(),
            "record number {number} overflows the index"
        );
        let owner = owner.unwrap_or_default();
        if owner < FIRST_USER_RECORD && owner != ROOT_RECORD {
            return Ok(());
        }
        let slot = owner as usize;
        if slot >= self.record_modified.len() {
            self.record_modified.resize(slot + 1, 0);
            self.record_size.resize(slot + 1);
            self.record_directory.resize(slot + 1, false);
            self.record_sequence.resize(slot + 1, 0);
            self.record_security.resize(slot + 1, 0);
        }
        if record.base.is_none() {
            self.record_modified[slot] = record.modified.unwrap_or(0);
            self.record_directory[slot] = record.is_directory;
            self.record_sequence[slot] = record.sequence;
            self.record_security[slot] = record.security.unwrap_or(0);
        }
        // A fragmented file's first `$DATA` extent, which carries its size, may sit in an extension record.
        if let Some(size) = record.size {
            self.record_size.set(slot, size);
        }
        for name in record.names {
            let Ok(parent) = u32::try_from(name.parent) else {
                continue;
            };
            let len = u16::try_from(name.name.len())?;
            let start = u32::try_from(self.names.len())?;
            self.names.extend_from_slice(name.name.as_bytes());
            self.links.push(Link {
                record: owner,
                parent,
                start,
                len,
            });
        }
        Ok(())
    }

    fn link_name(&self, link: &Link) -> &[u8] {
        &self.names[link.start as usize..link.start as usize + link.len as usize]
    }

    /// Build the tree from the root, dropping excluded folders, then lay entries out in name order.
    pub fn finish(self, volume: &str, excludes: &Excludes) -> Result<(Store, BuildStats)> {
        let records = self.record_directory.len();
        let mut stats = BuildStats {
            records_with_names: self
                .links
                .iter()
                .map(|l| l.record)
                .collect::<std::collections::HashSet<_>>()
                .len() as u64,
            links: self.links.len() as u64,
            ..Default::default()
        };
        let is_dir = |record: u32| {
            self.record_directory
                .get(record as usize)
                .copied()
                .unwrap_or(false)
        };

        // A directory has one name; its link carries the name the tree uses.
        let mut dir_link = vec![NONE; records];
        for (i, link) in self.links.iter().enumerate() {
            if is_dir(link.record)
                && link.record != link.parent
                && dir_link[link.record as usize] == NONE
            {
                dir_link[link.record as usize] = i as u32;
            }
        }
        let counts_child = |i: usize, link: &Link| {
            link.record != link.parent
                && (link.parent as usize) < records
                && (!is_dir(link.record) || dir_link[link.record as usize] == i as u32)
        };
        // Children of each directory record, as a compressed sparse row table of link indices.
        let mut child_start = vec![0u32; records + 1];
        for (i, link) in self.links.iter().enumerate() {
            if counts_child(i, link) {
                child_start[link.parent as usize + 1] += 1;
            }
        }
        for r in 0..records {
            child_start[r + 1] += child_start[r];
        }
        let mut fill = child_start.clone();
        let mut children = vec![0u32; child_start[records] as usize];
        for (i, link) in self.links.iter().enumerate() {
            if counts_child(i, link) {
                let at = &mut fill[link.parent as usize];
                children[*at as usize] = i as u32;
                *at += 1;
            }
        }
        drop(fill);
        drop(dir_link);

        // Depth-first preorder from the root, children in name order, skipping excluded folders.
        let mut folder_link = Vec::new(); // slot -> link index (NONE for the root)
        let mut folder_parent = Vec::new(); // slot -> parent slot
        let mut files: Vec<(u32, u32)> = Vec::new(); // (link, parent slot)
        let mut stack = vec![(ROOT_RECORD, NONE, NONE)]; // (record, link, parent slot)
        let mut folded_path = String::new();
        let mut child_dirs = Vec::new();
        while let Some((record, link, parent_slot)) = stack.pop() {
            let slot = folder_link.len() as u32;
            folder_link.push(link);
            folder_parent.push(parent_slot);
            child_dirs.clear();
            let range =
                child_start[record as usize] as usize..child_start[record as usize + 1] as usize;
            for &child in &children[range] {
                let child_link = &self.links[child as usize];
                if !is_dir(child_link.record) {
                    files.push((child, slot));
                    continue;
                }
                let name = String::from_utf8_lossy(self.link_name(child_link));
                let folded_name = fold::fold(&name);
                let path = excludes.has_path_patterns().then(|| {
                    folded_path.clear();
                    self.folded_folder_path(
                        volume,
                        &folder_link,
                        &folder_parent,
                        slot,
                        &mut folded_path,
                    );
                    folded_path.push('\\');
                    folded_path.push_str(&folded_name);
                    folded_path.as_str()
                });
                if excludes.excludes(&folded_name, path) {
                    stats.excluded_folders += 1;
                    continue;
                }
                child_dirs.push(child);
            }
            child_dirs.sort_by(|&a, &b| {
                compare_names(
                    self.link_name(&self.links[a as usize]),
                    self.link_name(&self.links[b as usize]),
                )
            });
            for &child in child_dirs.iter().rev() {
                stack.push((self.links[child as usize].record, child, slot));
            }
        }
        drop(children);
        drop(child_start);

        // Every kept name: folders (by slot) then files, as (name bytes, parent slot, record, folder slot).
        let root_name = volume.as_bytes();
        let kept = folder_link.len() + files.len();
        stats.folders = folder_link.len() as u64;
        stats.entries = kept as u64;
        stats.dropped_names = stats.links.saturating_sub(kept as u64 - 1);
        let name_of = |i: usize| -> &[u8] {
            if i < folder_link.len() {
                let link = folder_link[i];
                if link == NONE {
                    root_name
                } else {
                    self.link_name(&self.links[link as usize])
                }
            } else {
                self.link_name(&self.links[files[i - folder_link.len()].0 as usize])
            }
        };
        let parent_of = |i: usize| {
            if i < folder_link.len() {
                folder_parent[i]
            } else {
                files[i - folder_link.len()].1
            }
        };
        let record_of = |i: usize| {
            if i < folder_link.len() {
                let link = folder_link[i];
                if link == NONE {
                    ROOT_RECORD
                } else {
                    self.links[link as usize].record
                }
            } else {
                self.links[files[i - folder_link.len()].0 as usize].record
            }
        };
        let mut order: Vec<u32> = (0..kept as u32).collect();
        // `Store::order`, with slot numbers standing in for path order: the walk above numbered slots in path
        // order, and the root (no parent) sorts first.
        let folder_count = folder_link.len();
        order.par_sort_unstable_by(|&a, &b| {
            let (a, b) = (a as usize, b as usize);
            let (an, bn) = (name_of(a), name_of(b));
            (a >= folder_count)
                .cmp(&(b >= folder_count))
                .then_with(|| collate::compare(an, bn))
                .then_with(|| {
                    parent_of(a)
                        .wrapping_add(1)
                        .cmp(&parent_of(b).wrapping_add(1))
                })
                .then_with(|| an.cmp(bn))
        });
        // A file deleted and another created under its name while `$MFT` was read leaves two records with one
        // name in one folder. The store holds a name once per folder (edits find files by parent and name, so a
        // second copy would never be removed, and the loader rejects equal neighbours), so keep the first; the
        // journal catch-up corrects its date. Equal entries sit next to each other after the sort. Folders need
        // no such step: the follower removes a folder by its record, so the deleted copy of a folder replaced
        // during the read goes when the catch-up reaches its delete, before any save.
        let sorted = order.len();
        order.dedup_by(|later, earlier| {
            let (l, e) = (*later as usize, *earlier as usize);
            l >= folder_count
                && e >= folder_count
                && parent_of(l) == parent_of(e)
                && name_of(l) == name_of(e)
        });
        stats.entries = order.len() as u64;
        stats.dropped_names += (sorted - order.len()) as u64;

        // A name equal to the previous entry's shares its bytes (performance.md, layout step 4: a third of the
        // arena on a desktop PC), as every merge and save also lay them out (`Store::packed_names`).
        let shares_previous =
            |k: usize| k > 0 && name_of(order[k] as usize) == name_of(order[k - 1] as usize);
        let arena_bytes = (0..order.len())
            .filter(|&k| !shares_previous(k))
            .map(|k| name_of(order[k] as usize).len())
            .sum();
        let mut names = Vec::with_capacity(arena_bytes);
        let mut base = BaseBuilder::with_capacity(kept);
        let mut folders = vec![NONE; folder_link.len()];
        let mut folder_children = vec![0u32; folder_link.len()];
        for (k, &i) in order.iter().enumerate() {
            let i = i as usize;
            let name = name_of(i);
            let name_start = match base.columns.name_start.last() {
                Some(&previous) if shares_previous(k) => previous,
                _ => {
                    let start = u32::try_from(names.len())?;
                    names.extend_from_slice(name);
                    start
                }
            };
            let modified = self
                .record_modified
                .get(record_of(i) as usize)
                .copied()
                .unwrap_or(0);
            let size = match record_of(i) as usize {
                r if r < self.record_size.len() => self.record_size.get(r),
                _ => 0,
            };
            let mut flags = 0;
            if i < folder_link.len() {
                flags |= FLAG_DIRECTORY;
                folders[i] = base.len() as u32;
            }
            if name.is_ascii() {
                flags |= FLAG_ASCII;
            }
            if parent_of(i) != NONE {
                folder_children[parent_of(i) as usize] += 1;
            }
            let entry = Entry {
                name_start,
                parent: parent_of(i),
                modified_low: modified as u32,
                modified_high: (modified >> 32) as u32,
                size_low: size as u32,
                size_high: (size >> 32) as u32,
                name_len: name.len() as u16,
                flags,
            };
            base.push(&entry, name);
        }
        let base = base.finish();
        let mut folder_reference = Vec::with_capacity(folder_count);
        let mut folder_security = Vec::with_capacity(folder_count);
        let mut folder_by_record = HashMap::with_capacity(folder_count);
        for slot in 0..folder_count {
            let record = record_of(slot);
            folder_security.push(
                self.record_security
                    .get(record as usize)
                    .copied()
                    .unwrap_or(0),
            );
            let sequence = self
                .record_sequence
                .get(record as usize)
                .copied()
                .unwrap_or(0);
            folder_reference.push(mft::reference(record as u64, sequence));
            folder_by_record.insert(record, slot as u32);
        }
        let mut store = Store {
            volume: volume.to_owned(),
            names: names.into(),
            added_names: Vec::new(),
            live: base.len(),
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
            position: None,
            name_index: NameIndex::default(),
        };
        store.index_names();
        Ok((store, stats))
    }

    /// The folded full path of a folder slot during the build, from the slot tables built so far.
    fn folded_folder_path(
        &self,
        volume: &str,
        folder_link: &[u32],
        folder_parent: &[u32],
        slot: u32,
        out: &mut String,
    ) {
        let mut parts = Vec::new();
        let mut s = slot;
        while s != NONE {
            let link = folder_link[s as usize];
            parts.push(if link == NONE {
                volume.to_owned()
            } else {
                String::from_utf8_lossy(self.link_name(&self.links[link as usize])).into_owned()
            });
            s = folder_parent[s as usize];
        }
        for (i, part) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push('\\');
            }
            out.push_str(&fold::fold(part));
        }
    }
}
