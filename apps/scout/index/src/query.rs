//! Scout's query slice run over a `Store`: case-insensitive substring terms on the name or the full path,
//! negated path terms, a folders-only or extension filter, and the first `cap` results in name order or the
//! newest `cap`, with the full match count.
//!
//! The scan is brute force on all cores, as Everything's is (no substring index). Path terms are matched once
//! per folder and then inherited down the tree, so a file only tests its own name plus the parent's result.
//! The base and the delta of live changes are scanned separately (each already in name order) and their picks
//! merged, so results come out in the same order a fresh build would give.
use crate::{
    arena::MIN_NEEDLE_BYTES,
    base::OTHER_EXTENSION,
    fold::{contains_ascii, fold, fold_into},
    store::{Entry, FLAG_DIRECTORY, NONE, Store, extension},
};
use anyhow::{Result, ensure};
use rayon::prelude::*;
use std::{cell::RefCell, cmp::Ordering};

/// Entries per parallel work item: large enough to amortize scheduling, small enough to balance 8 cores.
const CHUNK: usize = 1 << 15;
/// Path-scoped terms per query, one bit each in the per-folder mask.
const MAX_PATH_TERMS: usize = u32::BITS as usize;

/// What a type filter keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Any,
    Folders,
    /// Everything but folders (`ff` asks for files only).
    Files,
    /// Files whose name ends in `.` plus one of these (folded). Everything's `ext:` skips folders.
    Extensions(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Name,
    FullPath,
}

#[derive(Clone, Debug)]
pub struct Term {
    /// Folded text.
    needle: String,
    scope: Scope,
    exclude: bool,
    /// For full-path needles holding `\`: the folded pieces between separators.
    segments: Vec<String>,
}

impl Term {
    fn new(text: &str, scope: Scope, exclude: bool) -> Self {
        let needle = fold(text);
        let segments = if needle.contains('\\') {
            needle.split('\\').map(str::to_owned).collect()
        } else {
            Vec::new()
        };
        Self {
            needle,
            scope,
            exclude,
            segments,
        }
    }
    /// Must appear in the name, or in the full path when it holds a `\` (Everything's
    /// `match_path_when_search_contains_path_separator`, on in a laptop's Everything.ini).
    pub fn name(text: &str) -> Self {
        let scope = if text.contains('\\') {
            Scope::FullPath
        } else {
            Scope::Name
        };
        Self::new(text, scope, false)
    }
    /// Must appear somewhere in the full path (`path:`).
    pub fn path(text: &str) -> Self {
        Self::new(text, Scope::FullPath, false)
    }
    /// Must not appear anywhere in the full path (`!path:`).
    pub fn not_path(text: &str) -> Self {
        Self::new(text, Scope::FullPath, true)
    }
}

#[derive(Clone, Debug)]
pub struct Query {
    pub kind: Kind,
    pub terms: Vec<Term>,
    /// Keep only files whose size is in this range; folders have no size, so none pass (Everything's folders
    /// have an unknown size unless it indexes folder sizes, which a laptop's doesn't).
    pub size: Option<SizeRange>,
}

/// File sizes from `min` to `max` bytes, both included (Everything's `size:` ranges include both ends).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SizeRange {
    pub min: u64,
    pub max: u64,
}

impl SizeRange {
    pub fn contains(&self, size: u64) -> bool {
        (self.min..=self.max).contains(&size)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Everything's name order.
    Name,
    /// Newest modified first, equal dates in reverse name order; entries without a date last.
    RecentFirst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub name: String,
    /// Unix seconds.
    pub modified: Option<u64>,
    pub is_folder: bool,
}

#[derive(Debug)]
pub struct Results {
    pub hits: Vec<Hit>,
    /// Every match, not only the returned ones.
    pub total: u64,
}

/// How a name must line up with one piece of a path term that holds `\`.
#[derive(Clone, Copy)]
enum Fit {
    Start,
    End,
    Whole,
}

thread_local! {
    /// Reused buffer for folding non-ASCII names during a scan.
    static FOLDED: RefCell<String> = const { RefCell::new(String::new()) };
}

impl Store {
    pub(crate) fn entry_name_contains(&self, entry: &Entry, needle: &str) -> bool {
        if entry.is_ascii() {
            // A folded needle with non-ASCII letters can't occur in an ASCII name.
            return needle.is_ascii() && contains_ascii(self.name_bytes(entry), needle.as_bytes());
        }
        FOLDED.with_borrow_mut(|folded| {
            fold_into(self.name(entry), folded);
            folded.contains(needle)
        })
    }

    /// Compare the folded name with a folded piece of a path term: `Start`, `End`, or `Whole`. ASCII names
    /// compare bytes in place; others fold first.
    fn name_fits(&self, entry: &Entry, piece: &str, fit: Fit) -> bool {
        let test = |name: &[u8], piece: &[u8]| {
            let n = piece.len();
            match fit {
                Fit::Start => name.len() >= n && name[..n].eq_ignore_ascii_case(piece),
                Fit::End => name.len() >= n && name[name.len() - n..].eq_ignore_ascii_case(piece),
                Fit::Whole => name.eq_ignore_ascii_case(piece),
            }
        };
        if entry.is_ascii() {
            return test(self.name_bytes(entry), piece.as_bytes());
        }
        test(fold(self.name(entry)).as_bytes(), piece.as_bytes())
    }

    fn parent_entry(&self, entry: &Entry) -> Option<Entry> {
        (entry.parent != NONE).then(|| self.folder_entry(entry.parent))
    }

    /// Whether a term holding `\` has a match that ends inside this entry's name: the name starts with the last
    /// piece, the parents' names equal the middle pieces, and the ancestor above them ends with the first.
    fn crosses_into(&self, entry: &Entry, segments: &[String]) -> bool {
        let (last, rest) = segments
            .split_last()
            .expect("a separator gives at least two pieces");
        if !self.name_fits(entry, last, Fit::Start) {
            return false;
        }
        let mut current = *entry;
        for (i, piece) in rest.iter().enumerate().rev() {
            let Some(parent) = self.parent_entry(&current) else {
                return false;
            };
            let fit = if i == 0 { Fit::End } else { Fit::Whole };
            if !self.name_fits(&parent, piece, fit) {
                return false;
            }
            current = parent;
        }
        true
    }

    /// Whether the term occurs in the part of the full path that this entry adds: its own name, or across the
    /// separator before it.
    fn local_match(&self, entry: &Entry, term: &Term) -> bool {
        if term.segments.is_empty() {
            self.entry_name_contains(entry, &term.needle)
        } else {
            self.crosses_into(entry, &term.segments)
        }
    }

    /// The base's extension ids for an extension filter's list (those its table holds), so a base file's kind
    /// is one column read (`base.rs`). Empty for other kinds.
    fn wanted_extensions(&self, kind: &Kind) -> Vec<u16> {
        let Kind::Extensions(list) = kind else {
            return Vec::new();
        };
        list.iter()
            .filter_map(|e| {
                self.base
                    .extensions
                    .id(&e.to_ascii_lowercase().into_bytes())
            })
            .collect()
    }

    /// `wanted` is `wanted_extensions(kind)`. A base file whose extension the table holds matches by its id,
    /// since the id stands for exactly that extension; delta entries and `OTHER_EXTENSION` test the name.
    fn kind_matches(&self, id: u32, entry: &Entry, kind: &Kind, wanted: &[u16]) -> bool {
        match kind {
            Kind::Any => true,
            Kind::Folders => entry.is_directory(),
            Kind::Files => !entry.is_directory(),
            Kind::Extensions(list) => {
                let column = self.base.extension.get(id as usize).copied();
                if let Some(ext) = column.filter(|&ext| ext != OTHER_EXTENSION) {
                    return wanted.contains(&ext);
                }
                match extension(entry, self.name_bytes(entry)) {
                    Some(ext) => list.iter().any(|e| e.as_bytes().eq_ignore_ascii_case(ext)),
                    None => false,
                }
            }
        }
    }

    /// Per folder slot, one bit per path-scoped term: set when the folder's full path contains it. Dead slots
    /// get 0; no live entry points at them.
    fn folder_masks(&self, path_terms: &[&Term]) -> Vec<u32> {
        let mut masks: Vec<u32> = self
            .folders
            .par_iter()
            .map(|&e| {
                if e == NONE {
                    return 0;
                }
                let entry = self.entry(e);
                path_terms
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| self.local_match(&entry, t))
                    .fold(0, |m, (bit, _)| m | (1 << bit))
            })
            .collect();
        // Parents precede children in slot order, so one forward pass inherits every ancestor's matches.
        for slot in 1..masks.len() {
            let parent = self.folder_parent[slot];
            if parent != NONE {
                masks[slot] |= masks[parent as usize];
            }
        }
        masks
    }

    pub fn search(&self, query: &Query, cap: usize, order: Order) -> Result<Results> {
        let (picked, total) = self.search_ids(query, cap, order)?;
        let hits = picked
            .into_iter()
            .map(|i| {
                let entry = self.entry(i);
                Hit {
                    path: self.full_path(i),
                    name: self.name(&entry).to_owned(),
                    modified: entry.unix_seconds(),
                    is_folder: entry.is_directory(),
                }
            })
            .collect();
        Ok(Results { hits, total })
    }

    /// The ids of the first `cap` matches in `order`, and the count of every match.
    pub fn search_ids(&self, query: &Query, cap: usize, order: Order) -> Result<(Vec<u32>, u64)> {
        self.search_ids_where(query, cap, order, &|_| true)
    }

    /// As `search_ids`, counting and keeping only matches whose parent folder slot passes `shown` (the volume
    /// root, which has no parent, always passes). The pipe server passes the client's visibility here
    /// (`serve/visible.rs`), so a hidden match neither takes a place in the first `cap` nor counts in the
    /// total, and writes the paths straight into its reply (`serve::write_results`) instead of building a
    /// `Hit` each. `shown` runs last, after every other test, so it is called only for real matches.
    pub fn search_ids_where(
        &self,
        query: &Query,
        cap: usize,
        order: Order,
        shown: &(dyn Fn(u32) -> bool + Sync),
    ) -> Result<(Vec<u32>, u64)> {
        let path_terms: Vec<&Term> = query
            .terms
            .iter()
            .filter(|t| t.scope == Scope::FullPath)
            .collect();
        ensure!(
            path_terms.len() <= MAX_PATH_TERMS,
            "at most {MAX_PATH_TERMS} path words per search"
        );
        let masks = if path_terms.is_empty() {
            Vec::new()
        } else {
            self.folder_masks(&path_terms)
        };
        // Each path term's bit in the folder masks, then the evaluation order: name terms first, since they
        // are the cheapest test and usually the most selective.
        let mut path_bit = 0;
        let mut checks: Vec<(&Term, u32)> = query
            .terms
            .iter()
            .map(|term| {
                let bit = if term.scope == Scope::FullPath {
                    path_bit += 1;
                    1u32 << (path_bit - 1)
                } else {
                    0
                };
                (term, bit)
            })
            .collect();
        checks.sort_by_key(|(term, _)| term.scope == Scope::FullPath);
        let wanted = self.wanted_extensions(&query.kind);
        let matches = |id: u32| {
            let entry = self.entry_undated(id);
            if entry.is_deleted() || !self.kind_matches(id, &entry, &query.kind, &wanted) {
                return false;
            }
            if let Some(range) = query.size
                && (entry.is_directory() || !range.contains(self.size(id)))
            {
                return false;
            }
            checks.iter().all(|&(term, bit)| {
                let found = match term.scope {
                    Scope::Name => self.entry_name_contains(&entry, &term.needle),
                    Scope::FullPath => {
                        (entry.parent != NONE && masks[entry.parent as usize] & bit != 0)
                            || self.local_match(&entry, term)
                    }
                };
                found != term.exclude
            }) && (entry.parent == NONE || shown(entry.parent))
        };
        // Name order of two ids: base ids are already in it; anything with a delta id compares entries.
        let base_len = self.base.len() as u32;
        let name_order = |a: u32, b: u32| {
            if a < base_len && b < base_len {
                a.cmp(&b)
            } else {
                self.order(&self.entry(a), &self.entry(b))
            }
        };
        let newest_first = |a: &u32, b: &u32| {
            // Unknown dates are 0, below every real date. Equal dates come out in reverse name order, as
            // Everything returns them: newest first is exactly its oldest-first list reversed.
            let date = |i: &u32| self.filetime(*i);
            date(b).cmp(&date(a)).then_with(|| name_order(*b, *a))
        };
        let keep = |found: &mut Vec<u32>| {
            if order == Order::RecentFirst && found.len() > cap {
                found.select_nth_unstable_by(cap, newest_first);
            }
            found.truncate(cap);
        };
        // A positive name term of at least `MIN_NEEDLE_BYTES` ASCII bytes drives the base scan from the name
        // arena (`arena.rs`), the longest such term being the likeliest to be selective. Its candidates still go
        // through `matches`, so the arena only narrows which entries are tested.
        let driver = query
            .terms
            .iter()
            .filter(|t| {
                t.scope == Scope::Name
                    && !t.exclude
                    && t.needle.is_ascii()
                    && t.needle.len() >= MIN_NEEDLE_BYTES
            })
            .max_by_key(|t| t.needle.len())
            .filter(|_| self.name_index.packed)
            .map(|t| {
                (
                    t.needle.as_str(),
                    self.name_index.anchor(t.needle.as_bytes()),
                )
            });
        // Folders sort before files in the base, so a type filter scans only its part.
        let flags = &self.base.flags;
        let folder_end = flags.partition_point(|&f| f as u16 & FLAG_DIRECTORY != 0);
        let range = match query.kind {
            Kind::Any if query.size.is_some() => folder_end..flags.len(),
            Kind::Any => 0..flags.len(),
            Kind::Folders if query.size.is_some() => 0..0,
            Kind::Folders => 0..folder_end,
            Kind::Files | Kind::Extensions(_) => folder_end..flags.len(),
        };
        // The base range already enforces the kind (except extensions), and
        // arena_matches verified the driver term. With no more terms, read only
        // removal, size if needed, and parent visibility. Delta rows still need
        // the full predicate, even for a query with a driver.
        let simple = !matches!(query.kind, Kind::Extensions(_))
            && checks.len() == usize::from(driver.is_some());
        let base_matches = |id: u32| {
            if !simple {
                return matches(id);
            }
            let i = id as usize;
            if self.base.is_removed(i)
                || query
                    .size
                    .is_some_and(|range| !range.contains(self.base.size.get(i)))
            {
                return false;
            }
            let parent = self.base.parent[i];
            parent == NONE || shown(parent)
        };
        let starts: Vec<usize> = range.clone().step_by(CHUNK).collect();
        // Each chunk keeps its own first or newest `cap`; chunks stay in entry (name) order.
        let chunks: Vec<(u64, Vec<u32>)> = starts
            .into_par_iter()
            .map(|start| {
                let chunk = start..(start + CHUNK).min(range.end);
                let mut found = Vec::new();
                let mut total = 0u64;
                let mut consider = |id: u32| {
                    if base_matches(id) {
                        total += 1;
                        if order == Order::RecentFirst || found.len() < cap {
                            found.push(id);
                        }
                    }
                };
                match driver {
                    Some((needle, anchor)) => {
                        self.arena_matches(chunk, needle, anchor, &mut consider)
                    }
                    None => chunk.for_each(|i| consider(i as u32)),
                }
                keep(&mut found);
                (total, found)
            })
            .collect();
        let mut total: u64 = chunks.iter().map(|(t, _)| t).sum();
        let mut picked: Vec<u32> = chunks.into_iter().flat_map(|(_, f)| f).collect();
        keep(&mut picked);
        // The delta, in its own name order.
        let mut delta_picked = Vec::new();
        for &id in &self.delta_order {
            if matches(id) {
                total += 1;
                if order == Order::RecentFirst || delta_picked.len() < cap {
                    delta_picked.push(id);
                }
            }
        }
        keep(&mut delta_picked);
        let mut picked = match order {
            Order::Name => merge_sorted(&picked, &delta_picked, cap, name_order),
            Order::RecentFirst => {
                picked.extend(delta_picked);
                keep(&mut picked);
                picked.sort_unstable_by(newest_first);
                picked
            }
        };
        picked.truncate(cap);
        Ok((picked, total))
    }
}

/// The first `cap` of two lists that are each sorted by `order`, merged.
fn merge_sorted(
    a: &[u32],
    b: &[u32],
    cap: usize,
    order: impl Fn(u32, u32) -> Ordering,
) -> Vec<u32> {
    let mut out = Vec::with_capacity((a.len() + b.len()).min(cap));
    let (mut i, mut j) = (0, 0);
    while out.len() < cap && (i < a.len() || j < b.len()) {
        let take_b = i == a.len() || (j < b.len() && order(a[i], b[j]) == Ordering::Greater);
        if take_b {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::sample;

    fn paths(query: Query, order: Order) -> (Vec<String>, u64) {
        let r = sample().search(&query, 100, order).unwrap();
        (r.hits.into_iter().map(|h| h.path).collect(), r.total)
    }

    #[test]
    fn simple_scans_still_check_removals_visibility_and_deltas() {
        let mut store = sample();
        let query = Query {
            kind: Kind::Any,
            terms: vec![Term::name("readme")],
            size: None,
        };
        let (both, total) = store.search_ids(&query, 10, Order::Name).unwrap();
        assert_eq!(total, 2);
        let hidden = store.entry(both[0]).parent;
        let shown = |folder| folder != hidden;
        let visible = store
            .search_ids_where(&query, 1, Order::Name, &shown)
            .unwrap();
        assert_eq!(visible, (vec![both[1]], 1));

        // Move the visible row to the delta. The removed base row must no longer count.
        let moved = store.entry(both[1]);
        store.base.remove(both[1] as usize);
        let id = store.len() as u32;
        store.delta.push(moved);
        store.delta_order.push(id);
        for order in [Order::Name, Order::RecentFirst] {
            assert_eq!(
                store.search_ids_where(&query, 1, order, &shown).unwrap(),
                (vec![id], 1)
            );
        }
        let other = Query {
            terms: vec![Term::name("missing")],
            ..query
        };
        assert_eq!(store.search_ids(&other, 10, Order::Name).unwrap().1, 0);
    }

    #[test]
    fn size_excludes_folders_even_when_the_range_includes_zero() {
        let store = sample();
        let mut query = Query {
            kind: Kind::Folders,
            terms: vec![],
            size: Some(SizeRange {
                min: 0,
                max: u64::MAX,
            }),
        };
        assert_eq!(store.search_ids(&query, 10, Order::Name).unwrap().1, 0);
        query.kind = Kind::Any;
        let (all, total) = store.search_ids(&query, store.len(), Order::Name).unwrap();
        assert!(total > 0 && all.iter().all(|&id| !store.entry(id).is_directory()));
        assert_eq!(
            store
                .search_ids_where(&query, 1, Order::Name, &|_| false)
                .unwrap()
                .1,
            0
        );
    }

    #[test]
    fn name_path_exclusion_and_separator_terms() {
        let q = |terms| Query {
            kind: Kind::Any,
            terms,
            size: None,
        };
        assert_eq!(
            paths(q(vec![Term::name("README")]), Order::Name).0,
            ["C:\\proj\\readme.MD", "C:\\Users\\README.md"]
        );
        assert_eq!(
            paths(
                q(vec![Term::path("users"), Term::name("readme")]),
                Order::Name
            )
            .0,
            ["C:\\Users\\README.md"]
        );
        assert_eq!(
            paths(
                q(vec![Term::name("readme"), Term::not_path("users")]),
                Order::Name
            )
            .0,
            ["C:\\proj\\readme.MD"]
        );
        // A separator matches across components, as Everything's path match does.
        assert_eq!(
            paths(q(vec![Term::name("dev\\sc")]), Order::Name).0,
            [
                "C:\\Users\\ellis\\dev\\scout",
                "C:\\Users\\ellis\\dev\\scout\\Cargo.toml"
            ]
        );
        assert_eq!(
            paths(q(vec![Term::name("is\\dev\\scout\\car")]), Order::Name).1,
            1
        );
        assert_eq!(paths(q(vec![Term::path("c:\\users")]), Order::Name).1, 6);
        // Accents fold away.
        assert_eq!(
            paths(q(vec![Term::name("resume")]), Order::Name).0,
            ["C:\\proj\\Résumé.pdf"]
        );
    }

    #[test]
    fn kinds_caps_and_counts() {
        let store = sample();
        let folders = store
            .search(
                &Query {
                    kind: Kind::Folders,
                    terms: vec![],
                    size: None,
                },
                2,
                Order::Name,
            )
            .unwrap();
        assert_eq!(folders.total, 6);
        assert_eq!(
            folders
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .collect::<Vec<_>>(),
            ["C:\\", "C:\\Users\\ellis\\dev"]
        );
        let (pdfs, _) = paths(
            Query {
                kind: Kind::Extensions(vec!["pdf".into(), "toml".into()]),
                terms: vec![],
                size: None,
            },
            Order::Name,
        );
        assert_eq!(
            pdfs,
            [
                "C:\\Users\\ellis\\dev\\scout\\Cargo.toml",
                "C:\\proj\\Résumé.pdf"
            ]
        );
    }
}
