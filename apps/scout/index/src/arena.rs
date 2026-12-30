//! The arena scan (`docs/performance.md`, Query paths, 1): instead of testing every base entry's name for a name
//! term, search each chunk's stretch of the name arena as one haystack for the term's rarest byte (`memchr`,
//! SIMD), compare the term there, and only for a real match find the entry it lies in. The few names with
//! non-ASCII characters are folded and tested one by one from a list. A query then verifies each candidate
//! against its kind and other terms, so the arena only decides which entries are looked at, never what matches.
//!
//! It relies on the base's names being packed: each base entry's name directly follows the previous entry's in
//! `Store::names`, or shares the previous entry's bytes when the two names are equal (same offset and length),
//! so a run of entries maps to one stretch of bytes with ascending offsets. The build lays names out that way,
//! every merge repacks them (`Store::packed_names`), and a loaded file must be packed (`persist.rs`).
//! `NameIndex::packed` is checked once per base, and a base that isn't packed falls back to the entry scan.
use crate::{
    base::Base,
    fold::contains_ascii,
    store::{FLAG_ASCII, Store},
};
use rayon::prelude::*;
use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

/// The last base number handed out (`NameIndex::layout`); process-wide, so two bases never share one.
static LAYOUTS: AtomicU64 = AtomicU64::new(0);

/// The shortest needle the arena drives a scan for. A one-letter term matches most names and measured slower
/// this way (performance.md: `e` 30.1 ms against 6.5 ms through the entries), so it scans entries.
pub const MIN_NEEDLE_BYTES: usize = 2;
/// Bytes of arena per work item when counting byte frequencies.
const FREQUENCY_CHUNK: usize = 1 << 20;
/// Distinct byte values.
const BYTE_VALUES: usize = 256;

/// What the arena scan needs besides the arena itself, built whenever the base is replaced (a build, a merge, a
/// load) by `Store::index_names`.
#[derive(Default)]
pub struct NameIndex {
    /// Whether the base's names are packed (the module header); the arena scan runs only when they are.
    pub(crate) packed: bool,
    /// Base ids whose names hold non-ASCII characters, ascending: folded and tested one by one.
    pub(crate) non_ascii: Vec<u32>,
    /// How often each byte occurs in the base's names, letters counted under their lowercase, so a scan anchors
    /// on the needle's rarest byte. Empty for an empty base.
    frequency: Vec<u64>,
    /// A number no other base in this process has had. Ids index the base, and only a new base renumbers them,
    /// so two reads of a store with the same number see every id still naming the same entry (which may since
    /// be removed or have a new date). The pipe server's page cache keeps ids across requests by it
    /// (`serve/pages.rs`).
    layout: u64,
}

impl NameIndex {
    /// A base's columns never hold `FLAG_ADDED_NAME` (`base::SAVED_FLAGS`), so every name is in `names`.
    pub(crate) fn new(base: &Base, names: &[u8]) -> Self {
        let mut next = 0u64;
        let mut previous: Option<(u32, u16)> = None;
        let packed = base
            .name_start
            .iter()
            .zip(base.name_len.iter())
            .all(|(&start, &len)| {
                let shares = previous == Some((start, len));
                let fits = start as u64 == next || shares;
                next = start as u64 + len as u64;
                previous = Some((start, len));
                fits
            });
        let non_ascii = (0..base.len() as u32)
            .filter(|&i| base.flags[i as usize] as u16 & FLAG_ASCII == 0)
            .collect();
        let frequency = names
            .par_chunks(FREQUENCY_CHUNK)
            .map(|chunk| {
                let mut counts = vec![0u64; BYTE_VALUES];
                for &b in chunk {
                    counts[b.to_ascii_lowercase() as usize] += 1;
                }
                counts
            })
            .reduce(
                || vec![0u64; BYTE_VALUES],
                |mut a, b| {
                    a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
                    a
                },
            );
        Self {
            packed,
            non_ascii,
            frequency,
            layout: LAYOUTS.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }

    /// Heap bytes of the non-ASCII list and the byte counts.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.non_ascii.capacity() * size_of::<u32>() + self.frequency.capacity() * size_of::<u64>()
    }

    /// Where in `needle` (folded ASCII) its rarest byte sits.
    pub(crate) fn anchor(&self, needle: &[u8]) -> usize {
        (0..needle.len())
            .min_by_key(|&i| self.frequency.get(needle[i] as usize).copied().unwrap_or(0))
            .unwrap_or(0)
    }
}

impl Store {
    /// This store's id layout (`NameIndex::layout`).
    pub fn layout(&self) -> u64 {
        self.name_index.layout
    }

    /// Rebuild `name_index` for the current base. Call after anything that replaces `base` or `names`.
    pub(crate) fn index_names(&mut self) {
        self.name_index = NameIndex::new(&self.base, &self.names);
    }

    /// Call `visit` with every base id in `range` whose name contains `needle` (folded ASCII, at least
    /// `MIN_NEEDLE_BYTES`), each once and in id order: ASCII names found in the arena, non-ASCII ones folded.
    /// Deleted entries are included; the caller's full match test drops them. The base must be packed.
    pub(crate) fn arena_matches(
        &self,
        range: Range<usize>,
        needle: &str,
        anchor: usize,
        mut visit: impl FnMut(u32),
    ) {
        let starts = &self.base.name_start[range.clone()];
        let lens = &self.base.name_len[range.clone()];
        let flags = &self.base.flags[range.clone()];
        let (Some(&first_start), Some(&last_start), Some(&last_len)) =
            (starts.first(), starts.last(), lens.last())
        else {
            return;
        };
        let from = first_start as usize;
        let haystack = &self.names[from..last_start as usize + last_len as usize];
        let text = needle;
        let needle = text.as_bytes();
        let (lower, upper) = (needle[anchor], needle[anchor].to_ascii_uppercase());

        // This range's non-ASCII ids, merged in by id between the arena's finds.
        let listed = &self.name_index.non_ascii;
        let below = |at: usize| listed.partition_point(|&i| (i as usize) < at);
        let mut non_ascii = listed[below(range.start)..below(range.end)].iter().copied();
        let mut next_non_ascii = non_ascii.next();
        let mut folded_before = |limit: u32, visit: &mut dyn FnMut(u32)| {
            while let Some(id) = next_non_ascii.filter(|&id| id < limit) {
                if self.entry_name_contains(&self.entry(id), text) {
                    visit(id);
                }
                next_non_ascii = non_ascii.next();
            }
        };

        let mut at = 0;
        while let Some(offset) = memchr::memchr2(lower, upper, &haystack[at..]) {
            let hit = at + offset;
            at = hit + 1;
            let Some(start) = hit.checked_sub(anchor) else {
                continue;
            };
            let end = start + needle.len();
            if end > haystack.len() || !contains_ascii(&haystack[start..end], needle) {
                continue;
            }
            // The last entry whose name starts at or before the match; a match running into the next name isn't
            // one. Entries sharing its offset hold the same name (or an empty one, which can't match), so the
            // whole run is visited.
            let last = starts.partition_point(|&s| s as usize <= from + start) - 1;
            let name_end = starts[last] as usize + lens[last] as usize - from;
            if end > name_end || flags[last] as u16 & FLAG_ASCII == 0 {
                continue;
            }
            let first = starts[..last].partition_point(|&s| s < starts[last]);
            folded_before((range.start + first) as u32, &mut visit);
            for (i, &len) in lens.iter().enumerate().take(last + 1).skip(first) {
                if len == lens[last] {
                    visit((range.start + i) as u32);
                }
            }
            // One visit per entry: go on from the end of its name. The name ends past the anchor byte (the
            // whole needle fits in it), so the scan always moves forward.
            debug_assert!(name_end > hit);
            at = name_end;
        }
        folded_before(u32::MAX, &mut visit);
    }
}
