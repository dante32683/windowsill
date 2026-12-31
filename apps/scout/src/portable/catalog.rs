//! One transient, read-only snapshot. Intern the parent once and keep offsets
//! into contiguous UTF-8 storage. No per-file strings survive enumeration.
use super::{Visitor, pattern::Glob};
use scout::{
    Candidate, Ranked,
    search::{Kind, Role, parse_search},
};
use std::collections::{BinaryHeap, HashMap};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

// Independent ceilings on persistent storage. The driver's work queue is separate.
const TEXT: usize = 6 * 1024 * 1024;
const FILES: usize = 32 * 1024;
const DIRS: usize = 4096;
const MAX_PATH: usize = 4096;
const MAX_NAME: usize = 1024;

#[derive(Clone, Copy, Default)]
struct Span(u32, u32);

impl Span {
    fn get(self, arena: &str) -> &str {
        &arena[self.0 as usize..self.1 as usize]
    }
}

fn put(arena: &mut String, value: &str) -> Span {
    let start = arena.len();
    // Grow geometrically up to the hard limit, without rounding 4 MiB up to 8 MiB.
    if arena.capacity() - start < value.len() {
        let target = (arena.capacity() * 2)
            .clamp(4096, TEXT)
            .max(start + value.len());
        arena.reserve_exact(target - start);
    }
    arena.push_str(value);
    Span(start as u32, arena.len() as u32)
}

fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.nfd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(char::to_lowercase)
        .collect()
}

fn label(text: &str) -> bool {
    text.len() <= MAX_NAME
        && !matches!(text.trim(), "" | "." | "..")
        && !text.contains(['\\', '/', ':'])
        && !text.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[derive(Clone, Copy)]
struct Name {
    raw: Span,
    folded: Span,
}

/// A fixed record for the hot loop. The arena holds the folded basename
/// first, then its original spelling only when different. The append-only file
/// index identifies a result across batches of this scan, even for identical labels.
struct File {
    start: u32,
    folded_len: u16,
    original_len: u16,
    size: u64,
    size_known: bool,
    parent: u16,
}

impl File {
    fn folded<'a>(&self, arena: &'a str) -> &'a str {
        let start = self.start as usize;
        &arena[start..start + self.folded_len as usize]
    }

    fn name<'a>(&self, arena: &'a str) -> &'a str {
        if self.original_len == 0 {
            return self.folded(arena);
        }
        let start = self.start as usize + self.folded_len as usize;
        &arena[start..start + self.original_len as usize]
    }

    fn size(&self) -> Option<u64> {
        self.size_known.then_some(self.size)
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    text: String,
    devices: usize,
    folders: Vec<Name>,
    // Cleared between devices. WPD object IDs are only unique within a device.
    parents: HashMap<Box<str>, u16>,
    files: Vec<File>,
    partial: bool,
    full: bool,
    pub(super) waiting: bool,
}

#[derive(Default)]
pub(crate) struct Page {
    pub(crate) rows: Vec<Ranked>,
    pub(crate) positions: Vec<usize>,
    pub(crate) matches: usize,
    pub(crate) devices: usize,
    pub(crate) partial: bool,
    pub(crate) unsupported: bool,
    pub(crate) complete: bool,
    pub(crate) waiting: bool,
}

pub(super) struct Checkpoint {
    files: usize,
    devices: usize,
    folders: usize,
    bytes: usize,
    partial: bool,
}

impl Catalog {
    pub(super) fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            files: self.len(),
            devices: self.devices,
            folders: self.folders.len(),
            bytes: self.text.len(),
            partial: self.partial,
        }
    }

    // A locked phone may expose a storage root but no files. Discard just
    // that attempt so retries cannot duplicate folders or eat the arena.
    pub(super) fn retry_empty(&mut self, start: Checkpoint) -> bool {
        if self.len() != start.files || self.full {
            return false;
        }
        self.parents.clear();
        self.devices = start.devices;
        self.folders.truncate(start.folders);
        self.text.truncate(start.bytes);
        self.partial = start.partial;
        true
    }

    pub(super) fn len(&self) -> usize {
        self.files.len()
    }
    pub(super) fn devices(&self) -> usize {
        self.devices
    }

    pub(super) fn finish(&mut self) {
        // Release enumeration-only keys before serving subsequent keystrokes.
        self.parents = HashMap::new();
        self.text.shrink_to_fit();
        self.files.shrink_to_fit();
        self.folders.shrink_to_fit();
    }

    fn room(&mut self, bytes: usize) -> bool {
        if bytes > TEXT - self.text.len() || self.files.len() >= FILES || self.folders.len() >= DIRS
        {
            self.partial = true;
            self.full = true;
        }
        !self.full
    }

    fn store_name(&mut self, name: &str, folded: &str) -> Name {
        let raw = put(&mut self.text, name);
        let folded = if folded == name {
            raw
        } else {
            put(&mut self.text, folded)
        };
        Name { raw, folded }
    }

    fn add_folder(&mut self, id: &str, path: &str) -> bool {
        let folded = fold(path);
        if !self.room(path.len() + folded.len()) {
            return false;
        }
        self.parents.insert(id.into(), self.folders.len() as u16);
        let name = self.store_name(path, &folded);
        self.folders.push(name);
        true
    }

    pub(super) fn search(&self, text: &str, limit: usize) -> Page {
        let mut search = parse_search(text);
        let mut page = Page {
            devices: self.devices(),
            waiting: self.waiting,
            partial: self.partial,
            unsupported: search.since.is_some() || matches!(search.kind, Some(Kind::Folders)),
            ..Page::default()
        };
        if page.unsupported {
            return page;
        }
        for term in &mut search.terms {
            term.text = fold(&term.text);
        }
        for pattern in &mut search.patterns {
            pattern.glob = fold(&pattern.glob);
        }
        // Match-all and simple basename searches never build or copy a path per file.
        search
            .patterns
            .retain(|p| p.glob != "*" || p.role == Role::Excluded);
        // A wildcard containing a separator applies to the whole path, even
        // when its longest literal piece doesn't itself contain the separator.
        if search
            .patterns
            .iter()
            .any(|p| p.role == Role::Name && p.glob.contains('\\'))
        {
            for term in &mut search.terms {
                if term.role == Role::Name {
                    term.role = Role::Path;
                }
            }
        }
        let basename = |role: Role, term: &str| role == Role::Name && !term.contains('\\');
        let needle = search
            .terms
            .iter()
            .find(|t| basename(t.role, &t.text))
            .map(|t| t.text.as_str());
        let needs_path = search.terms.iter().any(|t| !basename(t.role, &t.text))
            || search.patterns.iter().any(|p| !basename(p.role, &p.glob));
        let patterns: Vec<_> = search.patterns.iter().map(Glob::new).collect();
        let mut path = String::new();
        let mut best = BinaryHeap::with_capacity(limit + 1);
        for (i, file) in self.files.iter().enumerate() {
            if let Some(range) = search.size
                && !file
                    .size()
                    .is_some_and(|s| (range.min..=range.max).contains(&s))
            {
                continue;
            }
            let name = file.folded(&self.text);
            if let Some(Kind::Extensions(exts)) = search.kind
                && !name
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| exts.contains(&ext))
            {
                continue;
            }
            if needle.is_some_and(|n| !name.contains(n)) {
                continue;
            }
            let parent = self.folders[file.parent as usize].folded.get(&self.text);
            if needs_path {
                path.clear();
                path.push_str(parent);
                path.push('\\');
                path.push_str(name);
                if !search.terms.iter().all(|term| match term.role {
                    Role::Excluded => !path.contains(&term.text),
                    role => basename(role, &term.text) || path.contains(&term.text),
                }) {
                    continue;
                }
            }
            if !patterns.iter().all(|p| p.keeps(name, &path)) {
                continue;
            }
            page.matches += 1;
            let rank = match needle {
                Some(needle) if name == needle => 0u8,
                Some(needle) if name.starts_with(needle) => 1,
                _ => 2,
            };
            let key = (rank, name, parent, i);
            if best.len() < limit {
                best.push(key);
            } else if let Some(mut worst) = best.peek_mut()
                && key < *worst
            {
                *worst = key;
            }
        }
        for (_, _, _, i) in best.into_sorted_vec() {
            let file = &self.files[i];
            let parent = self.folders[file.parent as usize].raw.get(&self.text);
            let name = file.name(&self.text);
            page.rows.push(Ranked {
                file: Candidate {
                    path: format!("{parent}\\{name}"),
                    name: name.into(),
                    modified: None,
                    attributes: 0,
                    run_count: 0,
                },
                score: Default::default(),
                line: None,
            });
            page.positions.push(i);
        }
        page
    }
}

impl Visitor for Catalog {
    fn device(&mut self, _pnp: &str, name: &str) -> bool {
        self.parents.clear();
        if self.devices == super::wpd::DEVICES {
            self.partial = true;
            return false;
        }
        self.devices += 1;
        self.add_folder("DEVICE", if label(name) { name } else { "Portable device" })
    }

    fn item(
        &mut self,
        id: &str,
        parent: &str,
        name: &str,
        folder: bool,
        size: Option<u64>,
    ) -> bool {
        let Some(&parent) = self.parents.get(parent) else {
            self.partial = true;
            return true;
        };
        let dir = self.folders[parent as usize].raw.get(&self.text);
        if !label(name) || dir.len() + 1 + name.len() > MAX_PATH || id.is_empty() {
            self.partial = true;
            return true;
        }
        if folder {
            return self.add_folder(id, &format!("{dir}\\{name}"));
        }
        let folded = fold(name);
        let original = if name == folded { "" } else { name };
        let fields = [folded.as_str(), original];
        if fields.iter().any(|s| s.len() > u16::MAX as usize) {
            self.partial = true;
            return true;
        }
        if !self.room(fields.iter().map(|s| s.len()).sum()) {
            return false;
        }
        let start = self.text.len() as u32;
        for field in fields {
            put(&mut self.text, field);
        }
        self.files.push(File {
            start,
            parent,
            folded_len: folded.len() as u16,
            original_len: original.len() as u16,
            size: size.unwrap_or_default(),
            size_known: size.is_some(),
        });
        true
    }

    fn stopped(&mut self) -> bool {
        self.full
    }
    fn partial(&mut self) {
        self.partial = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Catalog {
        let mut c = Catalog::default();
        assert!(c.device("usb1", "Phone"));
        assert!(c.item("1", "DEVICE", "DCIM", true, None));
        assert!(c.item("2", "1", "Café.JPG", false, Some(4500)));
        assert!(c.item("3", "1", "camera.mov", false, Some(1)));
        assert!(c.item("4", "1", "manual.txt", false, None));
        assert!(c.device("usb2", "Camera"));
        assert!(c.item("1", "DEVICE", "SD", true, None));
        assert!(c.item("2", "1", "CAFE.jpg", false, Some(1350)));
        assert!(c.item("3", "1", "sub-cafe.jpg", false, Some(512)));
        c.finish();
        c
    }

    #[test]
    fn folder_terms_name_wildcards_extensions_and_size() {
        let c = sample();
        for (query, expected) in [
            ("*", 5),
            ("img", 3),
            ("video", 1),
            ("café", 3),
            ("*.jpg", 3),
            ("ca?e.JpG", 2),
            ("*ca* -phone", 2),
            ("DCIM *.jp?", 1),
            ("sd/cafe", 1),
            ("dcim*/*.jpg", 1),
            ("size:>2kb", 1),
            ("-*.mov *", 4),
            ("missing", 0),
        ] {
            assert_eq!(c.search(query, 10).matches, expected, "{query}");
        }
        assert!(c.search("today *", 10).unsupported);
        assert!(c.search("folder *", 10).unsupported);
    }

    #[test]
    fn same_ids_on_different_devices_stay_separate() {
        let c = sample();
        let page = c.search("cafe.jpg", 2);
        assert_eq!(page.matches, 3);
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.positions.len(), 2);
        assert_eq!(page.rows[0].file.path, "Camera\\SD\\CAFE.jpg");
        assert_eq!(page.rows[1].file.path, "Phone\\DCIM\\Café.JPG");
        assert_ne!(page.positions[0], page.positions[1]);
        assert_eq!(page.positions[1], c.search("dcim cafe", 1).positions[0]);
        assert_eq!(c.search("*", 0).matches, 5);
        assert!(c.search("*", 0).rows.is_empty());
    }

    #[test]
    fn invalid_labels_or_missing_parents_cannot_forge_paths() {
        let mut c = Catalog::default();
        c.device("usb", "Device");
        for name in [
            "",
            ".",
            " .. ",
            "x\n",
            "x/y",
            "C:\\etc",
            "f:ads",
            "a\u{202e}b",
        ] {
            assert!(c.item("x", "DEVICE", name, false, None));
        }
        c.item("y", "absent", "anything", false, None);
        assert_eq!(c.len(), 0);
        assert!(c.search("*", 1).partial);
    }

    #[test]
    fn packed_fields_preserve_utf8_sizes_and_do_not_retain_transfer_ids() {
        let mut c = Catalog::default();
        c.device("usb", "Camera");
        c.item("opaque", "DEVICE", "Å界.jpg", false, Some(u64::MAX));
        c.item("n", "DEVICE", "plain", false, None);
        c.finish();
        assert_eq!(c.search("a界", 1).rows[0].file.name, "Å界.jpg");
        assert_eq!(c.files[0].size(), Some(u64::MAX));
        assert_eq!(c.files[1].size(), None);
        assert!(!c.text.contains("opaque"));
    }

    #[test]
    fn excessive_metadata_stops_without_exceeding_the_arena() {
        let mut c = Catalog::default();
        c.device("usb", "Device");
        let large = "P".repeat(MAX_NAME);
        for i in 0..FILES {
            if !c.item(&i.to_string(), "DEVICE", &large, false, Some(2)) {
                break;
            }
        }
        assert!(c.stopped() && c.partial);
        assert!(c.text.capacity() <= TEXT);
        assert!(c.len() < FILES);
        assert!(c.search("*", 1).partial);
    }

    #[test]
    fn full_catalog_has_bounded_rows_and_partial_results() {
        let mut c = Catalog::default();
        c.device("usb", "Device");
        for i in 0..FILES {
            assert!(c.item(&i.to_string(), "DEVICE", "photo.jpg", false, Some(1)));
        }
        assert!(!c.item("extra", "DEVICE", "photo.jpg", false, Some(1)));
        c.finish();
        let page = c.search("*", 100);
        assert_eq!(page.matches, FILES);
        assert_eq!(page.rows.len(), 100);
        assert!(page.partial);
        assert!(c.parents.capacity() == 0);
        assert!(c.files.capacity() * size_of::<File>() <= 1024 * 1024);
    }
}
