//! The saved index: a round trip through a store with a delta, tombstones, and dead folder slots; every
//! rejection the loader makes; and a fuzz-style pass over a saved file that flips bytes and truncates it, which
//! must never panic.
use super::*;
use crate::{
    apply::tests::{
        DOCS, Disk, MANY_FILES, NEW, PROJ, USERS, USERS_A, answers, excludes, folder_securities,
        snapshot, step, tree,
    },
    base::LARGE_SIZE,
    exclude::Excludes,
    store::{FLAG_DIRECTORY, extension},
};

/// The journal position the test stores are saved at.
pub(crate) const POSITION: Position = Position {
    journal_id: 0x01D9_3C4B_5A69_7887,
    next_usn: 4096,
};
/// How far past the saved position the test journal runs.
const JOURNAL_AHEAD: i64 = 1 << 20;

pub(crate) fn identity() -> Identity {
    Identity {
        guid_path: r"\\?\Volume{6f1c2a3e-8d4b-4c5a-9e7f-1a2b3c4d5e6f}\".into(),
        serial: 0x1C2B_3A49_5867_7685,
    }
}

/// The journal as a live volume would report it: same ID, covering the saved position.
pub(crate) fn covering_journal() -> JournalInfo {
    JournalInfo {
        id: POSITION.journal_id,
        first_usn: 0,
        next_usn: POSITION.next_usn + JOURNAL_AHEAD,
        lowest_valid_usn: 0,
        maximum_size: JOURNAL_AHEAD as u64,
    }
}

fn expected(identity: &Identity) -> Expected<'_> {
    Expected {
        identity,
        exclusions: excludes().fingerprint(),
        journal: Some(covering_journal()),
    }
}

/// A store with everything a live store carries between merges: a delta, tombstones, dead folder slots, and
/// names in both arenas. Returned with the fake disk it matches.
pub(crate) fn churned() -> (Store, Disk) {
    let mut disk = tree();
    let mut store = disk.build(&excludes());
    disk.create(NEW, USERS, "new folder", true);
    disk.create(NEW + 1, NEW, "Ünïcode.txt", false);
    disk.create(NEW + 2, NEW, "b.md", false);
    // A folder move gives the subtree fresh slots and leaves the old ones dead.
    disk.rename(DOCS, PROJ, "docs");
    disk.delete(USERS_A);
    step(&mut store, &mut disk);
    assert!(store.delta_len() > 0);
    assert!(store.garbage().tombstones > 0 && store.garbage().dead_slots > 0);
    store.set_position(Some(POSITION));
    (store, disk)
}

pub(crate) fn saved(store: &Store) -> Vec<u8> {
    let mut bytes = Vec::new();
    let written = write(&mut bytes, store, &identity(), excludes().fingerprint()).unwrap();
    assert_eq!(written, bytes.len() as u64);
    bytes
}

/// Load a file's bytes as a mapped file would be: the store's columns view a copy of them.
fn read_bytes(bytes: &[u8], expected: &Expected) -> Result<Store, Reject> {
    read(Arc::new(bytes.to_vec()), expected)
}

pub(crate) fn load(bytes: &[u8]) -> Result<Store, Reject> {
    read_bytes(bytes, &expected(&identity()))
}

/// Recompute the checksum after an edit, so the edit reaches the checks behind it.
fn reseal(bytes: &mut [u8]) {
    let body = bytes.len() - CHECKSUM_BYTES as usize;
    let crc = crc32fast::hash(&bytes[..body]);
    bytes[body..].copy_from_slice(&crc.to_le_bytes());
}

/// Where the sections sit in a saved file, read back from its header.
fn layout(bytes: &[u8]) -> Layout {
    Layout::new(&Header::from_bytes(
        bytes[..FIXED_HEADER].try_into().unwrap(),
    ))
}

fn entry_count(bytes: &[u8]) -> usize {
    u32_at(bytes, header_at::ENTRIES) as usize
}

fn folder_count(bytes: &[u8]) -> usize {
    u32_at(bytes, header_at::FOLDERS) as usize
}

/// Element `i`'s place in a column of `width`-byte elements.
fn at(section: Section, width: usize, i: usize) -> usize {
    section.at as usize + width * i
}

#[test]
fn a_saved_store_loads_as_the_same_index_and_keeps_following() {
    let (store, mut disk) = churned();
    let bytes = saved(&store);
    let mut loaded = load(&bytes).unwrap();
    assert_eq!(snapshot(&loaded), snapshot(&store));
    assert_eq!(folder_securities(&loaded), folder_securities(&store));
    assert!(folder_securities(&loaded).iter().all(|(_, id)| *id != 0));
    assert_eq!(answers(&loaded), answers(&store));
    assert_eq!(loaded.len(), store.len());
    assert_eq!(loaded.folder_count(), store.folder_count());
    assert_eq!(loaded.position(), Some(POSITION));
    // Saved as a merge: no delta, no garbage, one arena.
    assert_eq!(loaded.delta_len(), 0);
    assert_eq!(loaded.garbage().tombstones + loaded.garbage().dead_slots, 0);
    // Saving the loaded store again gives the same bytes.
    assert_eq!(saved(&loaded), bytes);
    // The loaded store takes live changes like a built one (`step` compares with a fresh build each time).
    disk.create(NEW + 3, NEW, "later.txt", false);
    disk.rename(NEW, DOCS, "moved");
    step(&mut loaded, &mut disk);
    disk.delete_tree(NEW);
    step(&mut loaded, &mut disk);
}

#[test]
fn a_store_without_a_position_or_mid_batch_is_not_saved() {
    let (mut store, _) = churned();
    store.set_position(None);
    assert!(write(Vec::new(), &store, &identity(), 0).is_err());
    // Inserts not yet sorted in (`settle`) mean a batch is half applied.
    store.set_position(Some(POSITION));
    store.pending.push(0);
    assert!(write(Vec::new(), &store, &identity(), 0).is_err());
}

#[test]
fn header_mismatches_are_rejected() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let mut bad = bytes.clone();
    bad[0] ^= 1;
    assert!(matches!(load(&bad), Err(Reject::Magic)));
    let mut bad = bytes.clone();
    set_u32(&mut bad, header_at::FORMAT, FORMAT_VERSION + 1);
    assert!(matches!(load(&bad), Err(Reject::Version(_))));
    let mut bad = bytes.clone();
    set_u32(&mut bad, header_at::COLLATION, COLLATION_VERSION + 1);
    assert!(matches!(load(&bad), Err(Reject::Collation(_))));

    let id = identity();
    let other_exclusions = Excludes::from_patterns(&[".git".into()]).fingerprint();
    let expect = Expected {
        exclusions: other_exclusions,
        ..expected(&id)
    };
    assert!(matches!(
        read_bytes(&bytes, &expect),
        Err(Reject::Exclusions)
    ));

    let other_guid = Identity {
        guid_path: r"\\?\Volume{00000000-0000-0000-0000-000000000000}\".into(),
        ..identity()
    };
    let r = read_bytes(&bytes, &expected(&other_guid));
    assert!(matches!(r, Err(Reject::Volume)));
    let reformatted = Identity {
        serial: identity().serial + 1,
        ..identity()
    };
    let r = read_bytes(&bytes, &expected(&reformatted));
    assert!(matches!(r, Err(Reject::Volume)));
}

#[test]
fn the_exclusion_fingerprint_ignores_order_and_sees_changes() {
    let a = Excludes::from_patterns(&[".git".into(), r"C:\Temp".into()]);
    let b = Excludes::from_patterns(&[r"C:\Temp".into(), ".git".into()]);
    let c = Excludes::from_patterns(&[".git".into(), r"C:\Tmp".into()]);
    assert_eq!(a.fingerprint(), b.fingerprint());
    assert_ne!(a.fingerprint(), c.fingerprint());
}

#[test]
fn a_journal_that_no_longer_covers_the_position_means_a_rebuild() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let id = identity();
    let with = |journal| Expected {
        journal,
        ..expected(&id)
    };
    let wrapped = JournalInfo {
        first_usn: POSITION.next_usn + 8,
        ..covering_journal()
    };
    let r = read_bytes(&bytes, &with(Some(wrapped)));
    assert!(matches!(r, Err(Reject::Journal(Gap::Wrapped))));
    let replaced = JournalInfo {
        id: POSITION.journal_id + 1,
        ..covering_journal()
    };
    let r = read_bytes(&bytes, &with(Some(replaced)));
    assert!(matches!(r, Err(Reject::Journal(Gap::Replaced))));
    let rolled_back = JournalInfo {
        next_usn: POSITION.next_usn - 8,
        ..covering_journal()
    };
    let r = read_bytes(&bytes, &with(Some(rolled_back)));
    assert!(matches!(r, Err(Reject::Journal(Gap::RolledBack))));
    let r = read_bytes(&bytes, &with(None));
    assert!(matches!(r, Err(Reject::Journal(Gap::Inactive))));
    // Exactly at the journal's end is still covered: nothing to catch up.
    let at_end = JournalInfo {
        next_usn: POSITION.next_usn,
        ..covering_journal()
    };
    assert!(read_bytes(&bytes, &with(Some(at_end))).is_ok());
}

#[test]
fn a_flipped_byte_fails_the_checksum() {
    let (store, _) = churned();
    let mut bytes = saved(&store);
    let at = layout(&bytes).names.at as usize;
    bytes[at] ^= 0x20;
    assert!(matches!(load(&bytes), Err(Reject::Checksum)));
    // The checksum itself, too.
    let last = bytes.len() - 1;
    let mut bytes = saved(&store);
    bytes[last] ^= 1;
    assert!(matches!(load(&bytes), Err(Reject::Checksum)));
}

#[test]
fn out_of_range_parents_and_names_are_rejected_past_a_good_checksum() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let l = layout(&bytes);
    let last = entry_count(&bytes) - 1;
    let name_bytes = u32_at(&bytes, header_at::NAME_BYTES);

    let mut bad = bytes.clone();
    set_u32(&mut bad, at(l.parent, 4, last), folder_count(&bytes) as u32);
    reseal(&mut bad);
    assert!(matches!(load(&bad), Err(Reject::Corrupt(_))));

    let mut bad = bytes.clone();
    set_u32(&mut bad, at(l.name_start, 4, last), name_bytes);
    reseal(&mut bad);
    assert!(matches!(load(&bad), Err(Reject::Corrupt(_))));

    // A folder slot naming an entry past the end.
    let mut bad = bytes.clone();
    set_u32(
        &mut bad,
        at(l.folder_entry, 4, 1),
        entry_count(&bytes) as u32,
    );
    reseal(&mut bad);
    assert!(matches!(load(&bad), Err(Reject::Corrupt(_))));

    // A folder slot's parent past the slots.
    let mut bad = bytes.clone();
    set_u32(&mut bad, at(l.folder_parent, 4, 1), u32::MAX - 1);
    reseal(&mut bad);
    assert!(matches!(load(&bad), Err(Reject::Corrupt(_))));
}

/// Swap entries `a` and `b` in every entry column.
fn swap_entries(bytes: &mut [u8], a: usize, b: usize) {
    let l = layout(bytes);
    for (section, width) in [
        (l.name_start, 4),
        (l.parent, 4),
        (l.name_len, 2),
        (l.extension, 2),
        (l.flags, 1),
        (l.modified, 8),
    ] {
        let (x, y) = (at(section, width, a), at(section, width, b));
        let first = bytes[x..x + width].to_vec();
        bytes.copy_within(y..y + width, x);
        bytes[y..y + width].copy_from_slice(&first);
    }
}

/// Review (stage 3 pre-check), Medium: a file whose checksum is right but whose writer broke the name
/// order loaded, and later edits binary-searched the wrong order.
#[test]
fn entries_out_of_name_order_are_rejected_past_a_good_checksum() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let l = layout(&bytes);
    let (a, b) = (entry_count(&bytes) - 2, entry_count(&bytes) - 1);
    // The last two entries are files with different names, so swapping them breaks only the order.
    assert_eq!(bytes[at(l.flags, 1, a)] as u16 & FLAG_DIRECTORY, 0);
    assert_eq!(bytes[at(l.flags, 1, b)] as u16 & FLAG_DIRECTORY, 0);
    let start = u32_at(&bytes, at(l.name_start, 4, a)) as usize;
    assert_ne!(u32_at(&bytes, at(l.name_start, 4, b)) as usize, start);

    // Swap the entries and their names, keeping the names packed so only the order is wrong.
    let mut swapped = bytes.clone();
    swap_entries(&mut swapped, a, b);
    let (len_a, len_b) = (
        u16_at(&bytes, at(l.name_len, 2, a)) as usize,
        u16_at(&bytes, at(l.name_len, 2, b)) as usize,
    );
    let names = l.names.at as usize + start;
    let (name_a, name_b) = (
        bytes[names..names + len_a].to_vec(),
        bytes[names + len_a..names + len_a + len_b].to_vec(),
    );
    swapped[names..names + len_b].copy_from_slice(&name_b);
    swapped[names + len_b..names + len_b + len_a].copy_from_slice(&name_a);
    set_u32(&mut swapped, at(l.name_start, 4, a), start as u32);
    set_u32(&mut swapped, at(l.name_start, 4, b), (start + len_b) as u32);
    reseal(&mut swapped);
    assert!(
        matches!(load(&swapped), Err(Reject::Corrupt(m)) if m.contains("out of name order")),
        "a swapped pair"
    );

    // A duplicated entry shares the previous name, as an equal neighbour would, but leaves its own name's bytes
    // to no entry.
    let mut duplicated = bytes.clone();
    for (section, width) in [
        (l.name_start, 4),
        (l.parent, 4),
        (l.name_len, 2),
        (l.extension, 2),
        (l.flags, 1),
        (l.modified, 8),
    ] {
        duplicated.copy_within(
            at(section, width, a)..at(section, width, b),
            at(section, width, b),
        );
    }
    reseal(&mut duplicated);
    assert!(
        matches!(load(&duplicated), Err(Reject::Corrupt(m)) if m.contains("names end at")),
        "a duplicate"
    );
    assert!(load(&bytes).is_ok());

    // Two equal names that already share their bytes, moved under one folder: a duplicate the order check
    // catches.
    let store = with_equal_names();
    let bytes = saved(&store);
    let l = layout(&bytes);
    let entries = store.base_entries();
    let pair = (1..entries.len())
        .find(|&i| entries[i].name_start == entries[i - 1].name_start)
        .unwrap();
    let mut duplicated = bytes.clone();
    let parent = u32_at(&bytes, at(l.parent, 4, pair - 1));
    set_u32(&mut duplicated, at(l.parent, 4, pair), parent);
    reseal(&mut duplicated);
    assert!(
        matches!(load(&duplicated), Err(Reject::Corrupt(m)) if m.contains("out of name order")),
        "a duplicate sharing its name"
    );
}

/// A store whose files under two folders have the same names, so neighbours in name order are equal.
fn with_equal_names() -> Store {
    let mut disk = tree();
    disk.create(NEW, USERS, "one", true);
    disk.create(NEW + 1, USERS, "two", true);
    for (i, name) in ["index.js", "main.js", "readme.md", "x"].iter().enumerate() {
        disk.create(NEW + 2 + 2 * i as u64, NEW, name, false);
        disk.create(NEW + 3 + 2 * i as u64, NEW + 1, name, false);
    }
    let mut store = disk.build(&excludes());
    store.set_position(Some(POSITION));
    store
}

/// Equal neighbouring names are stored once at build, merge, and save, load back sharing their bytes, and a
/// shared offset with another length is refused.
#[test]
fn equal_neighbouring_names_share_their_bytes() {
    let store = with_equal_names();
    let shared = |s: &Store| {
        s.base_entries()
            .windows(2)
            .filter(|p| p[0].name_start == p[1].name_start)
            .count()
    };
    let entries = store.base_entries();
    let equal = (entries.windows(2))
        .filter(|p| store.name_bytes(&p[0]) == store.name_bytes(&p[1]))
        .count();
    // At least the four names under both new folders.
    assert!(equal >= 4, "{equal} equal neighbours");
    assert_eq!(shared(&store), equal);
    assert!(store.name_index.packed);
    let unshared: usize = entries.iter().map(|e| e.name_len as usize).sum();
    let saved_names: usize = (1..entries.len())
        .filter(|&i| entries[i].name_start == entries[i - 1].name_start)
        .map(|i| entries[i].name_len as usize)
        .sum();
    assert_eq!(store.names.len(), unshared - saved_names);

    let bytes = saved(&store);
    assert_eq!(
        u32_at(&bytes, header_at::NAME_BYTES) as usize,
        store.names.len()
    );
    let loaded = load(&bytes).unwrap();
    assert_eq!(snapshot(&loaded), snapshot(&store));
    assert_eq!(answers(&loaded), answers(&store));
    assert_eq!(shared(&loaded), equal);
    assert!(loaded.name_index.packed);
    let mut merged = store;
    let m = merged.merged().unwrap();
    merged.install(m);
    assert_eq!(shared(&merged), equal);

    // An entry at the previous entry's start but with another length.
    let l = layout(&bytes);
    let loaded_entries = loaded.base_entries();
    let pair = (1..loaded_entries.len())
        .find(|&i| loaded_entries[i].name_start == loaded_entries[i - 1].name_start)
        .unwrap();
    let mut bad = bytes.clone();
    let len = u16_at(&bad, at(l.name_len, 2, pair));
    set_u16(&mut bad, at(l.name_len, 2, pair), len - 1);
    reseal(&mut bad);
    assert!(
        matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("not right after")),
        "a shared start with another length"
    );
}

/// The extension column says what each name does: an id the table doesn't hold, one for another extension, an
/// extension on a name without one, and a table with a repeat or an uppercase letter are all refused.
#[test]
fn the_extension_column_must_agree_with_the_names() {
    let store = with_equal_names();
    let bytes = saved(&store);
    let l = layout(&bytes);
    let extensions = u32_at(&bytes, header_at::EXTENSIONS) as usize;
    // Each distinct extension once, case folded ("a.txt" and "A.TXT" share one).
    let mut distinct = HashSet::new();
    let entries = store.base_entries();
    for e in &entries {
        if let Some(ext) = extension(e, store.name_bytes(e)) {
            distinct.insert(ext.to_ascii_lowercase());
        }
    }
    assert_eq!(extensions, distinct.len());
    assert!(extensions >= 2);
    let ids: Vec<u16> = (0..entry_count(&bytes))
        .map(|i| u16_at(&bytes, at(l.extension, 2, i)))
        .collect();
    let file = ids.iter().position(|&id| id == 1).unwrap();
    let plain = (0..ids.len())
        .find(|&i| ids[i] == NO_EXTENSION && entries[i].is_directory())
        .unwrap();
    for (entry, id, why) in [
        (file, extensions as u16 + 1, "an id past the table"),
        (file, 2, "another extension"),
        (plain, 1, "an extension on a folder"),
        (file, NO_EXTENSION, "no extension on a file with one"),
        (plain, OTHER_EXTENSION, "an unlisted extension on a folder"),
    ] {
        let mut bad = bytes.clone();
        set_u16(&mut bad, at(l.extension, 2, entry), id);
        reseal(&mut bad);
        assert!(
            matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("extension id")),
            "{why}"
        );
    }
    // OTHER_EXTENSION is right for any file with an extension: queries test its name.
    let mut other = bytes.clone();
    set_u16(&mut other, at(l.extension, 2, file), OTHER_EXTENSION);
    reseal(&mut other);
    assert!(load(&other).is_ok());

    // The table's extensions as (offset in the file, length).
    let mut place = l.extension_bytes.at as usize;
    let table: Vec<(usize, usize)> = (0..extensions)
        .map(|i| {
            let len = bytes[l.extension_lengths.at as usize + i] as usize;
            place += len;
            (place - len, len)
        })
        .collect();
    let mut upper = bytes.clone();
    upper[table[0].0] = upper[table[0].0].to_ascii_uppercase();
    assert_ne!(upper[table[0].0], bytes[table[0].0]);
    // Two extensions of one length ("txt" and "bin"), the second made a copy of the first.
    let (a, b) = (0..extensions)
        .flat_map(|a| (a + 1..extensions).map(move |b| (a, b)))
        .find(|&(a, b)| table[a].1 == table[b].1)
        .unwrap();
    let mut repeat = bytes.clone();
    repeat.copy_within(table[a].0..table[a].0 + table[a].1, table[b].0);
    for (mut bad, why) in [(upper, "an uppercase letter"), (repeat, "a repeat")] {
        reseal(&mut bad);
        assert!(
            matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("table extension")),
            "{why}"
        );
    }
}

/// Review of step 8a: a sealed file whose root slot held another record loaded, and every later change
/// under the volume's root (record 5) was dropped as under an unknown folder. Nonzero padding and an extension
/// table larger than its limits are refused too, the latter before anything is allocated from it.
#[test]
fn a_root_under_another_record_bad_padding_and_an_oversized_table_are_refused() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let l = layout(&bytes);

    let mut bad = bytes.clone();
    let root = at(l.folder_reference, 8, ROOT_SLOT as usize);
    let reference = u64::from_le_bytes(bad[root..root + 8].try_into().unwrap());
    // The record number is the reference's low 48 bits (`mft::record_number`); keep the sequence.
    let unused_record = 4000u64;
    set_u64(
        &mut bad,
        root,
        reference & !0xFFFF_FFFF_FFFF | unused_record,
    );
    reseal(&mut bad);
    assert!(
        matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("root slot")),
        "the root under another record"
    );

    let mut bad = bytes.clone();
    let padding = (l.name_start.at - 1) as usize;
    assert!(
        padding >= l.text.at as usize + l.text.len as usize,
        "no padding before the first column"
    );
    bad[padding] = 1;
    reseal(&mut bad);
    assert!(
        matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("padding")),
        "nonzero padding"
    );

    let mut bad = bytes.clone();
    set_u32(&mut bad, header_at::EXTENSIONS, 0);
    set_u32(&mut bad, header_at::EXTENSION_BYTES, u32::MAX);
    assert!(
        matches!(load(&bad), Err(Reject::Corrupt(m)) if m.contains("extension table")),
        "an impossible table"
    );
}

#[test]
fn every_section_starts_on_an_eight_byte_boundary() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let l = layout(&bytes);
    let sections = [
        l.name_start,
        l.parent,
        l.name_len,
        l.extension,
        l.flags,
        l.modified,
        l.size,
        l.names,
        l.folder_entry,
        l.folder_parent,
        l.folder_reference,
        l.folder_security,
        l.large_entry,
        l.large_size,
        l.extension_lengths,
        l.extension_bytes,
    ];
    let mut end = l.text.at + l.text.len;
    for s in sections {
        assert_eq!(s.at % SECTION_ALIGN, 0, "{s:?}");
        assert!(s.at >= end && s.at - end < SECTION_ALIGN, "{s:?}");
        end = s.at + s.len;
    }
    assert_eq!(l.file_len(), bytes.len() as u64);
}

/// Sizes of 4 GiB or more round-trip through the side table (the base's and the delta's, after writes on the
/// fake disk), and a side table that disagrees with the column, or a folder with a size, is refused.
#[test]
fn large_sizes_round_trip_and_a_side_table_that_disagrees_is_refused() {
    let (mut store, mut disk) = churned();
    for _ in 0..6 {
        disk.write(NEW + 1);
        disk.write(NEW + 2);
    }
    step(&mut store, &mut disk);
    let bytes = saved(&store);
    let l = layout(&bytes);
    let large = u32_at(&bytes, header_at::LARGE_SIZES) as usize;
    assert!(large >= 2, "{large} large sizes");
    let loaded = load(&bytes).unwrap();
    assert_eq!(snapshot(&loaded), snapshot(&store));
    assert!(snapshot(&loaded).iter().any(|e| e.3 >= 1 << 32));

    let first_large = u32_at(&bytes, l.large_entry.at as usize) as usize;
    let folder = 0; // the root, which sorts first
    type Damage = Box<dyn Fn(&mut [u8])>;
    let damages: [(&str, Damage); 4] = [
        (
            "a large entry unmarked in the column",
            Box::new(move |b| set_u32(b, at(l.size, 4, first_large), 7)),
        ),
        (
            "a size marked large outside the table",
            Box::new(move |b| set_u32(b, at(l.size, 4, folder + 1), LARGE_SIZE)),
        ),
        (
            "a large size below the mark",
            Box::new(move |b| set_u64(b, l.large_size.at as usize, 9)),
        ),
        (
            "a folder with a size",
            Box::new(move |b| set_u32(b, at(l.size, 4, folder), 5)),
        ),
    ];
    for (why, damage) in damages {
        let mut bad = bytes.clone();
        damage(&mut bad);
        reseal(&mut bad);
        assert!(
            matches!(load(&bad), Err(Reject::Corrupt(_))),
            "{why} was accepted"
        );
    }
}

#[test]
fn a_parent_cycle_is_rejected() {
    let (store, _) = churned();
    let bytes = saved(&store);
    let l = layout(&bytes);
    assert!(folder_count(&bytes) >= 3);
    // Slots 1 and 2 each name the other as parent, and their entries agree, so only the cycle is wrong.
    let mut bad = bytes.clone();
    for (slot, parent) in [(1usize, 2u32), (2, 1)] {
        set_u32(&mut bad, at(l.folder_parent, 4, slot), parent);
        let entry = u32_at(&bad, at(l.folder_entry, 4, slot)) as usize;
        set_u32(&mut bad, at(l.parent, 4, entry), parent);
    }
    reseal(&mut bad);
    let Err(Reject::Corrupt(why)) = load(&bad) else {
        panic!("a cycle loaded");
    };
    assert!(why.contains("cycle"), "{why}");
    // A folder that is its own parent.
    let mut bad = bytes.clone();
    set_u32(&mut bad, at(l.folder_parent, 4, 1), 1);
    let entry = u32_at(&bad, at(l.folder_entry, 4, 1)) as usize;
    set_u32(&mut bad, at(l.parent, 4, entry), 1);
    reseal(&mut bad);
    assert!(matches!(load(&bad), Err(Reject::Corrupt(_))));
}

#[test]
fn truncated_files_are_rejected() {
    let (store, _) = churned();
    let bytes = saved(&store);
    for len in [
        0,
        7,
        FIXED_HEADER,
        FIXED_HEADER + 10,
        bytes.len() / 2,
        bytes.len() - 1,
    ] {
        let short = &bytes[..len];
        assert!(
            matches!(load(short), Err(Reject::Length { .. })),
            "at {len}"
        );
    }
}

/// A small deterministic generator (xorshift64*, Vigna 2014), so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Fuzz rounds of each kind. A round is a read of a file a few tens of KB long.
const FUZZ_ROUNDS: usize = 2_000;
/// The most bytes one round changes.
const MAX_FLIPS: usize = 8;

/// Use a store that loaded from damaged bytes the way the follower and queries would; none of it may panic.
fn exercise(store: &mut Store) {
    let _ = snapshot(store);
    let _ = answers(store);
    let _ = write(Vec::new(), store, &identity(), 0);
    if let Ok(merged) = store.merged() {
        store.install(merged);
    }
}

#[test]
fn damaged_files_never_panic_the_loader() {
    let mut disk = tree();
    disk.create(NEW, USERS, "many", true);
    for i in 0..MANY_FILES / 4 {
        disk.create(NEW + 1 + i, NEW, &format!("f{i:04}.txt"), false);
    }
    let mut store = disk.build(&excludes());
    disk.rename(DOCS, PROJ, "docs");
    step(&mut store, &mut disk);
    store.set_position(Some(POSITION));
    let bytes = saved(&store);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut loaded, mut rejected) = (0usize, 0usize);
    for round in 0..3 * FUZZ_ROUNDS {
        let mut bad = bytes.clone();
        let kind = round % 3;
        if kind == 2 {
            // Truncated.
            bad.truncate(rng.below(bytes.len()));
            assert!(load(&bad).is_err());
            rejected += 1;
            continue;
        }
        for _ in 0..1 + rng.below(MAX_FLIPS) {
            let at = rng.below(bad.len());
            bad[at] ^= 1 << rng.below(8);
        }
        // Half the rounds reseal, so the damage reaches the checks behind the checksum.
        if kind == 1 {
            reseal(&mut bad);
        }
        match load(&bad) {
            Ok(mut store) => {
                loaded += 1;
                exercise(&mut store);
            }
            Err(_) => rejected += 1,
        }
    }
    // Resealed flips inside dates and other unchecked fields load, and the rest are caught.
    assert!(
        loaded > 0 && rejected > FUZZ_ROUNDS,
        "{loaded} loaded, {rejected} rejected"
    );
}
