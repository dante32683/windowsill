use super::*;

// Expiry, totals, and clear. Clocks are plain nanosecond numbers handed to the functions: no test waits.

const NANOS_PER_DAY: u128 = 24 * 60 * 60 * 1_000_000_000;
const NOW: u128 = 100 * NANOS_PER_DAY;

/// A completed record made at `created` with `retention`, keeping `bytes` of original.
fn dated_record(
    store: &Store,
    id: u128,
    created: u128,
    retention: Retention,
    bytes: u64,
) -> Record {
    let mut record = synthetic_record(store, id, true);
    record.created = created;
    record.retention = retention;
    record.bytes = bytes;
    fs::write(
        store.record_path(&record.id),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    record
}

fn temp_store(dir: &Path) -> (StoreOptions, Store) {
    let input = dir.join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.join("undo")),
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    (options, store)
}

#[test]
fn a_record_expires_at_its_retention_and_a_backwards_clock_expires_nothing() {
    let created = 5 * NANOS_PER_DAY;
    assert!(!expired(
        created,
        Retention::Normal,
        created + 30 * NANOS_PER_DAY - 1
    ));
    assert!(expired(
        created,
        Retention::Normal,
        created + 30 * NANOS_PER_DAY
    ));
    assert!(!expired(
        created,
        Retention::Redaction,
        created + NANOS_PER_DAY - 1
    ));
    assert!(expired(
        created,
        Retention::Redaction,
        created + NANOS_PER_DAY
    ));
    assert!(!expired(created, Retention::Redaction, 0));
}

#[test]
fn pruning_drops_expired_records_by_class_and_deletes_their_backups() {
    let dir = tempfile::tempdir().unwrap();
    let (_, store) = temp_store(dir.path());
    let alive =
        |r: &Record| store.record_path(&r.id).exists() && store.root.join(&r.backup).exists();
    let gone =
        |r: &Record| !store.record_path(&r.id).exists() && !store.root.join(&r.backup).exists();
    let normal_old = dated_record(&store, 1, NOW - 31 * NANOS_PER_DAY, Retention::Normal, 1);
    let normal_new = dated_record(&store, 2, NOW - 29 * NANOS_PER_DAY, Retention::Normal, 1);
    let redaction_old = dated_record(&store, 3, NOW - 2 * NANOS_PER_DAY, Retention::Redaction, 1);
    let redaction_new = dated_record(&store, 4, NOW - NANOS_PER_DAY / 2, Retention::Redaction, 1);
    // Unfinished transactions never expire, however old.
    let unresolved = synthetic_record(&store, 5, false);
    store.prune(DEFAULT_CAP, NOW).unwrap();
    assert!(gone(&normal_old));
    assert!(alive(&normal_new));
    assert!(gone(&redaction_old));
    assert!(alive(&redaction_new));
    assert!(store.record_path(&unresolved.id).exists());
}

#[test]
fn an_expired_record_goes_even_when_it_is_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let (_, store) = temp_store(dir.path());
    let only = dated_record(&store, 1, NOW - 40 * NANOS_PER_DAY, Retention::Normal, 1);
    store.prune(DEFAULT_CAP, NOW).unwrap();
    assert!(!store.record_path(&only.id).exists());
}

#[test]
fn a_journal_without_a_retention_field_reads_as_normal() {
    let dir = tempfile::tempdir().unwrap();
    let (_, store) = temp_store(dir.path());
    let old_format = dated_record(&store, 1, NOW - 31 * NANOS_PER_DAY, Retention::Redaction, 1);
    let young_format = dated_record(&store, 2, NOW - 2 * NANOS_PER_DAY, Retention::Redaction, 1);
    for record in [&old_format, &young_format] {
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(store.record_path(&record.id)).unwrap()).unwrap();
        assert!(json.as_object_mut().unwrap().remove("retention").is_some());
        fs::write(
            store.record_path(&record.id),
            serde_json::to_vec(&json).unwrap(),
        )
        .unwrap();
    }
    let scanned = store.completed().unwrap();
    assert_eq!(
        scanned.len(),
        2,
        "an old-format journal is still well formed"
    );
    assert!(
        scanned
            .iter()
            .all(|(_, r)| r.retention == Retention::Normal)
    );
    store.prune(DEFAULT_CAP, NOW).unwrap();
    // 31 days is past the normal 30; 2 days is past a redaction's one day but not a normal record's 30.
    assert!(!store.record_path(&old_format.id).exists());
    assert!(store.record_path(&young_format.id).exists());
}

#[test]
fn commits_record_the_retention_of_their_options() {
    let dir = tempfile::tempdir().unwrap();
    let (mut options, _) = temp_store(dir.path());
    let input = dir.path().join("photo.txt");
    fs::write(&input, b"original").unwrap();
    let output = dir.path().join("photo.md");
    let normal = commit_added(&input, &output, temp_with(dir.path(), b"one"), &options).unwrap();
    options.retention = Retention::Redaction;
    let redaction = commit_added(&input, &output, temp_with(dir.path(), b"two"), &options).unwrap();
    let store = Store::open(&input, &options).unwrap();
    let kept = |id: &Identity| {
        let json = fs::read_to_string(store.record_path(id)).unwrap();
        serde_json::from_str::<Record>(&json).unwrap().retention
    };
    assert_eq!(kept(&normal.undo_id), Retention::Normal);
    assert_eq!(kept(&redaction.undo_id), Retention::Redaction);
}

#[test]
fn totals_count_completed_records_and_bytes_after_dropping_the_expired() {
    let dir = tempfile::tempdir().unwrap();
    let (options, store) = temp_store(dir.path());
    dated_record(&store, 1, NOW - NANOS_PER_DAY, Retention::Normal, 1_000);
    dated_record(&store, 2, NOW - 2 * NANOS_PER_DAY, Retention::Normal, 2_500);
    dated_record(
        &store,
        3,
        NOW - 2 * NANOS_PER_DAY,
        Retention::Redaction,
        9_000,
    );
    synthetic_record(&store, 4, false);
    drop(store);
    assert_eq!(
        totals_at(&options, NOW).unwrap(),
        Totals {
            files: 2,
            bytes: 3_500
        }
    );
    // Reading the totals removed the expired redaction record for good.
    assert_eq!(totals_at(&options, NOW).unwrap().files, 2);
}

#[test]
fn a_missing_store_has_empty_totals_and_nothing_to_clear() {
    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("never-made")),
        ..Default::default()
    };
    assert_eq!(totals(&options).unwrap(), Totals::default());
    assert_eq!(clear_all(&options).unwrap(), 0);
    assert!(
        !dir.path().join("never-made").exists(),
        "reading must not create a store"
    );
}

#[test]
fn clearing_removes_completed_records_and_backups_and_leaves_unresolved_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (options, store) = temp_store(dir.path());
    let done: Vec<_> = (1..=3)
        .map(|id| dated_record(&store, id, NOW, Retention::Normal, 10))
        .collect();
    let unresolved = synthetic_record(&store, 4, false);
    drop(store);
    assert_eq!(clear_all(&options).unwrap(), 3);
    let store = Store::open_at(options.root.clone().unwrap()).unwrap();
    for record in &done {
        assert!(!store.record_path(&record.id).exists());
        assert!(!store.root.join(&record.backup).exists());
    }
    assert!(store.record_path(&unresolved.id).exists());
    // The store lock is per open handle, so an open store would block `totals_at` forever.
    drop(store);
    assert_eq!(totals_at(&options, NOW).unwrap(), Totals::default());
}

#[test]
fn expiring_every_store_drops_a_black_outs_original_after_its_day() {
    let dir = tempfile::tempdir().unwrap();
    let (options, store) = temp_store(dir.path());
    let redaction_old = dated_record(&store, 1, NOW - 2 * NANOS_PER_DAY, Retention::Redaction, 1);
    let normal = dated_record(&store, 2, NOW - 2 * NANOS_PER_DAY, Retention::Normal, 1);
    let (old_path, normal_path) = (
        store.record_path(&redaction_old.id),
        store.record_path(&normal.id),
    );
    // The store lock is per open handle, so an open store would block `expire_all_at` forever.
    drop(store);
    expire_all_at(&options, NOW).unwrap();
    assert!(!old_path.exists());
    assert!(normal_path.exists());
}

#[test]
fn the_totals_line_names_files_and_decimal_megabytes() {
    let line = |files, bytes| Totals { files, bytes }.line();
    assert_eq!(line(12, 3_400_000), "Undo history: 12 files, 3.4 MB");
    assert_eq!(line(1, 0), "Undo history: 1 file, 0.0 MB");
    assert_eq!(Totals::default().line(), "Undo history: 0 files, 0.0 MB");
}
