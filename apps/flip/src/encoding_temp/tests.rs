use super::*;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let registry = dir.path().join("registry");
    let outputs = dir.path().join("outputs");
    fs::create_dir(&registry).unwrap();
    fs::create_dir(&outputs).unwrap();
    (dir, registry, outputs)
}

fn output(registry: &Path, dir: &Path) -> Output {
    let output = Output::new_in(registry, dir, "png", None).unwrap();
    fs::write(&output, b"partly encoded output").unwrap();
    output
}

// Keep the files as a killed process does, but release its OS lock. Time is supplied to sweep,
// avoiding sleeps or changing the clock/mtime of user-visible files.
fn abandon(output: Output) -> (PathBuf, PathBuf) {
    let (temp, ownership) = output.into_parts();
    let path = temp.keep().unwrap();
    let Ownership { _lock, _record } = ownership;
    let marker = _record.keep().unwrap();
    drop(_lock);
    (path, marker)
}

fn stale_now() -> SystemTime {
    SystemTime::now() + STALE_GRACE + Duration::from_secs(5)
}

#[test]
fn ordinary_error_or_cancellation_drop_removes_output_and_ownership() {
    let (_dir, registry, outputs) = fixture();
    let output = output(&registry, &outputs);
    let path = output.to_path_buf();
    let marker = output.ownership.as_ref().unwrap()._record.to_path_buf();
    drop(output);
    assert!(!path.exists());
    assert!(!marker.exists());
}

/// A discarded output something still holds open without delete sharing (a media process past its stop deadline)
/// can't be deleted; its ownership record stays so the sweep removes it once it is stale and free.
#[cfg(windows)]
#[test]
fn an_output_that_cannot_be_deleted_keeps_its_ownership_record_for_the_sweep() {
    use std::os::windows::fs::OpenOptionsExt;
    /// Win32 FILE_SHARE_READ alone: no delete sharing, so deleting the file fails while this handle is open.
    const SHARE_READ: u32 = 0x1;
    let (_dir, registry, outputs) = fixture();
    let output = output(&registry, &outputs);
    let path = output.to_path_buf();
    let marker = output.ownership.as_ref().unwrap()._record.to_path_buf();
    let holder = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(&path)
        .unwrap();
    drop(output);
    assert!(
        path.exists() && marker.exists(),
        "the record stays with the file"
    );
    drop(holder);
    sweep(&registry, stale_now());
    assert!(
        !path.exists() && !marker.exists(),
        "the sweep removes both later"
    );
}

#[test]
fn stale_owned_output_and_palette_are_removed_without_touching_user_lookalikes() {
    let (_dir, registry, outputs) = fixture();
    let user = outputs.join(".flip-user.png");
    fs::write(&user, b"user data").unwrap();
    let (partial, marker) = abandon(output(&registry, &outputs));
    let (palette, palette_marker) = abandon(output(&registry, &outputs));
    sweep(&registry, stale_now());
    assert!(!partial.exists());
    assert!(!palette.exists());
    assert!(!marker.exists());
    assert!(!palette_marker.exists());
    assert_eq!(fs::read(user).unwrap(), b"user data");
}

#[test]
fn recent_or_still_locked_outputs_survive_even_after_one_day() {
    let (_dir, registry, outputs) = fixture();
    let active = output(&registry, &outputs);
    let (recent, marker) = abandon(output(&registry, &outputs));
    sweep(&registry, SystemTime::now());
    assert!(recent.exists());
    assert!(marker.exists());
    sweep_record(&active.ownership.as_ref().unwrap()._record, stale_now()).unwrap();
    assert!(active.exists());
}

#[test]
fn replacing_an_owned_name_with_a_user_file_preserves_the_user_file() {
    let (_dir, registry, outputs) = fixture();
    let (path, marker) = abandon(output(&registry, &outputs));
    // Keep the old identity allocated to make inode/file-ID reuse impossible in this test.
    let previous = File::open(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"replacement user data").unwrap();
    assert!(sweep_record(&marker, stale_now()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"replacement user data");
    assert!(marker.exists());
    drop(previous);
}

#[test]
fn successful_publish_retires_marker_without_deleting_the_published_file() {
    let (_dir, registry, outputs) = fixture();
    let output = output(&registry, &outputs);
    let (temp, ownership) = output.into_parts();
    let marker = ownership._record.to_path_buf();
    let published = outputs.join("result.png");
    temp.persist_noclobber(&published).unwrap();
    drop(ownership);
    assert!(!marker.exists());
    assert_eq!(fs::read(published).unwrap(), b"partly encoded output");
}

#[test]
fn malformed_records_and_records_pointing_at_ordinary_user_names_are_preserved() {
    let (_dir, registry, outputs) = fixture();
    let user = outputs.join("important.png");
    fs::write(&user, b"user data").unwrap();
    let (_path, marker) = abandon(output(&registry, &outputs));
    let mut record: Record = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    record.output = user.clone();
    fs::write(&marker, serde_json::to_vec(&record).unwrap()).unwrap();
    assert!(sweep_record(&marker, stale_now()).is_err());
    assert_eq!(fs::read(user).unwrap(), b"user data");
    fs::write(&marker, b"unfinished record").unwrap();
    assert!(sweep_record(&marker, stale_now()).is_err());
    assert!(marker.exists());
}

#[test]
fn a_pending_undo_journal_and_ambiguous_store_block_scavenging() {
    let (_dir, registry, outputs) = fixture();
    let input = outputs.join("source.png");
    fs::write(&input, b"original").unwrap();
    let store = outputs.join("undo");
    let options = StoreOptions {
        root: Some(store.clone()),
        ..StoreOptions::default()
    };
    let output = Output::new_in(&registry, &outputs, "png", Some((&input, &options))).unwrap();
    fs::write(&output, b"partial").unwrap();
    let (path, marker) = abandon(output);
    undo::encoding::private_registry(&store).unwrap();
    let ownership: Record = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    // An actual pending journal: unrelated names are irrelevant; its file identity owns the output.
    let journal = serde_json::json!({
        "version": 1, "id": ownership.identity, "original_id": ownership.identity,
        "original_path": input, "output_path": outputs.join("published.png"),
        "original_extension": null, "backup": "", "bytes": 0, "created": 0,
        "installed": false, "undoing": null, "permissions": [], "temp_path": path,
        "new_created": ownership.created, "added": true,
    });
    let journal_path = store.join("pending.json");
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    sweep_record(&marker, stale_now()).unwrap();
    assert!(path.exists());
    fs::remove_file(&journal_path).unwrap();
    fs::write(&journal_path, b"ambiguous journal").unwrap();
    assert!(sweep_record(&marker, stale_now()).is_err());
    assert!(path.exists());
    fs::remove_file(&journal_path).unwrap();
    let quarantine = store.join("pending.quarantine-test");
    fs::write(&quarantine, b"quarantined journal").unwrap();
    sweep_record(&marker, stale_now()).unwrap();
    assert!(path.exists());
    fs::remove_file(quarantine).unwrap();
    sweep_record(&marker, stale_now()).unwrap();
    assert!(!path.exists());
}

#[test]
fn fresh_unwritten_ownership_record_is_not_read_or_reported() {
    let (_dir, registry, _) = fixture();
    let path = registry.join("fresh.json");
    fs::write(&path, b"").unwrap();
    sweep_record(&path, SystemTime::now()).unwrap();
    assert!(path.exists());
}

/// Unit tests never write into the real `%LOCALAPPDATA%\Flip\encoding`: without the override they get one
/// temporary registry per process.
#[test]
fn unit_tests_use_a_temporary_registry_not_the_real_one() {
    let root = registry().unwrap();
    assert!(root.is_dir());
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        assert!(!root.starts_with(PathBuf::from(local).join("Flip")));
    }
}
