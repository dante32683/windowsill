//! Undo of a converted file that was edited after Flip saved it: the edits stay on disk.
use super::*;

/// Commits "converted" over `input` as `output` and returns the options of its store.
fn converted(dir: &Path, input: &Path, output: &Path) -> StoreOptions {
    let options = StoreOptions {
        root: Some(dir.join("undo")),
        ..Default::default()
    };
    fs::write(input, b"original").unwrap();
    let current = protected(input).unwrap();
    let temp = temp_with(dir, b"converted");
    commit(input, output, temp, current, &options, &|| Ok(())).unwrap();
    options
}
/// Rewrites `path` in place, as Notepad does, an hour after the conversion.
fn edit(path: &Path) {
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(b"edited").unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(60 * 60))
        .unwrap();
}
fn store_is_empty(dir: &Path) -> bool {
    fs::read_dir(dir.join("undo")).unwrap().all(|entry| {
        let name = entry.unwrap().file_name();
        let name = name.to_string_lossy();
        !name.ends_with(".json") && !name.ends_with(".converted")
    })
}

#[test]
fn an_edited_file_stays_beside_the_restored_original() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("Notes.md"), dir.path().join("Notes.html"));
    let options = converted(dir.path(), &input, &output);
    edit(&output);
    let result = undo_report(&output, &options).unwrap();
    assert_eq!(fs::read(&input).unwrap(), b"original");
    assert_eq!(fs::read(&output).unwrap(), b"edited");
    let kept = fs::canonicalize(result.kept.unwrap()).unwrap();
    assert_eq!(kept, fs::canonicalize(&output).unwrap());
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    assert!(store_is_empty(dir.path()));
}

#[test]
fn an_edited_file_whose_name_the_original_takes_back_is_numbered() {
    let dir = tempfile::tempdir().unwrap();
    let photo = dir.path().join("photo.jpg");
    let options = converted(dir.path(), &photo, &photo);
    edit(&photo);
    undo_report(&photo, &options).unwrap();
    assert_eq!(fs::read(&photo).unwrap(), b"original");
    let kept = dir.path().join("photo (2).jpg");
    assert_eq!(fs::read(kept).unwrap(), b"edited");
}

#[test]
fn an_untouched_file_is_still_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("Notes.md"), dir.path().join("Notes.html"));
    let options = converted(dir.path(), &input, &output);
    assert_eq!(undo_report(&output, &options).unwrap().kept, None);
    assert!(!output.exists());
    assert_eq!(fs::read(&input).unwrap(), b"original");
}

#[test]
fn an_older_file_copied_over_the_converted_one_stays() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("Notes.md"), dir.path().join("Notes.html"));
    let options = converted(dir.path(), &input, &output);
    // As long as "converted", so only its time tells it apart. A copy keeps the time of the file it came from.
    fs::write(&output, b"old draft").unwrap();
    let file = OpenOptions::new().write(true).open(&output).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(60 * 60))
        .unwrap();
    drop(file);
    assert!(undo_report(&output, &options).unwrap().kept.is_some());
    assert_eq!(fs::read(&output).unwrap(), b"old draft");
}

#[test]
fn undo_leaves_an_edited_added_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("clip.mp4"), dir.path().join("clip.mp3"));
    fs::write(&input, b"video").unwrap();
    let options = StoreOptions {
        root: Some(dir.path().join("undo")),
        ..Default::default()
    };
    commit_added(&input, &output, temp_with(dir.path(), b"audio"), &options).unwrap();
    edit(&output);
    let error = undo_report(&output, &options).unwrap_err();
    assert_eq!(error.to_string(), ADDED_FILE_EDITED);
    assert_eq!(fs::read(&output).unwrap(), b"edited");
}

#[test]
fn recovery_puts_back_an_edited_file_an_interrupted_undo_parked() {
    for original_restored in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("Notes.md"), dir.path().join("Notes.html"));
        let options = converted(dir.path(), &input, &output);
        edit(&output);
        let store = Store::open(&output, &options).unwrap();
        let (_, mut record) = store.completed().unwrap().remove(0);
        let removed = format!("{}.converted", Uuid::new_v4());
        record.undoing = Some(Undoing {
            current: output.clone(),
            restored: input.clone(),
            removed: removed.clone(),
            edited: true,
        });
        store.write_record(&record).unwrap();
        fs::rename(&output, store.root.join(removed)).unwrap();
        if original_restored {
            fs::rename(store.root.join(&record.backup), &input).unwrap();
        }
        drop(store);
        drop(Store::open(dir.path(), &options).unwrap());
        assert_eq!(fs::read(&input).unwrap(), b"original");
        assert_eq!(fs::read(&output).unwrap(), b"edited");
        assert!(store_is_empty(dir.path()));
    }
}
