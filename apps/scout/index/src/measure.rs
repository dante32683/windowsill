//! Prototype measurements behind `docs/performance.md`: what the store's arrays hold, how much of it repeats,
//! and two scans the design proposes, checked against `Store::search`. Nothing in the index calls this; the
//! `layout` example does. It reads a freshly built store only (no delta, no tombstones).
use crate::{
    fold::fold_into,
    store::{Entry, Store},
};
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
};

/// Entries per parallel work item, as in `query.rs`.
const CHUNK: usize = 1 << 15;
/// Extensions longer than this are treated as no extension (`.d3dbsp12345678901` is not a type).
const MAX_EXTENSION_BYTES: usize = 16;

fn mib(bytes: usize) -> f64 {
    bytes as f64 / 1048576.0
}

/// The base of a freshly built store for the prototype scans: its names borrowed, and its entries assembled from
/// the columns (`base.rs`) into the array the prototypes were measured on.
pub struct Base<'a> {
    pub names: &'a [u8],
    pub entries: Vec<Entry>,
}

impl Store {
    pub fn measured_base(&self) -> Base<'_> {
        assert!(self.delta.is_empty(), "measure a freshly built store");
        Base {
            names: &self.names,
            entries: (0..self.base.len()).map(|i| self.base.entry(i)).collect(),
        }
    }
}

/// Sizes and repetition in the store, as Markdown table rows.
pub fn layout_report(store: &Store) -> String {
    let base = store.measured_base();
    let n = base.entries.len();
    let folders = store.folders.len();
    let mut out = String::new();
    let mut row = |what: &str, value: String| {
        let _ = writeln!(out, "| {what} | {value} |");
    };
    row("Entries (folders)", format!("{n} ({folders})"));
    row(
        "Entry array, 20 B each",
        format!("{:.1} MiB", mib(size_of_val(base.entries.as_slice()))),
    );
    row(
        "Name arena",
        format!(
            "{:.1} MiB, {:.1} B per name",
            mib(base.names.len()),
            base.names.len() as f64 / n as f64
        ),
    );
    row(
        "Folder tables (entry, parent, children: 4 B; reference: 8 B)",
        format!("{:.1} MiB", mib(folders * 20)),
    );
    row(
        "Folder map by record (hashbrown, capacity)",
        format!("{:.1} MiB", mib(store.folder_by_record.capacity() * 9)),
    );
    row(
        "All arrays (`heap_bytes`)",
        format!("{:.1} MiB", mib(store.heap_bytes())),
    );

    let name = |e: &Entry| &base.names[e.name_start as usize..][..e.name_len as usize];
    let mut lengths: Vec<u16> = base.entries.iter().map(|e| e.name_len).collect();
    lengths.sort_unstable();
    row(
        "Name bytes: median, p99, max",
        format!(
            "{}, {}, {}",
            lengths[n / 2],
            lengths[n * 99 / 100],
            lengths[n - 1]
        ),
    );
    let non_ascii: Vec<&Entry> = base.entries.iter().filter(|e| !e.is_ascii()).collect();
    row(
        "Names with non-ASCII characters",
        format!(
            "{} ({:.2}%), {:.2} MiB",
            non_ascii.len(),
            100.0 * non_ascii.len() as f64 / n as f64,
            mib(non_ascii.iter().map(|e| e.name_len as usize).sum())
        ),
    );
    let unique: HashSet<&[u8]> = base.entries.iter().map(name).collect();
    let unique_bytes: usize = unique.iter().map(|s| s.len()).sum();
    row(
        "Distinct names (exact bytes)",
        format!(
            "{} ({:.1}% of entries), {:.1} MiB: interning every name saves {:.1} MiB of the arena",
            unique.len(),
            100.0 * unique.len() as f64 / n as f64,
            mib(unique_bytes),
            mib(base.names.len() - unique_bytes)
        ),
    );
    drop(unique);
    let (mut repeats, mut repeat_bytes) = (0usize, 0usize);
    for pair in base.entries.windows(2) {
        if pair[0].flags == pair[1].flags && name(&pair[0]) == name(&pair[1]) {
            repeats += 1;
            repeat_bytes += pair[1].name_len as usize;
        }
    }
    row(
        "Names equal to the entry just before (name order)",
        format!(
            "{repeats} ({:.1}%): sharing only those saves {:.1} MiB and keeps name offsets ascending",
            100.0 * repeats as f64 / n as f64,
            mib(repeat_bytes)
        ),
    );
    let extensions = Extensions::build(&base);
    let mut top: Vec<(&String, &u16)> = extensions.ids.iter().collect();
    let mut counts = vec![0usize; extensions.ids.len() + 1];
    for &id in &extensions.of_entry {
        counts[id as usize] += 1;
    }
    top.sort_by_key(|&(_, &id)| std::cmp::Reverse(counts[id as usize]));
    row(
        "Distinct extensions (files, folded)",
        format!(
            "{}; files without one {}; top: {}",
            extensions.ids.len(),
            counts[0] - folders,
            top.iter()
                .take(8)
                .map(|&(ext, &id)| format!("{ext} {}", counts[id as usize]))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );
    let undated = base.entries.iter().filter(|e| e.filetime() == 0).count();
    row("Entries without a date", undated.to_string());
    out
}

/// A folded extension per file as a small number, the proposed `ext` column: 0 for folders and files without
/// an extension.
pub struct Extensions {
    pub ids: HashMap<String, u16>,
    pub of_entry: Vec<u16>,
}

impl Extensions {
    pub fn build(base: &Base) -> Self {
        let mut ids: HashMap<String, u16> = HashMap::new();
        let mut folded = String::new();
        let of_entry = base
            .entries
            .iter()
            .map(|e| {
                if e.is_directory() {
                    return 0;
                }
                let name = &base.names[e.name_start as usize..][..e.name_len as usize];
                let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
                    return 0;
                };
                let ext = &name[dot + 1..];
                if ext.is_empty() || ext.len() > MAX_EXTENSION_BYTES {
                    return 0;
                }
                fold_into(&String::from_utf8_lossy(ext), &mut folded);
                if let Some(&id) = ids.get(folded.as_str()) {
                    return id;
                }
                // Past 65,535 distinct extensions the rest share "none"; the report shows the count.
                let Ok(id) = u16::try_from(ids.len() + 1) else {
                    return 0;
                };
                ids.insert(folded.clone(), id);
                id
            })
            .collect();
        Self { ids, of_entry }
    }

    /// How many files have one of `extensions` (folded), scanning only the column.
    pub fn count(&self, extensions: &[&str]) -> u64 {
        let mut wanted = vec![false; self.ids.len() + 1];
        for ext in extensions {
            if let Some(&id) = self.ids.get(*ext) {
                wanted[id as usize] = true;
            }
        }
        self.of_entry
            .par_chunks(CHUNK)
            .map(|chunk| chunk.iter().filter(|&&id| wanted[id as usize]).count() as u64)
            .sum()
    }
}

/// The base with each run of equal neighbouring names stored once: entries keep their order and their own
/// `name_start`, which now repeats within a run, so offsets still ascend.
pub struct Shared {
    pub names: Vec<u8>,
    pub entries: Vec<Entry>,
}

impl Shared {
    pub fn build(base: &Base) -> Self {
        let mut names: Vec<u8> = Vec::new();
        let mut entries = Vec::with_capacity(base.entries.len());
        let mut previous: Option<(&[u8], u16, u32)> = None;
        for entry in &base.entries {
            let name = &base.names[entry.name_start as usize..][..entry.name_len as usize];
            let start = match previous {
                Some((last, flags, start)) if last == name && flags == entry.flags => start,
                _ => {
                    names.extend_from_slice(name);
                    (names.len() - name.len()) as u32
                }
            };
            previous = Some((name, entry.flags, start));
            entries.push(Entry {
                name_start: start,
                ..*entry
            });
        }
        Self { names, entries }
    }
}

/// Write the full paths of `ids` into `out`, each ended by a NUL, without a `String` per path: the names on
/// the way to the root are collected, then written root first. What a pipe reply would do (`full_path` builds
/// a `Vec` and a `String` per hit).
pub fn write_paths(store: &Store, ids: &[u32], out: &mut Vec<u8>) {
    let mut parts: Vec<&[u8]> = Vec::new();
    for &id in ids {
        let entry = store.entry(id);
        parts.clear();
        parts.push(store.name_bytes(&entry));
        let mut slot = entry.parent;
        while slot != crate::store::NONE {
            parts.push(store.name_bytes(&store.folder_entry(slot)));
            slot = store.folder_parent[slot as usize];
        }
        for (i, part) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push(b'\\');
            }
            out.extend_from_slice(part);
        }
        out.push(0);
    }
}

/// What the arena scan needs besides the arrays: the ids of the names it can't match byte for byte.
pub struct ArenaScan {
    /// Entries whose names hold non-ASCII characters; they are folded and matched one by one.
    non_ascii: Vec<u32>,
    /// How often each byte occurs in the arena, letters counted under their lowercase.
    frequency: [u64; 256],
}

impl ArenaScan {
    pub fn new(base: &Base) -> Self {
        let non_ascii = (0..base.entries.len() as u32)
            .filter(|&i| !base.entries[i as usize].is_ascii())
            .collect();
        let mut frequency = [0u64; 256];
        for &b in base.names {
            frequency[b.to_ascii_lowercase() as usize] += 1;
        }
        Self {
            non_ascii,
            frequency,
        }
    }

    /// Entries whose name contains `needle` (folded ASCII), in name order: the match count and the first
    /// `cap` ids. Instead of testing each entry's name, it searches each chunk's stretch of the name arena as
    /// one haystack for the needle's rarest byte (`memchr`, SIMD), compares the needle there, and only then
    /// finds which entry the match lies in; a match that crosses from one name into the next is dropped.
    /// `names` may be the store's arena or the same bytes mapped from a file.
    pub fn search(
        &self,
        names: &[u8],
        entries: &[Entry],
        needle: &str,
        cap: usize,
    ) -> (u64, Vec<u32>) {
        assert!(needle.is_ascii() && !needle.is_empty());
        let needle = needle.as_bytes();
        let anchor = (0..needle.len())
            .min_by_key(|&i| self.frequency[needle[i] as usize])
            .unwrap_or(0);
        let (lower, upper) = (needle[anchor], needle[anchor].to_ascii_uppercase());
        let mut found: Vec<(u64, Vec<u32>)> = entries
            .par_chunks(CHUNK)
            .enumerate()
            .map(|(c, chunk)| {
                let from = chunk[0].name_start as usize;
                let last = &chunk[chunk.len() - 1];
                let to = last.name_start as usize + last.name_len as usize;
                let mut total = 0u64;
                let mut ids = Vec::new();
                // The name offset of the latest match, so a name holding the needle twice counts once.
                let mut previous = usize::MAX;
                for at in memchr::memchr2_iter(lower, upper, &names[from..to]) {
                    let Some(start) = (from + at).checked_sub(anchor) else {
                        continue;
                    };
                    let end = start + needle.len();
                    if start < from || end > to || !names[start..end].eq_ignore_ascii_case(needle) {
                        continue;
                    }
                    // The last entry of this chunk whose name starts at or before the match; entries sharing
                    // one stored name (`Shared`) sit just before it with the same offset.
                    let last = chunk.partition_point(|e| e.name_start as usize <= start) - 1;
                    let entry = &chunk[last];
                    let name_start = entry.name_start as usize;
                    if name_start == previous
                        || end > name_start + entry.name_len as usize
                        || !entry.is_ascii()
                    {
                        continue;
                    }
                    previous = name_start;
                    let first =
                        chunk[..last].partition_point(|e| (e.name_start as usize) < name_start);
                    for (i, entry) in chunk.iter().enumerate().take(last + 1).skip(first) {
                        if entry.is_deleted() {
                            continue;
                        }
                        total += 1;
                        if ids.len() < cap {
                            ids.push((c * CHUNK + i) as u32);
                        }
                    }
                }
                (total, ids)
            })
            .collect();
        let mut total: u64 = found.iter().map(|(t, _)| t).sum();
        let mut ids: Vec<u32> = found.drain(..).flat_map(|(_, ids)| ids).take(cap).collect();
        // The few non-ASCII names, folded one by one, then merged in by id (ids are name order).
        let needle = std::str::from_utf8(needle).unwrap_or_default();
        let mut folded = String::new();
        let mut extra = Vec::new();
        for &id in &self.non_ascii {
            let entry = &entries[id as usize];
            let name = &names[entry.name_start as usize..][..entry.name_len as usize];
            fold_into(&String::from_utf8_lossy(name), &mut folded);
            if !entry.is_deleted() && folded.contains(needle) {
                total += 1;
                extra.push(id);
            }
        }
        if !extra.is_empty() {
            ids.extend(extra);
            ids.sort_unstable();
            ids.truncate(cap);
        }
        (total, ids)
    }
}
