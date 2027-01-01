//! Removable media are enumerated by the signed-in user. The service, its journal
//! and its saved index never see these names. A popup owns one short-lived snapshot.
use crate::{
    Candidate, DIRECTORY_ATTRIBUTE,
    everything::Order,
    names,
    search::{Clock, Kind, Role, Search},
};
use std::{path::Path, time::UNIX_EPOCH};

#[cfg(windows)]
mod volumes;

/// Enough for tens of thousands of ordinary paths without keeping an unbounded tree
/// in the resident. Shares are divided among drives so the first cannot crowd out the last.
const BUDGET: usize = 8 * 1024 * 1024;
/// Win32 hidden, system, reparse point and offline. Don't follow links or cloud placeholders.
const OMIT: u32 = 0x2 | 0x4 | 0x400 | 0x1000;

/// Use the native index's ordinary-term rules. Wildcards still go through Search::keeps,
/// and extension chips compare the original suffix, so an accent cannot change file type.
pub fn fold(text: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(char::to_lowercase)
        .collect()
}

#[derive(Debug)]
struct Entry {
    path: Box<str>,
    folded: Box<str>,
    size: u64,
    modified: Option<u64>,
    attributes: u32,
}

impl Entry {
    fn directory(&self) -> bool {
        self.attributes & DIRECTORY_ATTRIBUTE != 0
    }

    fn name(path: &str) -> &str {
        path.rsplit('\\').next().unwrap_or(path)
    }

    fn matches(&self, search: &Search, terms: &[(Role, String)], clock: &Clock) -> bool {
        if search
            .size
            .is_some_and(|range| self.directory() || !(range.min..=range.max).contains(&self.size))
        {
            return false;
        }
        let name = Self::name(&self.folded);
        match search.kind {
            Some(Kind::Folders) if !self.directory() => return false,
            Some(Kind::Extensions(exts))
                if self.directory()
                    || !Self::name(&self.path)
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| {
                            exts.iter().any(|e| e.eq_ignore_ascii_case(ext))
                        }) =>
            {
                return false;
            }
            _ => {}
        }
        terms.iter().all(|(role, text)| match role {
            Role::Excluded => !self.folded.contains(text),
            Role::Name if !text.contains('\\') => name.contains(text),
            _ => self.folded.contains(text),
        }) && search.keeps(&self.path, self.modified, clock)
    }

    fn candidate(&self) -> Candidate {
        Candidate {
            path: self.path.to_string(),
            name: Self::name(&self.path).to_owned(),
            modified: self.modified,
            attributes: self.attributes,
            run_count: 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct Catalog {
    entries: Vec<Entry>,
    partial: bool,
}

impl Catalog {
    /// Call on a background thread. A cancelled or replaced disk never publishes its rows.
    #[cfg(windows)]
    pub fn scan(folder: Option<&Path>, cancelled: impl Fn() -> bool) -> Self {
        use std::path::{Component, Prefix};
        // A folder chip cannot match another drive. In particular, never walk a
        // USB disk in response to a search scoped to an internal or network folder.
        let only = match folder.map(|p| p.components().next()) {
            None => None,
            Some(Some(Component::Prefix(p))) => match p.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    Some(letter.to_ascii_uppercase())
                }
                _ => return Self::default(),
            },
            _ => return Self::default(),
        };
        let drives = volumes::attached(only);
        let mut catalog = Self::default();
        let mut remaining = BUDGET;
        for (i, drive) in drives.iter().enumerate() {
            if cancelled() {
                return Self::default();
            }
            let share = remaining / (drives.len() - i);
            let prefix = format!("{}:\\", char::from(drive.letter));
            // Walk the volume GUID, never a drive letter that can be reassigned mid-walk.
            let used = catalog.walk(Path::new(&drive.root), &prefix, share, &cancelled);
            if cancelled() {
                return Self::default();
            }
            remaining -= used;
        }
        // Check the first drive again after the last walk too. Unlike the popup,
        // a one-shot CLI search gets no device-change messages.
        for drive in &drives {
            if cancelled() {
                return Self::default();
            }
            if !volumes::still_attached(drive) {
                catalog.discard(drive.letter);
            }
        }
        catalog
    }

    fn discard(&mut self, letter: u8) {
        self.entries
            .retain(|e| e.path.as_bytes().first() != Some(&letter));
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && !self.partial
    }

    /// Used once on close so the resident does not remember a selection on a removed disk.
    pub fn contains_drive(&self, path: &str) -> bool {
        self.entries.iter().any(|entry| {
            entry.path.get(..2).is_some_and(|drive| {
                path.get(..2)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(drive))
            })
        })
    }

    pub fn partial(&self) -> bool {
        self.partial
    }

    /// Breadth-first. The rows themselves are the directory queue, so neither recursion
    /// nor a second collection of paths grows with directory depth or width.
    fn walk(
        &mut self,
        root: &Path,
        prefix: &str,
        budget: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> usize {
        let mut next = self.entries.len();
        let mut used = 0;
        let mut relative = String::new();
        loop {
            if cancelled() {
                break;
            }
            let dir = root.join(names::to_os(&relative));
            if let Ok(iter) = std::fs::read_dir(&dir) {
                for item in iter {
                    if cancelled() {
                        return used;
                    }
                    let Ok(item) = item else { continue };
                    let Ok(meta) = item.metadata() else { continue };
                    #[cfg(windows)]
                    let attributes = {
                        use std::os::windows::fs::MetadataExt;
                        meta.file_attributes()
                    };
                    #[cfg(not(windows))]
                    let attributes = if meta.is_symlink() {
                        OMIT
                    } else if meta.is_dir() {
                        DIRECTORY_ATTRIBUTE
                    } else {
                        0
                    };
                    if attributes & OMIT != 0 {
                        continue;
                    }
                    let name = names::from_os(Path::new(&item.file_name()));
                    let path = format!("{prefix}{relative}{name}");
                    let folded = fold(&path);
                    // Charge for spare Vec capacity and two string allocation headers as well.
                    let cost =
                        2 * size_of::<Entry>() + 4 * size_of::<usize>() + path.len() + folded.len();
                    if used + cost > budget {
                        self.partial = true;
                        return used;
                    }
                    used += cost;
                    self.entries.push(Entry {
                        path: path.into_boxed_str(),
                        folded: folded.into_boxed_str(),
                        size: meta.len(),
                        modified: meta
                            .modified()
                            .ok()
                            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs()),
                        attributes,
                    });
                }
            }
            let Some(offset) = self.entries[next..].iter().position(Entry::directory) else {
                break;
            };
            next += offset;
            relative = format!("{}\\", &self.entries[next].path[prefix.len()..]);
            next += 1;
        }
        used
    }

    /// Keep both sources in the original candidate budget. Preserve the native prefix
    /// when a broad query fills the pool, leaving room only for actual media matches.
    pub(crate) fn include(
        &self,
        files: &mut Vec<Candidate>,
        search: &Search,
        clock: &Clock,
        order: Order,
        cap: usize,
    ) -> bool {
        let terms: Vec<_> = search
            .terms
            .iter()
            .map(|t| (t.role, fold(&t.text)))
            .collect();
        let mut hits: Vec<_> = self
            .entries
            .iter()
            .filter(|e| e.matches(search, &terms, clock))
            .collect();
        if hits.is_empty() {
            return self.partial;
        }
        let by_order = |a: &&Entry, b: &&Entry| {
            match order {
                Order::Name => Entry::name(&a.folded).cmp(Entry::name(&b.folded)),
                Order::RecentFirst => b.modified.cmp(&a.modified),
            }
            .then_with(|| a.path.cmp(&b.path))
        };
        let truncated = self.partial || hits.len() + files.len() > cap;
        // Share a full pool equally. Either source may use the other's vacant places.
        let room = cap.saturating_sub(files.len()).max(cap / 2);
        if hits.len() > room {
            hits.select_nth_unstable_by(room, by_order);
            hits.truncate(room);
        }
        files.truncate(cap - hits.len());
        files.extend(hits.into_iter().map(Entry::candidate));
        truncated
    }
}

#[cfg(test)]
mod tests;
