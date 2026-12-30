//! The arena scan against the entry scan, on randomized stores through changes and merges.
use super::*;

/// A small xorshift generator, so the randomized test below is repeatable without a dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

/// Name pieces that overlap often, in both cases, with non-ASCII ones (folded matches, mixed into the arena).
const PIECES: &[&str] = &[
    "ab", "Read", "me", "é", "Ré", "sum", "x", "AB", ".", "md", "ü", "a",
];
/// `.re` and `.me` end names in letters that run on into a neighbour's first piece in the arena ("ab12.re" then
/// "ab13.md" holds "eab"), so needles like "eab" and "rer" also occur across names and must not match there.
/// `.abcdefghijklmnopq` is past `base::MAX_EXTENSION_BYTES`, so its files get `OTHER_EXTENSION` and an extension
/// filter tests their names.
const EXTENSIONS: &[&str] = &[
    "",
    ".txt",
    ".md",
    ".MD",
    ".rs",
    ".é",
    ".re",
    ".me",
    ".abcdefghijklmnopq",
];
/// Names without a record number, ASCII and not, which repeat across folders.
const PLAIN_NAMES: &[&str] = &["ab", "Read", "me", "é", "sum"];
/// Folded needles the queries search for, one and two bytes included.
const NEEDLES: &[&str] = &[
    "a", "ab", "rea", "me", "re", "sum", "resum", "e", ".md", "x.t", "u", "bre", "abab", "ré",
    "eab", "rer", "mer", "ere",
];

/// The arena scan finds exactly what the entry scan finds: on stores built, changed live (a delta and
/// tombstones), and merged again and again, for every term kind, type filter, order, and cap. Every merge leaves
/// the base packed, and any range of base entries (chunk edges included) gives the same ids both ways.
#[test]
fn the_arena_scan_matches_the_entry_scan_through_changes_and_merges() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    let mut next = NEW;
    let mut folders = vec![USERS, DOCS, DEEP, PROJ, X_P];
    let (mut shared_runs, mut other_extensions) = (0, 0);
    for round in 0..40 {
        for _ in 0..12 {
            let live: Vec<u64> = disk.files.keys().copied().filter(|&r| r >= NEW).collect();
            // Half the names are one of a few plain names, so names repeat across folders and the base
            // holds runs of equal neighbours sharing their bytes. NTFS holds a name once per folder.
            let make_name = |rng: &mut Rng, disk: &Disk, record: u64, parent: u64| {
                let mut name = String::new();
                for _ in 0..1 + rng.below(3) {
                    name.push_str(rng.pick(PIECES));
                }
                let extension = rng.pick(EXTENSIONS);
                let plain = format!("{}{}", rng.pick(PLAIN_NAMES), rng.pick(&[".md", ""]));
                let taken = disk.files.values().any(|f| {
                    (f.names.iter()).any(|(p, n)| {
                        *p == parent && crate::fold::fold(n) == crate::fold::fold(&plain)
                    })
                });
                if rng.below(2) == 0 && !taken {
                    plain
                } else {
                    format!("{name}{record}{extension}")
                }
            };
            match rng.below(6) {
                0 | 1 => {
                    let directory = rng.below(4) == 0;
                    let parent = folders[rng.below(folders.len())];
                    let name = make_name(&mut rng, &disk, next, parent);
                    disk.create(next, parent, &name, directory);
                    if directory {
                        folders.push(next);
                    }
                    next += 1;
                }
                2 if !live.is_empty() => {
                    // Rename a file in place or move it to another folder; folders only rename.
                    let record = live[rng.below(live.len())];
                    let (parent, _) = disk.files[&record].names[0].clone();
                    let directory = disk.files[&record].directory;
                    let parent = if directory {
                        parent
                    } else {
                        folders[rng.below(folders.len())]
                    };
                    let name = make_name(&mut rng, &disk, record, parent);
                    disk.rename(record, parent, &name);
                }
                3 if !live.is_empty() => {
                    let record = live[rng.below(live.len())];
                    if disk.files[&record].directory {
                        disk.delete_tree(record);
                    } else {
                        disk.delete(record);
                    }
                    folders.retain(|f| disk.files.contains_key(f));
                }
                4 if !live.is_empty() => {
                    let record = live[rng.below(live.len())];
                    if !disk.files[&record].directory {
                        disk.write(record);
                    }
                }
                _ => {}
            }
        }
        step(&mut store, &mut disk);
        if round % 7 == 6 {
            merge(&mut store, &disk);
        }
        assert!(
            store.name_index.packed,
            "round {round}: the base isn't packed"
        );
        shared_runs += (store.base_entries().windows(2))
            .filter(|p| p[0].name_start == p[1].name_start)
            .count();
        other_extensions += (store.base.extension.iter())
            .filter(|&&id| id == crate::base::OTHER_EXTENSION)
            .count();
        compare_scans(&mut store, &mut rng, round);
    }
    assert!(shared_runs > 0, "no base names were shared");
    assert!(
        other_extensions > 0,
        "no base file had an extension past the table"
    );
}

fn compare_scans(store: &mut Store, rng: &mut Rng, round: usize) {
    let kinds = [
        Kind::Any,
        Kind::Folders,
        Kind::Files,
        Kind::Extensions(vec!["md".into(), "txt".into()]),
    ];
    for _ in 0..30 {
        let mut terms = vec![Term::name(rng.pick(NEEDLES))];
        match rng.below(4) {
            0 => terms.push(Term::name(rng.pick(NEEDLES))),
            1 => terms.push(Term::path(
                rng.pick(&["users", "docs", "deep", "proj", "ab"]),
            )),
            2 => terms.push(Term::not_path(rng.pick(&["docs", "x", "me"]))),
            _ => {}
        }
        let query = Query {
            kind: kinds[rng.below(kinds.len())].clone(),
            terms,
            size: None,
        };
        for order in [Order::Name, Order::RecentFirst] {
            for cap in [1, 3, 1000] {
                let arena = store.search(&query, cap, order).unwrap();
                store.name_index.packed = false;
                let entries = store.search(&query, cap, order).unwrap();
                store.name_index.packed = true;
                assert_eq!(
                    (arena.hits, arena.total),
                    (entries.hits, entries.total),
                    "round {round}: {query:?} {order:?} cap {cap}"
                );
            }
        }
    }
    // Extension filters, which read the base's extension column, against each live name's own extension.
    for list in [
        &["md", "txt"][..],
        &["ABCDEFGHIJKLMNOPQ", "RS"],
        &[""],
        &["É", "é", "none"],
    ] {
        let list: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        let query = Query {
            kind: Kind::Extensions(list.clone()),
            terms: vec![],
            size: None,
        };
        let found: Vec<String> = (store.search(&query, usize::MAX, Order::Name).unwrap().hits)
            .into_iter()
            .map(|h| h.path)
            .collect();
        let expected: Vec<String> = store
            .ids()
            .filter(|&id| {
                let e = store.entry(id);
                crate::store::extension(&e, store.name_bytes(&e))
                    .is_some_and(|ext| list.iter().any(|w| w.as_bytes().eq_ignore_ascii_case(ext)))
            })
            .map(|id| store.full_path(id))
            .collect();
        assert_eq!(found, expected, "round {round}: extensions {list:?}");
    }
    // Any run of base entries, chunk edges anywhere, against testing each entry's name.
    let base = store.base.len();
    for _ in 0..20 {
        let start = rng.below(base);
        let end = start + rng.below(base - start + 1);
        let needle = crate::fold::fold(rng.pick(NEEDLES));
        if needle.len() < crate::arena::MIN_NEEDLE_BYTES || !needle.is_ascii() {
            continue;
        }
        let anchor = store.name_index.anchor(needle.as_bytes());
        let mut found = Vec::new();
        store.arena_matches(start..end, &needle, anchor, |id| found.push(id));
        let expected: Vec<u32> = (start as u32..end as u32)
            .filter(|&id| store.entry_name_contains(&store.entry(id), &needle))
            .collect();
        assert_eq!(
            found, expected,
            "round {round}: {needle:?} in {start}..{end}"
        );
    }
}
