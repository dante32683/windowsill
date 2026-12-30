//! `Engine::replace_with_since`: an edit that started earlier is saved over its file only if the file is still the
//! one the edit started from. Files live in disposable directories with their own undo store.
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine,
    batch::{Canceled, Cancellation},
    undo::{SourceChanged, StoreOptions, stamp_path},
};
use std::{fs, path::Path};

/// A case's name, and what happens to the file while the edit is open.
type Meanwhile = (&'static str, fn(&Path));

const ORIGINAL: &[u8] = b"original";
const EDITED: &[u8] = b"the edit";

fn engine(dir: &Path) -> Engine {
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

/// Saves `EDITED` over `file` as an edit stamped before `meanwhile` ran.
fn save_after(dir: &Path, meanwhile: impl FnOnce(&Path)) -> anyhow::Result<()> {
    let file = dir.join("photo.txt");
    fs::write(&file, ORIGINAL).unwrap();
    let opened = stamp_path(&file).unwrap();
    meanwhile(&file);
    engine(dir)
        .replace_with_since(&file, &opened, |_, temp| Ok(fs::write(temp, EDITED)?))
        .map(|_| ())
}

/// The names in `dir` besides the undo store, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "undo")
        .collect();
    names.sort();
    names
}

#[test]
fn an_unchanged_file_takes_the_edit() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    save_after(dir.path(), |_| {}).unwrap();
    assert_eq!(fs::read(dir.path().join("photo.txt")).unwrap(), EDITED);
}

#[test]
fn a_file_changed_replaced_or_gone_meanwhile_refuses_the_edit_and_is_left_alone() {
    isolate::encoding_root();
    let cases: [Meanwhile; 3] = [
        ("changed in place", |file| {
            fs::write(file, b"someone else's newer version").unwrap()
        }),
        ("replaced", |file| {
            fs::rename(file, file.with_file_name("moved.txt")).unwrap();
            fs::write(file, ORIGINAL).unwrap();
        }),
        ("gone", |file| fs::remove_file(file).unwrap()),
    ];
    for (case, meanwhile) in cases {
        let dir = tempfile::tempdir().unwrap();
        let error = save_after(dir.path(), meanwhile).unwrap_err();
        assert!(
            error.downcast_ref::<SourceChanged>().is_some(),
            "{case}: {error:#}"
        );
        let file = dir.path().join("photo.txt");
        assert_ne!(fs::read(&file).ok().as_deref(), Some(EDITED), "{case}");
        // No temporary file is left beside it.
        let left = names(dir.path());
        assert!(
            left.iter()
                .all(|name| name == "photo.txt" || name == "moved.txt"),
            "{case}: {left:?}"
        );
    }
}

/// Trim's Save (`replace_with_since_cancellable`): a Cancel that lands after the writer returned still stops the
/// save before the file is touched, and without one the edit lands as usual.
#[test]
fn a_cancel_after_the_writer_returns_leaves_the_file_and_an_uncanceled_save_lands() {
    isolate::encoding_root();
    for cancel in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clip.txt");
        fs::write(&file, ORIGINAL).unwrap();
        let opened = stamp_path(&file).unwrap();
        let cancellation = Cancellation::default();
        let saved = engine(dir.path()).replace_with_since_cancellable(
            &file,
            &opened,
            &cancellation,
            |_, temp| {
                fs::write(temp, EDITED)?;
                if cancel {
                    cancellation.cancel();
                }
                Ok(())
            },
        );
        if cancel {
            let error = saved.unwrap_err();
            assert!(error.is::<Canceled>(), "{error:#}");
            assert_eq!(fs::read(&file).unwrap(), ORIGINAL);
            assert_eq!(names(dir.path()), ["clip.txt"], "no temporary file is left");
        } else {
            saved.unwrap();
            assert_eq!(fs::read(&file).unwrap(), EDITED);
        }
    }
}
