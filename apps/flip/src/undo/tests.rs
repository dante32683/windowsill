use super::*;
use anyhow::bail;

#[cfg(windows)]
#[test]
fn private_directory_reparse_rejection_preserves_target_permissions() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir(&target).unwrap();
    let content = target.join("original.txt");
    fs::write(&content, b"untouched").unwrap();
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(&target)
        .unwrap();
    let before = platform::security(&directory).unwrap();
    let link = dir.path().join("linked-store");
    std::os::windows::fs::symlink_dir(&target, &link).unwrap();
    let error = platform::private_dir(&link).unwrap_err();
    assert!(format!("{error:#}").contains("reparse"));
    assert_eq!(fs::read(&content).unwrap(), b"untouched");
    assert_eq!(platform::security(&directory).unwrap(), before);
    fs::remove_dir(&link).unwrap();
    // A later valid store still succeeds after the early descriptor-owning exit.
    platform::private_dir(&dir.path().join("valid-store")).unwrap();
}

#[cfg(windows)]
#[test]
fn private_directory_creation_error_does_not_prevent_a_later_store() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    fs::write(&file, b"untouched").unwrap();
    assert!(platform::private_dir(&file.join("store")).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"untouched");
    platform::private_dir(&dir.path().join("valid-store")).unwrap();
}
// Launched by the parent with a private directory, exiting without Rust drops.
#[test]
fn conversion_rollback_restores_visible_source_even_when_acl_restore_fails() {
    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let record = pending_record(dir.path());
    let store = Store::open(&record.original_path, &options).unwrap();
    store.write_record(&record).unwrap();
    let saved = store.root.join(&record.backup);
    fs::rename(&record.original_path, &saved).unwrap();
    let original = protected(&saved).unwrap();
    platform::make_private(&original).unwrap();
    let error = rollback_source(&original, &saved, &store, &record, |_, _| {
        bail!("injected ACL restore failure")
    })
    .unwrap_err();
    assert!(format!("{error:#}").contains("injected ACL restore failure"));
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
    assert!(store.record_path(&record.id).exists());
    drop(original);
    drop(store);
    let store = Store::open(&record.original_path, &options).unwrap();
    assert!(!store.record_path(&record.id).exists());
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
}

#[test]
fn crash_child() {
    let Some(directory) = std::env::var_os("FLIP_TEST_CRASH_DIR") else {
        return;
    };
    let directory = PathBuf::from(directory);
    let input = directory.join("source.txt");
    let output = directory.join("source.md");
    fs::write(&input, b"original").unwrap();
    let mut temp = tempfile::NamedTempFile::new_in(&directory).unwrap();
    temp.write_all(b"converted").unwrap();
    temp.as_file().sync_all().unwrap();
    OpenOptions::new()
        .write(true)
        .open(&input)
        .unwrap()
        .sync_all()
        .unwrap();
    let options = StoreOptions {
        root: Some(directory.join("undo")),
        ..Default::default()
    };
    commit(
        &input,
        &output,
        temp.into_temp_path(),
        protected(&input).unwrap(),
        &options,
        &|| Ok(()),
    )
    .unwrap();
    undo(&output, &options).unwrap();
    panic!("requested crash cutpoint did not run");
}

#[test]
fn crash_cutpoints_recover_without_losing_either_proven_file() {
    for cutpoint in [
        "commit.prepared",
        "commit.backed_up",
        "commit.private",
        "commit.published",
        "commit.committed",
        "undo.prepared",
        "undo.parked",
        "undo.permissions",
        "undo.restored",
        "undo.cleaned",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "undo::tests::crash_child", "--nocapture"])
            .env("FLIP_TEST_CRASH_DIR", dir.path())
            .env("FLIP_TEST_CUTPOINT", cutpoint)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(71),
            "{cutpoint}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let store = Store::open(dir.path(), &options).unwrap();
        let output_published = matches!(
            cutpoint,
            "commit.published" | "commit.committed" | "undo.prepared"
        );
        let visible = dir.path().join(if output_published {
            "source.md"
        } else {
            "source.txt"
        });
        assert_eq!(
            fs::read(&visible).unwrap(),
            if output_published {
                b"converted".as_slice()
            } else {
                b"original".as_slice()
            },
            "{cutpoint}"
        );
        assert!(store.notices.is_empty(), "{cutpoint}");
        drop(store);
        let loose_temps = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().unwrap().is_file())
            .filter(|entry| !matches!(entry.file_name().to_str(), Some("source.txt" | "source.md")))
            .count();
        assert_eq!(loose_temps, 0, "{cutpoint}: abandoned encoded output");
        if output_published {
            assert_eq!(
                fs::read(undo(&visible, &options).unwrap()).unwrap(),
                b"original",
                "{cutpoint}"
            );
        }
    }
}

// Like `crash_child`, for an added "More formats" file: clip.mp3 beside clip.mp4.
#[test]
fn crash_added_child() {
    let Some(directory) = std::env::var_os("FLIP_TEST_CRASH_DIR") else {
        return;
    };
    let directory = PathBuf::from(directory);
    let input = directory.join("clip.mp4");
    let output = directory.join("clip.mp3");
    fs::write(&input, b"video").unwrap();
    let mut temp = tempfile::Builder::new()
        .prefix(".flip-")
        .tempfile_in(&directory)
        .unwrap();
    temp.write_all(b"audio").unwrap();
    temp.as_file().sync_all().unwrap();
    let options = StoreOptions {
        root: Some(directory.join("undo")),
        ..Default::default()
    };
    commit_added(&input, &output, temp.into_temp_path(), &options).unwrap();
    undo(&output, &options).unwrap();
    panic!("requested crash cutpoint did not run");
}

#[test]
fn added_file_crash_cutpoints_recover_and_never_touch_the_input() {
    for (cutpoint, output_remains) in [
        ("commit_added.prepared", false),
        ("commit_added.published", true),
        ("undo.prepared", true),
        ("undo.parked", false),
        ("undo.cleaned", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "undo::tests::crash_added_child", "--nocapture"])
            .env("FLIP_TEST_CRASH_DIR", dir.path())
            .env("FLIP_TEST_CUTPOINT", cutpoint)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(71),
            "{cutpoint}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let store = Store::open(dir.path(), &options).unwrap();
        assert!(store.notices.is_empty(), "{cutpoint}");
        drop(store);
        let output = dir.path().join("clip.mp3");
        assert_eq!(fs::read(dir.path().join("clip.mp4")).unwrap(), b"video");
        assert_eq!(output.exists(), output_remains, "{cutpoint}");
        // No temp file or half-published copy is left beside the input.
        let leftovers = fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".flip-")
            })
            .count();
        assert_eq!(leftovers, 0, "{cutpoint}");
        if output_remains {
            assert!(can_undo(&output, &options).unwrap(), "{cutpoint}");
            undo(&output, &options).unwrap();
            assert!(!output.exists(), "{cutpoint}");
            assert_eq!(fs::read(dir.path().join("clip.mp4")).unwrap(), b"video");
        }
    }
}

#[test]
fn undoing_an_added_file_deletes_only_that_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    let output = dir.path().join("clip.mp3");
    fs::write(&input, b"video").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let temp = tempfile::Builder::new()
        .prefix(".flip-")
        .tempfile_in(dir.path())
        .unwrap();
    fs::write(temp.path(), b"audio").unwrap();
    let committed = commit_added(&input, &output, temp.into_temp_path(), &options).unwrap();
    assert_eq!(committed.output, output);
    assert_eq!(fs::read(&output).unwrap(), b"audio");
    assert!(can_undo(&output, &options).unwrap());
    // The input has no journal of its own, so it cannot be "undone".
    assert!(!can_undo(&input, &options).unwrap());
    let report = undo_report(&output, &options).unwrap();
    assert!(report.removed);
    assert_eq!(report.restored, input);
    assert!(!output.exists());
    assert_eq!(fs::read(&input).unwrap(), b"video");
    assert!(fs::read_dir(dir.path().join("undo")).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        name == "lock" || name == "." || !name.to_string_lossy().ends_with(".json")
    }));
}

/// An `.flip-` temp file in `dir` holding `bytes`, as the engine would hand to a commit.
fn temp_with(dir: &Path, bytes: &[u8]) -> tempfile::TempPath {
    let temp = tempfile::Builder::new()
        .prefix(".flip-")
        .tempfile_in(dir)
        .unwrap();
    fs::write(temp.path(), bytes).unwrap();
    temp.into_temp_path()
}

#[test]
fn a_taken_destination_numbers_an_added_file_and_undo_follows_the_new_name() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    let output = dir.path().join("clip.mp3");
    fs::write(&input, b"video").unwrap();
    fs::write(&output, b"someone else's").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let first = commit_added(&input, &output, temp_with(dir.path(), b"one"), &options).unwrap();
    assert_eq!(first.output, dir.path().join("clip (2).mp3"));
    let second = commit_added(&input, &output, temp_with(dir.path(), b"two"), &options).unwrap();
    assert_eq!(second.output, dir.path().join("clip (3).mp3"));
    assert_eq!(fs::read(&output).unwrap(), b"someone else's");
    assert_eq!(fs::read(&first.output).unwrap(), b"one");
    // The journal names the file where it was published, so undo deletes that file only.
    assert!(can_undo(&first.output, &options).unwrap());
    assert!(undo_report(&first.output, &options).unwrap().removed);
    assert!(!first.output.exists());
    assert_eq!(fs::read(&second.output).unwrap(), b"two");
    assert_eq!(fs::read(&output).unwrap(), b"someone else's");
}

#[test]
fn numbering_stops_at_the_cap_with_a_clear_error_and_no_stray_journal() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    let output = dir.path().join("clip.mp3");
    fs::write(&input, b"video").unwrap();
    fs::write(&output, b"taken").unwrap();
    for number in 2..=MAX_NAME_NUMBER {
        fs::write(numbered_name(&output, number), b"taken").unwrap();
    }
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let temp = temp_with(dir.path(), b"converted");
    let temp_path = temp.to_path_buf();
    let error = commit_added(&input, &output, temp, &options).unwrap_err();
    assert!(
        format!("{error:#}").contains("no free name for"),
        "{error:#}"
    );
    assert!(!temp_path.exists(), "the temp output is cleaned up");
    assert!(fs::read_dir(dir.path().join("undo")).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".json")
    }));
}

#[test]
fn recompression_keeps_its_exact_name_and_never_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let record = pending_record(dir.path());
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let input = record.original_path.clone();
    let current = protected(&input).unwrap();
    let temp = temp_with(dir.path(), b"smaller");
    // Output equal to input: the plain name is free once the input is in the store.
    let result = commit(&input, &input, temp, current, &options, &|| Ok(())).unwrap();
    assert_eq!(result.output, input);
    assert_eq!(fs::read(&input).unwrap(), b"smaller");
    assert!(!dir.path().join("source (2).txt").exists());
}

/// A cancel `commit` sees (after the store lock, or just before the original moves) leaves the original in place
/// with its bytes, no journal, and no temporary file: nothing to recover or undo.
#[test]
fn a_cancel_before_the_first_rename_leaves_the_original_and_no_journal() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // How many of commit's two checks pass before the cancel: 0 stops right after the lock, 1 just before rename.
    for passing in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("clip.mp4");
        fs::write(&input, b"original").unwrap();
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let temp = temp_with(dir.path(), b"trimmed");
        let temp_path = temp.to_path_buf();
        let asked = AtomicUsize::new(0);
        let cancel = || {
            if asked.fetch_add(1, Ordering::SeqCst) < passing {
                Ok(())
            } else {
                bail!("canceled")
            }
        };
        let current = protected(&input).unwrap();
        let error = commit(&input, &input, temp, current, &options, &cancel).unwrap_err();
        assert_eq!(error.to_string(), "canceled", "check {passing}");
        assert_eq!(asked.load(Ordering::SeqCst), passing + 1);
        assert_eq!(fs::read(&input).unwrap(), b"original");
        assert!(!temp_path.exists(), "the temporary output goes");
        let journals = fs::read_dir(dir.path().join("undo"))
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().path().extension() == Some("json".as_ref()))
            .count();
        assert_eq!(journals, 0, "check {passing}: no journal is left");
        assert!(!can_undo(&input, &options).unwrap());
    }
}

/// "More formats" and Sharing: a cancel that comes after the store lock, right before the publish rename, leaves
/// no new file, no journal, and no temporary output.
#[test]
fn a_cancel_before_an_added_file_is_published_leaves_nothing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    let output = dir.path().join("clip.mp3");
    fs::write(&input, b"video").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let temp = temp_with(dir.path(), b"audio");
    let temp_path = temp.to_path_buf();
    let asked = AtomicUsize::new(0);
    // The first ask (after the lock) passes; the one right before the rename cancels.
    let cancel = || {
        if asked.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(())
        } else {
            bail!("canceled")
        }
    };
    let error = commit_added_cancellable(&input, &output, temp, &options, &cancel).unwrap_err();
    assert_eq!(error.to_string(), "canceled");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert!(!output.exists() && !temp_path.exists());
    assert_eq!(fs::read(&input).unwrap(), b"video");
    let journals = fs::read_dir(dir.path().join("undo"))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().path().extension() == Some("json".as_ref()))
        .count();
    assert_eq!(journals, 0);
}

/// A case a review found: another process holds the volume's store lock, Cancel is pressed
/// while `commit` waits for it, and the lock frees afterwards. The commit must stop instead of publishing.
#[test]
fn a_cancel_while_waiting_for_the_store_lock_stops_the_commit() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    fs::write(&input, b"original").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let held = Store::open(&input, &options).unwrap();
    let canceled = std::sync::Arc::new(AtomicBool::new(false));
    let worker = {
        let (input, options, canceled) = (input.clone(), options.clone(), canceled.clone());
        let temp = temp_with(dir.path(), b"trimmed");
        std::thread::spawn(move || {
            let current = protected(&input).unwrap();
            let cancel = || {
                if canceled.load(Ordering::SeqCst) {
                    bail!("canceled")
                }
                Ok(())
            };
            commit(&input, &input, temp, current, &options, &cancel)
        })
    };
    canceled.store(true, Ordering::SeqCst);
    drop(held);
    let error = worker.join().unwrap().unwrap_err();
    assert_eq!(error.to_string(), "canceled");
    assert_eq!(fs::read(&input).unwrap(), b"original");
}

fn synthetic_record(store: &Store, index: u128, installed: bool) -> Record {
    let backup = format!("{}.original", Uuid::new_v4());
    fs::write(store.root.join(&backup), b"original").unwrap();
    let record = Record {
        version: 1,
        id: Identity(format!("{index:032x}")),
        original_id: Identity("original".into()),
        original_path: PathBuf::from("original.txt"),
        output_path: PathBuf::from("output.md"),
        original_extension: None,
        backup,
        bytes: 1,
        created: index,
        installed,
        undoing: None,
        permissions: Vec::new(),
        temp_path: PathBuf::from("temp.md"),
        new_created: 0,
        written: None,
        added: false,
        retention: Retention::Normal,
    };
    // Written without an fsync: thousands of journals would make this test slow.
    fs::write(
        store.record_path(&record.id),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    record
}

#[test]
fn pruning_past_the_record_cap_drops_the_oldest_completed_and_keeps_unresolved() {
    const EXTRA: usize = 5;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    // Index 0 is the oldest of all but unfinished (not installed): pruning must leave it.
    let unresolved = synthetic_record(&store, 0, false);
    let completed: Vec<_> = (1..=(MAX_RECORDS + EXTRA) as u128)
        .map(|index| synthetic_record(&store, index, true))
        .collect();
    store.prune(DEFAULT_CAP, NEVER_EXPIRES).unwrap();
    let alive = |record: &Record| store.record_path(&record.id).exists();
    assert!(alive(&unresolved));
    assert!(completed[..EXTRA].iter().all(|r| !alive(r)));
    assert!(
        completed[..EXTRA]
            .iter()
            .all(|r| !store.root.join(&r.backup).exists())
    );
    assert!(completed[EXTRA..].iter().all(alive));
    assert_eq!(completed[EXTRA..].len(), MAX_RECORDS);
}

#[test]
fn oldest_first_and_keep_latest_even_over_cap() {
    const MANY: usize = usize::MAX;
    assert_eq!(
        prune_indices(&[(3, 8), (1, 8), (2, 8)], 10, MANY),
        vec![1, 2]
    );
    assert_eq!(prune_indices(&[(1, 100)], 5, MANY), Vec::<usize>::new());
    assert_eq!(prune_indices(&[(1, 4), (2, 100)], 5, MANY), vec![0]);
    assert!(prune_indices(&[], 0, MANY).is_empty());
}
#[test]
fn record_cap_drops_the_oldest_and_keeps_the_newest() {
    let records = [(3, 1), (1, 1), (4, 1), (2, 1)];
    assert_eq!(prune_indices(&records, u64::MAX, 2), vec![1, 3]);
    assert_eq!(prune_indices(&records, u64::MAX, 4), Vec::<usize>::new());
    // A cap of zero still keeps the newest.
    assert_eq!(prune_indices(&records, u64::MAX, 0), vec![1, 3, 0]);
}
fn pending_record(dir: &Path) -> Record {
    let input = dir.join("source.txt");
    let output = dir.join("source.md");
    let temp = dir.join(".flip-test.md");
    fs::write(&input, b"original").unwrap();
    fs::write(&temp, b"converted").unwrap();
    let original = protected(&input).unwrap();
    let converted = File::open(&temp).unwrap();
    Record {
        version: 1,
        id: identity(&converted).unwrap(),
        original_id: identity(&original).unwrap(),
        original_path: input,
        output_path: output,
        original_extension: Some("txt".into()),
        backup: format!("{}.original", Uuid::new_v4()),
        bytes: 8,
        created: now_nanos().unwrap(),
        installed: false,
        undoing: None,
        permissions: platform::security(&original).unwrap(),
        temp_path: temp,
        new_created: platform::created(&converted).unwrap(),
        written: None,
        added: false,
        retention: Retention::Normal,
    }
}
#[test]
fn failed_undo_restores_visible_file_even_if_reprivatizing_fails() {
    for fail_permissions in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let record = pending_record(dir.path());
        let store = Store::open(&record.original_path, &options).unwrap();
        fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
        fs::rename(&record.temp_path, &record.output_path).unwrap();
        store.write_record(&record).unwrap();
        drop(store);
        let error = undo_with_restore(
            &record.output_path,
            &options,
            |original, permissions, _, _| {
                if fail_permissions {
                    bail!("injected permission failure");
                }
                platform::apply_security(original, permissions)?;
                bail!("injected restore rename failure")
            },
            |_| bail!("injected privacy failure"),
            cleanup_undo,
        )
        .unwrap_err();
        assert!(error.to_string().starts_with("injected"));
        assert_eq!(fs::read(&record.output_path).unwrap(), b"converted");
        assert!(!record.original_path.exists());
        let saved: Record = serde_json::from_reader(
            File::open(
                options
                    .root
                    .as_ref()
                    .unwrap()
                    .join(format!("{}.json", record.id.0)),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(saved.undoing.is_none());
        assert!(can_undo(&record.output_path, &options).unwrap());
        assert_eq!(
            fs::read(undo(&record.output_path, &options).unwrap()).unwrap(),
            b"original"
        );
    }
}
#[test]
fn cleanup_failure_retains_journal_and_retries_after_reopen() {
    for fail_journal_delete in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let record = pending_record(dir.path());
        let store = Store::open(&record.original_path, &options).unwrap();
        fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
        fs::rename(&record.temp_path, &record.output_path).unwrap();
        store.write_record(&record).unwrap();
        let journal = store.record_path(&record.id);
        drop(store);
        let result = undo_with_restore(
            &record.output_path,
            &options,
            |file, permissions, backup, restored| {
                platform::apply_security(file, permissions)?;
                platform::rename(file, backup, restored)
            },
            platform::make_private,
            |removed, _| {
                if fail_journal_delete {
                    fs::remove_file(removed)?;
                }
                bail!("injected cleanup failure")
            },
        )
        .unwrap();
        assert_eq!(fs::read(&result.restored).unwrap(), b"original");
        assert_eq!(result.warnings.len(), 1);
        assert!(journal.exists());
        let store = Store::open(&result.restored, &options).unwrap();
        assert!(!journal.exists());
        assert!(!fs::read_dir(&store.root).unwrap().any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "converted")
        }));
    }
}

#[test]
fn corrupt_journal_is_quarantined_without_touching_its_backup_or_other_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        cap: 1,
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    let record = pending_record(dir.path());
    store.write_record(&record).unwrap();
    fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
    let bad = store.root.join("broken.json");
    let unproven = store.root.join(format!("{}.original", Uuid::new_v4()));
    fs::write(&bad, b"{invalid").unwrap();
    fs::write(&unproven, b"precious original").unwrap();
    let notices = store.recover().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].status, RecoveryStatus::QuarantinedJournal);
    assert_eq!(fs::read(&notices[0].journal).unwrap(), b"{invalid");
    assert!(!bad.exists());
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
    store.prune(0, NEVER_EXPIRES).unwrap();
    assert_eq!(fs::read(unproven).unwrap(), b"precious original");
}

#[test]
fn failed_record_recovery_does_not_block_other_records() {
    let dir = tempfile::tempdir().unwrap();
    let a_dir = dir.path().join("a");
    let b_dir = dir.path().join("b");
    fs::create_dir(&a_dir).unwrap();
    fs::create_dir(&b_dir).unwrap();
    let a = pending_record(&a_dir);
    let b = pending_record(&b_dir);
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let store = Store::open(&a.original_path, &options).unwrap();
    store.write_record(&a).unwrap();
    store.write_record(&b).unwrap();
    fs::rename(&a.original_path, store.root.join(&a.backup)).unwrap();
    let backup = store.root.join(&b.backup);
    fs::write(&backup, b"different file").unwrap();
    let journal = store.record_path(&b.id);
    let journal_bytes = fs::read(&journal).unwrap();
    for _ in [false, true] {
        let notices = store.recover().unwrap();
        assert_eq!(fs::read(&a.original_path).unwrap(), b"original");
        assert!(!store.record_path(&a.id).exists());
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].status, RecoveryStatus::NeedsAttention);
        assert_eq!(notices[0].journal, journal);
        assert_eq!(fs::read(&journal).unwrap(), journal_bytes);
        assert_eq!(fs::read(&backup).unwrap(), b"different file");
    }
    drop(store);
    let reopened = Store::open(&a.original_path, &options).unwrap();
    assert_eq!(fs::read(&a.original_path).unwrap(), b"original");
    assert!(!reopened.record_path(&a.id).exists());
    assert_eq!(fs::read(&journal).unwrap(), journal_bytes);
    assert_eq!(fs::read(&backup).unwrap(), b"different file");
}

#[test]
fn recovery_restores_only_proven_unpublished_sources() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        cap: 1,
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    let record = pending_record(dir.path());
    store.write_record(&record).unwrap();
    fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
    store.recover().unwrap();
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
    assert!(!store.record_path(&record.id).exists());
}
#[test]
fn moved_output_before_finalization_stays_undoable_and_unprunable() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        cap: 1,
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    let record = pending_record(dir.path());
    store.write_record(&record).unwrap();
    fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
    let moved = dir.path().join("moved.md");
    fs::rename(&record.temp_path, &moved).unwrap();
    let notices = store.recover().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].status, RecoveryStatus::PendingRenamedOutput);
    assert_eq!(notices[0].journal, store.record_path(&record.id));
    store.prune(0, NEVER_EXPIRES).unwrap();
    assert!(!record.original_path.exists());
    assert!(store.record_path(&record.id).exists());
    drop(store);
    assert!(can_undo(&moved, &options).unwrap());
    let restored = undo(&moved, &options).unwrap();
    assert!(
        restored.exists(),
        "restored={} entries={:?}",
        restored.display(),
        fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<Vec<_>>()
    );
    assert_eq!(fs::read(restored).unwrap(), b"original");
}
#[test]
fn recovery_completes_interrupted_undo_and_cleans_pruned_journals() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.txt");
    fs::write(&input, b"placeholder").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        cap: 1,
        ..Default::default()
    };
    let store = Store::open(&input, &options).unwrap();
    let mut record = pending_record(dir.path());
    fs::rename(&record.original_path, store.root.join(&record.backup)).unwrap();
    let name = format!("{}.converted", Uuid::new_v4());
    let removed = store.root.join(&name);
    fs::rename(&record.temp_path, &removed).unwrap();
    record.installed = true;
    record.undoing = Some(Undoing {
        current: record.output_path.clone(),
        restored: record.original_path.clone(),
        removed: name,
        edited: false,
    });
    store.write_record(&record).unwrap();
    store.recover().unwrap();
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
    assert!(!removed.exists());
    record.undoing = None;
    store.write_record(&record).unwrap();
    store.recover().unwrap();
    assert!(!store.record_path(&record.id).exists());
}

#[cfg(windows)]
#[test]
fn busy_original_defers_recovery_without_blocking_the_store() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // Win32 CreateFile: a zero share mask prevents all other file opens.
    const EXCLUSIVE_SHARING: u32 = 0;
    // Exercise a writer that allows inspection, and an exclusively held file.
    for sharing in [
        (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0,
        EXCLUSIVE_SHARING,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let options = StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        };
        let record = pending_record(dir.path());
        let store = Store::open(&record.original_path, &options).unwrap();
        store.write_record(&record).unwrap();
        let journal = store.record_path(&record.id);
        let journal_bytes = fs::read(&journal).unwrap();
        drop(store);
        let writer = OpenOptions::new()
            .write(true)
            .share_mode(sharing)
            .open(&record.original_path)
            .unwrap();
        let store = Store::open(dir.path(), &options).unwrap();
        assert_eq!(store.notices.len(), 1);
        assert_eq!(store.notices[0].status, RecoveryStatus::NeedsAttention);
        assert_eq!(fs::read(&journal).unwrap(), journal_bytes);
        drop(store);
        drop(writer);
        let store = Store::open(dir.path(), &options).unwrap();
        assert!(store.notices.is_empty());
        assert!(!journal.exists());
        assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
    }
}

#[test]
fn a_clean_use_still_recovers_another_process_crash() {
    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    // Complete one operation in this process before another process interrupts a replacement.
    let prior = dir.path().join("prior.txt");
    fs::write(&prior, b"prior original").unwrap();
    let mut temp = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    temp.write_all(b"prior converted").unwrap();
    commit_added(
        &prior,
        &dir.path().join("prior.md"),
        temp.into_temp_path(),
        &options,
    )
    .unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "undo::tests::crash_child", "--nocapture"])
        .env("FLIP_TEST_CRASH_DIR", dir.path())
        .env("FLIP_TEST_CUTPOINT", "commit.backed_up")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(71));
    assert!(!dir.path().join("source.txt").exists());
    let store = Store::open(dir.path(), &options).unwrap();
    assert!(store.notices.is_empty());
    assert_eq!(
        fs::read(dir.path().join("source.txt")).unwrap(),
        b"original"
    );
}

#[test]
fn recovery_does_not_delete_a_replacement_at_the_temporary_path() {
    let dir = tempfile::tempdir().unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    let record = pending_record(dir.path());
    let store = Store::open(&record.original_path, &options).unwrap();
    store.write_record(&record).unwrap();
    // Keep the old identity alive under a different name so the filesystem cannot reuse it.
    fs::rename(&record.temp_path, dir.path().join("moved-output")).unwrap();
    fs::write(&record.temp_path, b"user replacement").unwrap();
    drop(store);
    Store::open(&record.original_path, &options).unwrap();
    assert_eq!(fs::read(&record.temp_path).unwrap(), b"user replacement");
    assert_eq!(fs::read(&record.original_path).unwrap(), b"original");
}

// Expiry, totals, and clear.
mod edited;
mod retention;

/// Passed to `Store::prune` by tests that don't exercise expiry: the epoch, before any record's age can count.
const NEVER_EXPIRES: u128 = 0;
