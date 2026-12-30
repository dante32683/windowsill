//! Every change kind, applied through `Applier` to a store built from a fake volume, then compared with a fresh
//! build of the fake's new state: same entries, same order, same dates, and the same query answers in both
//! orders, before and after a merge.
use super::*;
use crate::{
    journal::{
        self, Change, REASON_CLOSE, REASON_DATA_EXTEND, REASON_FILE_CREATE, REASON_FILE_DELETE,
        REASON_HARD_LINK_CHANGE, REASON_RENAME_NEW_NAME, REASON_RENAME_OLD_NAME,
        REASON_SECURITY_CHANGE,
    },
    mft::Name,
    query::{Hit, Kind, Order, Query, SizeRange, Term},
    store::Builder,
};
use std::collections::{BTreeMap, HashMap};

mod disk;
pub(crate) use disk::Disk;
mod scans;

pub(crate) fn excludes() -> Excludes {
    Excludes::from_patterns(&[
        ".git".into(),
        "node_modules".into(),
        r"C:\Temp".into(),
        r"C:\x\*\target".into(),
    ])
}

/// Files in the big-folder tests: well past the 512 inserts at which an earlier version sorted midway.
pub(crate) const MANY_FILES: u64 = 1_624;

// Record numbers of the starting tree.
pub(crate) const USERS: u64 = 16;
pub(crate) const USERS_A: u64 = 17;
pub(crate) const DOCS: u64 = 18;
const DOCS_A: u64 = 19;
const DEEP: u64 = 20;
const DEEPER: u64 = 21;
const DEEPER_A: u64 = 22;
const TEMP: u64 = 23;
const INCOMING: u64 = 24;
const INCOMING_SUB: u64 = 25;
const SUB_FILE: u64 = 26;
pub(crate) const PROJ: u64 = 27;
const NODE_MODULES: u64 = 28;
const PKG: u64 = 29;
const PKG_FILE: u64 = 30;
const X: u64 = 31;
const X_P: u64 = 32;
const TARGET: u64 = 33;
const TARGET_FILE: u64 = 34;
const MAIN: u64 = 35;
/// Free records for files the tests create.
pub(crate) const NEW: u64 = 100;

/// C:\Users\{a.txt, docs\{A.TXT, deep\deeper\a.txt}}, C:\Temp\incoming\sub\f.bin (excluded by path),
/// C:\proj\node_modules\pkg\index.js (excluded by name), C:\x\p\{target\out.o (excluded by path), main.rs}.
/// The three a.txt names tie in the collation, so their order rests on their parents' paths.
pub(crate) fn tree() -> Disk {
    let mut d = Disk::new();
    let root = ROOT_RECORD as u64;
    for (record, parent, name, directory) in [
        (USERS, root, "Users", true),
        (USERS_A, USERS, "a.txt", false),
        (DOCS, USERS, "docs", true),
        (DOCS_A, DOCS, "A.TXT", false),
        (DEEP, DOCS, "deep", true),
        (DEEPER, DEEP, "deeper", true),
        (DEEPER_A, DEEPER, "a.txt", false),
        (TEMP, root, "Temp", true),
        (INCOMING, TEMP, "incoming", true),
        (INCOMING_SUB, INCOMING, "sub", true),
        (SUB_FILE, INCOMING_SUB, "f.bin", false),
        (PROJ, root, "proj", true),
        (NODE_MODULES, PROJ, "node_modules", true),
        (PKG, NODE_MODULES, "pkg", true),
        (PKG_FILE, PKG, "index.js", false),
        (X, root, "x", true),
        (X_P, X, "p", true),
        (TARGET, X_P, "target", true),
        (TARGET_FILE, TARGET, "out.o", false),
        (MAIN, X_P, "main.rs", false),
    ] {
        d.create(record, parent, name, directory);
    }
    d.take();
    d
}

fn apply(store: &mut Store, disk: &mut Disk, changes: Vec<Change>) -> ApplyStats {
    let excludes = excludes();
    let groups = journal::group(changes);
    let mut stats = ApplyStats::default();
    Applier::new(store, &excludes, disk, &mut stats).apply_all(&groups);
    assert_eq!(stats.errors, 0, "{:?}", stats.last_error);
    stats
}

/// Apply what the disk logged since the last step.
pub(crate) fn step(store: &mut Store, disk: &mut Disk) -> ApplyStats {
    let changes = disk.take();
    let stats = apply(store, disk, changes);
    assert_matches(store, disk);
    stats
}

pub(crate) fn snapshot(store: &Store) -> Vec<(String, bool, u64, u64)> {
    store
        .ids()
        .map(|id| {
            let e = store.entry(id);
            (
                store.full_path(id),
                e.is_directory(),
                e.filetime(),
                e.size(),
            )
        })
        .collect()
}

pub(crate) fn answers(store: &Store) -> Vec<(Vec<Hit>, u64)> {
    let queries = [
        Query {
            kind: Kind::Any,
            terms: vec![],
            size: None,
        },
        Query {
            kind: Kind::Any,
            terms: vec![Term::name("a.txt")],
            size: None,
        },
        Query {
            kind: Kind::Folders,
            terms: vec![],
            size: None,
        },
        Query {
            kind: Kind::Any,
            terms: vec![Term::path("users"), Term::name("a")],
            size: None,
        },
        Query {
            kind: Kind::Extensions(vec!["txt".into(), "bin".into()]),
            terms: vec![],
            size: None,
        },
        Query {
            kind: Kind::Any,
            terms: vec![Term::name("deep\\a")],
            size: None,
        },
        // Files of 4 GiB or more (written ones), and the small ones by a name term.
        Query {
            kind: Kind::Any,
            terms: vec![],
            size: Some(SizeRange {
                min: 1 << 32,
                max: u64::MAX,
            }),
        },
        Query {
            kind: Kind::Any,
            terms: vec![Term::name("a")],
            size: Some(SizeRange {
                min: 0,
                max: 1 << 20,
            }),
        },
    ];
    let mut out = Vec::new();
    for order in [Order::Name, Order::RecentFirst] {
        for cap in [3, 100] {
            for query in &queries {
                let r = store.search(query, cap, order).unwrap();
                out.push((r.hits, r.total));
            }
        }
    }
    out
}

/// The store matches a fresh build of the disk: entries, order, dates, counts, and query answers.
fn assert_matches(store: &Store, disk: &Disk) {
    let fresh = disk.build(&excludes());
    assert_eq!(snapshot(store), snapshot(&fresh));
    assert_eq!(folder_securities(store), folder_securities(&fresh));
    assert_eq!(store.len(), fresh.len());
    assert_eq!(store.folder_count(), fresh.folder_count());
    assert_eq!(answers(store), answers(&fresh));
}

/// Each live folder's path and security ID, by path.
pub(crate) fn folder_securities(store: &Store) -> Vec<(String, u32)> {
    let mut all: Vec<(String, u32)> = (0..store.folder_slots() as u32)
        .filter(|&s| store.folder_is_live(s))
        .map(|s| (store.folder_path(s), store.folder_security_of(s)))
        .collect();
    all.sort();
    all
}

/// Merge the delta into the base and check nothing a query sees changed.
fn merge(store: &mut Store, disk: &Disk) {
    let before = snapshot(store);
    let merged = store.merged().unwrap();
    store.install(merged);
    assert_eq!(store.delta_len(), 0);
    assert_eq!(snapshot(store), before);
    assert_matches(store, disk);
}

fn paths(store: &Store) -> Vec<String> {
    store.ids().map(|id| store.full_path(id)).collect()
}

#[test]
fn the_fixture_builds_like_the_disk() {
    let disk = tree();
    let store = disk.build(&excludes());
    let paths = paths(&store);
    assert!(paths.contains(&r"C:\Users\docs\deep\deeper\a.txt".to_string()));
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("Temp\\") || p.contains("node_modules") || p.contains("target"))
    );
}

#[test]
fn files_created_written_renamed_moved_and_deleted() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    disk.create(NEW, USERS, "b.txt", false);
    assert_eq!(step(&mut store, &mut disk).files_added, 1);
    disk.write(USERS_A);
    step(&mut store, &mut disk);
    // A case-only rename changes the exact bytes but not the collation.
    disk.rename(NEW, USERS, "B.txt");
    step(&mut store, &mut disk);
    disk.rename(NEW, DOCS, "B.txt");
    step(&mut store, &mut disk);
    disk.delete(USERS_A);
    assert_eq!(step(&mut store, &mut disk).files_removed, 1);
    // A temporary file's whole life inside one batch leaves nothing behind.
    disk.create(NEW + 1, DOCS, "~tmp", false);
    disk.write(NEW + 1);
    disk.rename(NEW + 1, DEEP, "~tmp2");
    disk.delete(NEW + 1);
    step(&mut store, &mut disk);
    assert!(!paths(&store).iter().any(|p| p.contains("~tmp")));
    merge(&mut store, &disk);
    // Changes after a merge land in a fresh delta.
    disk.create(NEW + 2, DEEPER, "a.txt.bak", false);
    disk.write(DEEPER_A);
    step(&mut store, &mut disk);
}

#[test]
fn folders_created_moved_renamed_and_deleted() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    disk.create(NEW, USERS, "new", true);
    disk.create(NEW + 1, NEW, "inner", true);
    disk.create(NEW + 2, NEW + 1, "a.txt", false);
    step(&mut store, &mut disk);
    // A deep subtree whose a.txt names tie with others elsewhere: every entry below gets a new path.
    disk.rename(DOCS, PROJ, "docs");
    assert_eq!(step(&mut store, &mut disk).folders_moved, 1);
    disk.rename(DOCS, PROJ, "Docs2");
    step(&mut store, &mut disk);
    merge(&mut store, &disk);
    disk.rename(DEEP, ROOT_RECORD as u64, "deep");
    step(&mut store, &mut disk);
    disk.delete_tree(NEW);
    step(&mut store, &mut disk);
    disk.delete_tree(DEEP);
    step(&mut store, &mut disk);
    merge(&mut store, &disk);
    // The record of a deleted folder comes back as a file elsewhere.
    disk.create(DEEP, USERS, "reused.txt", false);
    step(&mut store, &mut disk);
}

/// A folder's descriptor change gives it its record's new security ID (what visibility checks by,
/// `serve::visible`), a move carries the ID to the new slots, and a merge keeps it.
#[test]
fn folder_security_ids_follow_descriptor_changes_moves_and_merges() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    let slot = store.folder_slot(disk.reference(DOCS)).unwrap();
    assert_eq!(store.folder_security_of(slot), disk.files[&DOCS].security);

    disk.secure(DOCS, 0x999);
    disk.secure(USERS, 0x998);
    step(&mut store, &mut disk);
    let slot = store.folder_slot(disk.reference(DOCS)).unwrap();
    assert_eq!(store.folder_security_of(slot), 0x999);
    disk.rename(DOCS, PROJ, "moved");
    step(&mut store, &mut disk);
    let moved = store.folder_slot(disk.reference(DOCS)).unwrap();
    assert_ne!(moved, slot);
    assert_eq!(store.folder_security_of(moved), 0x999);
    merge(&mut store, &disk);
    // A file's change is applied too, and leaves the folders alone.
    disk.secure(DEEPER_A, 0x997);
    step(&mut store, &mut disk);
}

#[test]
fn hard_links_are_added_and_removed() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    disk.link(USERS_A, PROJ, "link.txt");
    step(&mut store, &mut disk);
    // A write changes every link's date.
    disk.write(USERS_A);
    step(&mut store, &mut disk);
    disk.unlink(USERS_A, USERS, "a.txt");
    step(&mut store, &mut disk);
    // A link under an excluded folder stays out.
    disk.link(USERS_A, PKG, "hidden.txt");
    step(&mut store, &mut disk);
    disk.delete(USERS_A);
    step(&mut store, &mut disk);
}

#[test]
fn folders_from_outside_the_index_are_walked() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    // From an excluded folder (by path): its whole subtree appears.
    disk.rename(INCOMING, USERS, "incoming");
    let stats = step(&mut store, &mut disk);
    assert_eq!(stats.folders_walked, 2);
    assert!(paths(&store).contains(&r"C:\Users\incoming\sub\f.bin".to_string()));
    // From a folder the index never had (under an excluded name).
    disk.rename(PKG, PROJ, "pkg");
    step(&mut store, &mut disk);
    // Renamed to an excluded name, then back.
    disk.rename(INCOMING, USERS, "node_modules");
    step(&mut store, &mut disk);
    disk.rename(INCOMING, USERS, "incoming");
    step(&mut store, &mut disk);
    // Back into the excluded folder.
    disk.rename(INCOMING, TEMP, "incoming");
    step(&mut store, &mut disk);
    // A folder created under an excluded name, then filled, stays out.
    disk.create(NEW, PROJ, ".git", true);
    disk.create(NEW + 1, NEW, "HEAD", false);
    step(&mut store, &mut disk);
}

#[test]
fn path_patterns_follow_moved_folders() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    // C:\x\*\target hid C:\x\p\target; at C:\Users\p nothing hides it.
    disk.rename(X_P, USERS, "p");
    step(&mut store, &mut disk);
    assert!(paths(&store).contains(&r"C:\Users\p\target\out.o".to_string()));
    merge(&mut store, &disk);
    // And moving back hides it again.
    disk.rename(X_P, X, "p");
    step(&mut store, &mut disk);
    assert!(!paths(&store).iter().any(|p| p.contains("target")));
}

#[test]
fn late_and_stale_records_converge() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    // An editor's save: write a temporary, delete the original, rename the temporary over it. The original's
    // delete record is read after the new file holds the name, and must not remove it.
    disk.create(NEW, USERS, "doc.txt", false);
    step(&mut store, &mut disk);
    disk.create(NEW + 1, USERS, "doc.txt~", false);
    disk.write(NEW + 1);
    disk.delete(NEW);
    disk.rename(NEW + 1, USERS, "doc.txt");
    assert_eq!(step(&mut store, &mut disk).kept_for_holder, 1);
    // A case-changing save does remove the old exact name.
    disk.create(NEW + 2, USERS, "Doc.txt.tmp", false);
    disk.delete(NEW + 1);
    disk.rename(NEW + 2, USERS, "DOC.txt");
    step(&mut store, &mut disk);

    // A folder's delete was never seen, and its record now holds a new folder elsewhere.
    disk.delete_tree(DEEP);
    disk.take();
    disk.create(DEEP, PROJ, "fresh", true);
    step(&mut store, &mut disk);
    assert!(!paths(&store).iter().any(|p| p.contains("deeper")));
    // And again as a file.
    disk.delete_tree(DEEP);
    disk.take();
    disk.create(DEEP, USERS, "was-a-folder.txt", false);
    step(&mut store, &mut disk);

    // A replay that starts before the `$MFT` read repeats changes the store already has.
    let mut replay = tree();
    let mut store = replay.build(&excludes());
    replay.create(NEW, DOCS, "again.txt", false);
    replay.rename(DOCS, PROJ, "docs");
    let changes = replay.take();
    let mut built = replay.build(&excludes());
    apply(&mut built, &mut replay, changes.clone());
    assert_matches(&built, &replay);
    apply(&mut store, &mut replay, changes.clone());
    apply(&mut store, &mut replay, changes);
    assert_matches(&store, &replay);
}

#[test]
fn a_move_into_a_child_repairs_the_chain() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());

    // deeper leaves deep, then deep moves into deeper. The store never saw deeper's move, so deep's new parent
    // looks like its own child until deeper is placed from its record.
    disk.rename(DEEPER, ROOT_RECORD as u64, "deeper");
    disk.take();
    disk.rename(DEEP, DEEPER, "deep");
    let stats = step(&mut store, &mut disk);
    assert_eq!(stats.unresolved_moves, 0);
    assert!(paths(&store).contains(&r"C:\deeper\deep".to_string()));
}

#[test]
fn every_kind_through_one_store_with_merges() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    let mut next = NEW;
    for round in 0..6u64 {
        let folder = next;
        disk.create(folder, USERS, &format!("round{round}"), true);
        for (i, name) in ["a.txt", "b.txt", "c.md"].into_iter().enumerate() {
            disk.create(next + 1 + i as u64, folder, name, false);
        }
        disk.create(next + 4, folder, "A", true);
        disk.create(next + 5, next + 4, "a.txt", false);
        next += 10;
        disk.rename(folder, DOCS, &format!("Round{round}"));
        if round % 2 == 1 {
            disk.rename(DOCS, PROJ, "docs");
        } else {
            disk.rename(DOCS, USERS, "docs");
        }
        disk.write(DEEPER_A);
        step(&mut store, &mut disk);
        if round % 3 == 2 {
            merge(&mut store, &disk);
        }
    }
}

#[test]
fn big_batches_settle_midway_and_merges_compact_names() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // A walked folder with many files, then the same again when the folder moves.
    disk.create(NEW, USERS, "many", true);
    for i in 0..MANY_FILES {
        disk.create(NEW + 1 + i, NEW, &format!("f{i:04}.txt"), false);
    }
    step(&mut store, &mut disk);
    disk.rename(NEW, PROJ, "many");
    step(&mut store, &mut disk);
    // Every merge packs the live names into one arena.
    merge(&mut store, &disk);
    assert_eq!(store.garbage().name_bytes, 0);
    assert_eq!(store.names_len(), disk.build(&excludes()).names_len());
    disk.delete_tree(NEW);
    step(&mut store, &mut disk);
}

/// A volume whose record reads fail a set number of times for chosen records, as a file busy or deleted
/// mid-read does. Everything else is the fake disk.
struct Flaky<'a> {
    disk: &'a mut Disk,
    /// Failures left, by record number.
    failures: HashMap<u64, u32>,
    /// Failures left when listing a folder, by the folder's record number.
    listing_failures: HashMap<u64, u32>,
}

impl VolumeState for Flaky<'_> {
    fn record(&mut self, reference: u64) -> Result<Option<Record>> {
        if let Some(left) = self.failures.get_mut(&mft::record_number(reference))
            && *left > 0
        {
            *left -= 1;
            anyhow::bail!("injected read failure");
        }
        self.disk.record(reference)
    }

    fn children(&mut self, folder: u64) -> Result<Vec<u64>> {
        if let Some(left) = self.listing_failures.get_mut(&mft::record_number(folder))
            && *left > 0
        {
            *left -= 1;
            anyhow::bail!("injected listing failure");
        }
        self.disk.children(folder)
    }

    fn holder(&mut self, parent: u64, name: &str) -> Option<u64> {
        self.disk.holder(parent, name)
    }

    fn modified(&mut self, reference: u64) -> Option<u64> {
        self.disk.modified(reference)
    }
}

#[test]
fn failed_groups_are_applied_again_until_they_work() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // A folder with a file in it, in two batches; the folder's record can't be read twice.
    disk.create(NEW, USERS, "dir", true);
    let first = journal::group(disk.take());
    disk.create(NEW + 1, NEW, "f.txt", false);
    let second = journal::group(disk.take());
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::from([(NEW, 2)]),
        listing_failures: HashMap::new(),
    };
    let (excludes, mut retries, mut stats) =
        (excludes(), Retries::default(), ApplyStats::default());

    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, first));
    assert_eq!(retries.len(), 1);
    // The retry fails again and the file waits on a folder the store doesn't have yet.
    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, second));
    assert_eq!(retries.len(), 1);
    assert!(!paths(&store).iter().any(|p| p.ends_with("dir")));
    // With nothing new to read, the third try applies the folder and walks what it holds.
    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, Vec::new()));
    assert!(retries.is_empty());
    assert_eq!(stats.errors, 2);
    assert_matches(&store, &disk);
}

#[test]
fn a_walk_that_fails_partway_is_started_again_whole() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // A folder with children arrives, and listing it fails once after the store has added it.
    disk.create(NEW, USERS, "dir", true);
    disk.create(NEW + 1, NEW, "f.txt", false);
    let groups = journal::group(disk.take());
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::new(),
        listing_failures: HashMap::from([(NEW, 1)]),
    };
    let (excludes, mut retries, mut stats) =
        (excludes(), Retries::default(), ApplyStats::default());

    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, groups));
    assert_eq!(retries.len(), 1);
    // The half-walked folder isn't left behind for the retry to take as already placed.
    assert!(!paths(&store).iter().any(|p| p.ends_with("dir")));
    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, Vec::new()));
    assert!(retries.is_empty());
    assert_matches(&store, &disk);
}

#[test]
fn an_uncover_that_fails_is_redone_by_placing_the_folder_again() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // C:\x\*\target hid C:\x\p\target; moving p out makes it visible, and listing `target` fails once.
    disk.rename(X_P, USERS, "p");
    let groups = journal::group(disk.take());
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::new(),
        listing_failures: HashMap::from([(TARGET, 1)]),
    };
    let (excludes, mut retries, mut stats) =
        (excludes(), Retries::default(), ApplyStats::default());

    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, groups));
    assert_eq!(retries.len(), 1);
    assert!(!paths(&store).iter().any(|p| p.starts_with(r"C:\Users\p")));
    assert!(!retries.apply(&mut store, &excludes, &mut flaky, &mut stats, Vec::new()));
    assert!(retries.is_empty());
    assert!(paths(&store).contains(&r"C:\Users\p\target\out.o".to_string()));
    assert_matches(&store, &disk);
}

#[test]
fn a_group_that_keeps_failing_runs_out_of_attempts() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(NEW, USERS, "dir", true);
    let mut groups = journal::group(disk.take());
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::from([(NEW, u32::MAX)]),
        listing_failures: HashMap::new(),
    };
    let (excludes, mut retries, mut stats) =
        (excludes(), Retries::default(), ApplyStats::default());

    for attempt in 1..=MAX_APPLY_ATTEMPTS {
        let exhausted = retries.apply(
            &mut store,
            &excludes,
            &mut flaky,
            &mut stats,
            std::mem::take(&mut groups),
        );
        // Only the last attempt asks for a rebuild, and the group stays queued until one happens.
        assert_eq!(
            exhausted,
            attempt == MAX_APPLY_ATTEMPTS,
            "attempt {attempt}"
        );
        assert_eq!(retries.len(), 1);
    }
    retries.clear();
    assert!(retries.is_empty());
}

/// Review (stage 3 pre-check), High: a rebuild's catch-up dropped the changes it couldn't apply and
/// reported success. Now they are carried into the live queue and applied once the volume answers, with no new
/// journal record to prompt it.
#[test]
fn changes_a_catch_up_leaves_failing_apply_later_without_new_records() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // A folder with a file is moved in, and listing it keeps failing through the whole catch-up.
    disk.create(NEW, USERS, "dir", true);
    disk.create(NEW + 1, NEW, "f.txt", false);
    let mut groups = journal::group(disk.take());
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::new(),
        listing_failures: HashMap::from([(NEW, MAX_APPLY_ATTEMPTS)]),
    };
    let (excludes, mut retries, mut stats) =
        (excludes(), Retries::default(), ApplyStats::default());
    // The catch-up's own retry loop, as `Follower::rebuild` runs it.
    let mut exhausted = false;
    while !exhausted {
        exhausted = retries.apply(
            &mut store,
            &excludes,
            &mut flaky,
            &mut stats,
            std::mem::take(&mut groups),
        );
    }
    assert!(!paths(&store).iter().any(|p| p.ends_with("dir")));
    // Handed over with fresh attempts: the live follower can try them again before asking for a rebuild.
    let mut live = retries.carried_over();
    assert_eq!(live.len(), 1);
    assert!(!live.apply(&mut store, &excludes, &mut flaky, &mut stats, Vec::new()));
    assert!(live.is_empty());
    assert_matches(&store, &disk);
}

#[test]
fn walking_and_moving_a_big_folder_each_sort_the_delta_once() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(NEW, USERS, "many", true);
    for i in 0..MANY_FILES {
        disk.create(NEW + 1 + i, NEW, &format!("f{i:04}.txt"), false);
    }
    // The folder's walk adds every file; the files' own records then find them already there (a second copy
    // would break the comparison with a fresh build in `step`).
    let sorts = store.settle_sorts;
    let stats = step(&mut store, &mut disk);
    assert_eq!(stats.folders_added, 1);
    assert_eq!(stats.files_added, MANY_FILES);
    assert_eq!(store.settle_sorts - sorts, 1);
    let sorts = store.settle_sorts;
    disk.rename(NEW, PROJ, "many");
    assert_eq!(step(&mut store, &mut disk).folders_moved, 1);
    assert_eq!(store.settle_sorts - sorts, 1);
}

/// Folders `many` and `other` hold files of the same names. The earlier subtree move sorted midway, after
/// 512 inserts and before the moved folder's own slot had an entry, so comparing a moved file with `other`'s
/// equal-named one walked into that empty slot and panicked.
#[test]
fn moving_a_big_folder_beside_a_sibling_with_the_same_file_names() {
    /// Record numbers of the sibling folder and its files, clear of the big folder's range.
    const SIBLING: u64 = NEW + MANY_FILES + 1;
    const SIBLING_FILES: u64 = 8;
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(SIBLING, USERS, "other", true);
    for i in 0..SIBLING_FILES {
        disk.create(SIBLING + 1 + i, SIBLING, &format!("f{i:04}.txt"), false);
    }
    step(&mut store, &mut disk);
    disk.create(NEW, USERS, "many", true);
    for i in 0..MANY_FILES {
        disk.create(NEW + 1 + i, NEW, &format!("f{i:04}.txt"), false);
    }
    step(&mut store, &mut disk);
    // A rename in place: the new slot's parent is the sibling's parent, so the comparison of equal names
    // reaches the two folders' own entries.
    disk.rename(NEW, USERS, "moved");
    assert_eq!(step(&mut store, &mut disk).folders_moved, 1);
    merge(&mut store, &disk);
}

#[test]
fn pending_names_are_found_before_a_settle_and_forgotten_after_a_removal() {
    let mut store = tree().build(&excludes());
    let users = store.folder_slot_by_record(USERS).unwrap();
    let docs = store.folder_slot_by_record(DOCS).unwrap();
    let name = |i: u64| format!("f{i:04}.txt");
    let ids: Vec<u32> = (0..MANY_FILES)
        .map(|i| store.insert_file(users, &name(i), 1, 0).unwrap())
        .collect();
    // Nothing has sorted yet, and every added file is still found.
    assert_eq!(store.settle_sorts, 0);
    for i in [0, 1, MANY_FILES / 2, MANY_FILES - 1] {
        assert_eq!(store.find(false, users, &name(i)), Some(ids[i as usize]));
    }
    // Kind and parent are part of the name's identity.
    assert_eq!(store.find(true, users, &name(0)), None);
    assert_eq!(store.find(false, docs, &name(0)), None);
    store.remove_file(ids[5]);
    assert_eq!(store.find(false, users, &name(5)), None);
    store.settle();
    assert_eq!(store.settle_sorts, 1);
    assert!(store.pending_by_name.is_empty());
    assert_eq!(store.find(false, users, &name(7)), Some(ids[7]));
}

#[test]
fn a_prefetched_batch_applied_in_slices_reads_nothing_under_the_lock() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(NEW, USERS, "new.txt", false);
    disk.write(USERS_A);
    disk.delete(DOCS_A);
    // A folder in from the excluded Temp (its walk is the long read), then a file made inside it.
    disk.rename(INCOMING, USERS, "incoming");
    disk.create(NEW + 1, INCOMING_SUB, "g.bin", false);
    disk.rename(DEEPER_A, DEEP, "moved.txt");
    let groups = journal::group(disk.take());
    let excludes = excludes();
    let (mut retries, mut stats) = (Retries::default(), ApplyStats::default());

    let mut live_reads = 0;
    // One group per slice, so each slice is gathered after the earlier ones are in the store, as the
    // follower's slices are.
    for slice in retries.begin(groups).chunks(1) {
        let gathered = gather(&mut disk, &store, &excludes, slice.iter().map(|(g, _)| g));
        let mut volume = Prefetched::new(gathered, &mut disk);
        let exhausted = retries.apply_chunk(&mut store, &excludes, &mut volume, &mut stats, slice);
        live_reads += volume.live_reads;
        assert!(!exhausted);
    }
    assert_eq!(stats.errors, 0, "{:?}", stats.last_error);
    assert!(retries.is_empty());
    assert_eq!(live_reads, 0, "reads that waited for the write lock");
    assert_matches(&store, &disk);
}

#[test]
fn a_prefetch_that_guesses_wrong_falls_back_to_reading_live() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    // A folder moved out from under a full-path exclusion: `uncover` lists it, which the gather doesn't
    // guess, so that read happens live.
    disk.rename(X_P, USERS, "p");
    disk.delete(DOCS_A);
    let groups = journal::group(disk.take());
    let excludes = excludes();
    let (mut retries, mut stats) = (Retries::default(), ApplyStats::default());
    let slice = retries.begin(groups);
    let gathered = gather(&mut disk, &store, &excludes, slice.iter().map(|(g, _)| g));
    let mut volume = Prefetched::new(gathered, &mut disk);
    retries.apply_chunk(&mut store, &excludes, &mut volume, &mut stats, &slice);
    assert!(volume.live_reads > 0);
    assert_eq!(stats.errors, 0, "{:?}", stats.last_error);
    assert_matches(&store, &disk);
}

#[test]
fn a_failed_read_is_cached_and_the_group_is_retried_with_a_fresh_gather() {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(NEW, USERS, "f.txt", false);
    let groups = journal::group(disk.take());
    let excludes = excludes();
    let (mut retries, mut stats) = (Retries::default(), ApplyStats::default());
    let slice = retries.begin(groups);
    let mut flaky = Flaky {
        disk: &mut disk,
        failures: HashMap::from([(NEW, 1)]),
        listing_failures: HashMap::new(),
    };
    let gathered = gather(&mut flaky, &store, &excludes, slice.iter().map(|(g, _)| g));
    let mut volume = Prefetched::new(gathered, &mut flaky);
    assert!(!retries.apply_chunk(&mut store, &excludes, &mut volume, &mut stats, &slice));
    assert_eq!(retries.len(), 1);
    assert_eq!(volume.live_reads, 0, "the failure came from the gather");
    // The next slice begins with the failed group, gathered again, and now it reads.
    let again = retries.begin(Vec::new());
    assert_eq!(again[0].1, 1, "one attempt used");
    let gathered = gather(&mut flaky, &store, &excludes, again.iter().map(|(g, _)| g));
    let mut volume = Prefetched::new(gathered, &mut flaky);
    retries.apply_chunk(&mut store, &excludes, &mut volume, &mut stats, &again);
    assert!(retries.is_empty());
    assert_matches(&store, flaky.disk);
}
