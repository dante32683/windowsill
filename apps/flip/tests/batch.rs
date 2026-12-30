#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{Engine, batch, plan::Preset, undo::StoreOptions};
use std::sync::Mutex;

/// Output file names in `dir` (lowercased, sorted) with the given extension, ignoring the undo store.
fn names_with_extension(dir: &std::path::Path, extension: &str) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_lowercase())
        .filter(|name| name.ends_with(&format!(".{extension}")))
        .collect();
    names.sort();
    names
}

fn engine_in(dir: &std::path::Path) -> Engine {
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

/// Two inputs that map to one output name both convert: one publishes `photo.webp`, the other takes
/// `photo (2).webp` (which one depends on worker timing). Each keeps its own undo.
#[test]
fn colliding_destinations_both_convert_and_the_second_is_numbered() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let files = [temp.path().join("photo.png"), temp.path().join("photo.jpg")];
    for (file, color) in files.iter().zip([40, 200]) {
        image::RgbImage::from_pixel(16, 16, image::Rgb([color, 80, 120]))
            .save(file)
            .unwrap();
    }
    let originals: Vec<_> = files.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let engine = engine_in(temp.path());
    let results = batch::convert(
        &engine,
        &files,
        Some(flip::plan::Format::Webp),
        Preset::Normal,
        &|_, _| {},
        &|_, _| {},
    )
    .unwrap();
    assert_eq!(
        names_with_extension(temp.path(), "webp"),
        ["photo (2).webp", "photo.webp"]
    );
    for (result, original) in results.iter().zip(&originals) {
        let converted = result.as_ref().unwrap();
        // The plan reports the name actually used.
        assert_eq!(converted.plan.output, converted.result.output);
        assert!(engine.can_undo(&converted.result.output).unwrap());
        let restored = engine.undo(&converted.result.output).unwrap();
        assert_eq!(&std::fs::read(restored).unwrap(), original);
    }
    assert!(names_with_extension(temp.path(), "webp").is_empty());
}

/// Windows treats `Photo.webp` and `photo.webp` as one name, so the check is case-insensitive: the second
/// output is numbered, never a second file differing only in case.
#[test]
fn destinations_that_differ_only_in_case_are_numbered_too() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let files = [temp.path().join("Photo.png"), temp.path().join("photo.jpg")];
    for file in &files {
        image::RgbImage::from_pixel(16, 16, image::Rgb([200, 80, 20]))
            .save(file)
            .unwrap();
    }
    let results = batch::convert(
        &engine_in(temp.path()),
        &files,
        Some(flip::plan::Format::Webp),
        Preset::Normal,
        &|_, _| {},
        &|_, _| {},
    )
    .unwrap();
    assert!(results.iter().all(Result::is_ok));
    let names = names_with_extension(temp.path(), "webp");
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"photo (2).webp".to_string()), "{names:?}");
}

/// Converting next to an existing file leaves it alone and takes the next free number each time.
#[test]
fn an_existing_output_name_is_numbered_and_left_untouched() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine_in(temp.path());
    let existing = temp.path().join("photo.jpg");
    std::fs::write(&existing, b"someone else's file").unwrap();
    let mut outputs = Vec::new();
    for _ in 0..2 {
        let input = temp.path().join("photo.png");
        image::RgbImage::from_pixel(8, 8, image::Rgb([9, 9, 9]))
            .save(&input)
            .unwrap();
        let converted = engine
            .convert(&input, flip::plan::Format::Jpg, Preset::Normal, &|_| {})
            .unwrap();
        outputs.push(converted.result.output);
    }
    assert_eq!(outputs[0].file_name().unwrap(), "photo (2).jpg");
    assert_eq!(outputs[1].file_name().unwrap(), "photo (3).jpg");
    assert_eq!(std::fs::read(&existing).unwrap(), b"someone else's file");
}

/// A batch larger than the old 200-record cap keeps a journal for every file, so Undo still works on
/// the first files of a big batch. Pruning ran once at the end and found nothing past the new cap.
#[test]
fn a_batch_larger_than_the_old_record_cap_keeps_every_undo_record() {
    isolate::encoding_root();
    const OLD_MAX_RECORDS: usize = 200;
    let temp = tempfile::tempdir().unwrap();
    let count = OLD_MAX_RECORDS + 50;
    let files: Vec<_> = (0..count)
        .map(|i| temp.path().join(format!("note-{i}.txt")))
        .collect();
    for file in &files {
        std::fs::write(file, "text").unwrap();
    }
    let engine = engine_in(temp.path());
    let results = batch::convert(
        &engine,
        &files,
        Some(flip::plan::Format::Md),
        Preset::Normal,
        &|_, _| {},
        &|_, _| {},
    )
    .unwrap();
    for result in &results {
        let converted = result.as_ref().unwrap();
        assert!(
            converted.result.warnings.is_empty(),
            "{:?}",
            converted.result.warnings
        );
    }
    let journals = std::fs::read_dir(temp.path().join("undo"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".json")
        })
        .count();
    assert_eq!(journals, count);
    let first = results[0].as_ref().unwrap();
    assert!(engine.can_undo(&first.result.output).unwrap());
}

#[test]
fn mixed_same_format_batch_preserves_each_format_and_undo_bytes() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let files = [
        temp.path().join("screen.png"),
        temp.path().join("photo.JPG"),
    ];
    for file in &files {
        image::RgbImage::from_fn(32, 32, |x, y| image::Rgb([x as u8, y as u8, 80]))
            .save(file)
            .unwrap();
    }
    let originals: Vec<_> = files.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let done = Mutex::new(Vec::new());
    let results = batch::convert(
        &engine,
        &files,
        None,
        Preset::Smaller,
        &|_, _| {},
        &|i, success| done.lock().unwrap().push((i, success)),
    )
    .unwrap();
    for (i, result) in results.into_iter().enumerate() {
        let result = result.unwrap();
        assert_eq!(result.result.output.extension(), files[i].extension());
        image::open(&result.result.output).unwrap();
        let restored = engine.undo(&result.result.output).unwrap();
        assert_eq!(std::fs::read(restored).unwrap(), originals[i]);
    }
    let mut done = done.into_inner().unwrap();
    done.sort();
    assert_eq!(done, vec![(0, true), (1, true)]);
}

#[test]
fn duplicate_input_fails_without_a_second_replacement_and_reports_completion() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("note.txt");
    std::fs::write(&file, "preserve every byte\r\n").unwrap();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let done = Mutex::new(Vec::new());
    let results = batch::convert(
        &engine,
        &[file.clone(), file.clone()],
        Some(flip::plan::Format::Md),
        Preset::Normal,
        &|_, _| {},
        &|i, success| done.lock().unwrap().push((i, success)),
    )
    .unwrap();
    assert!(results[0].is_ok());
    assert!(
        results[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("same file appears more than once")
    );
    let output = &results[0].as_ref().unwrap().result.output;
    let restored = engine.undo(output).unwrap();
    assert_eq!(std::fs::read(restored).unwrap(), b"preserve every byte\r\n");
    let mut done = done.into_inner().unwrap();
    done.sort();
    assert_eq!(done, vec![(0, true), (1, false)]);
}

#[test]
fn canceled_batch_keeps_completed_outputs_undoable_and_queued_originals_intact() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..20)
        .map(|i| temp.path().join(format!("note-{i}.txt")))
        .collect();
    let source = b"Keep this original exactly.\r\n";
    for file in &files {
        std::fs::write(file, source).unwrap();
    }
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let cancellation = batch::Cancellation::default();
    let results = batch::convert_cancellable(
        &engine,
        &files,
        Some(flip::plan::Format::Md),
        Preset::Normal,
        &|_, _| {},
        &|_, success| {
            if success {
                cancellation.cancel();
            }
        },
        &cancellation,
    )
    .unwrap();
    let mut finished = 0;
    let mut canceled = 0;
    for (file, result) in files.iter().zip(results) {
        match result {
            Ok(converted) => {
                finished += 1;
                assert!(engine.can_undo(&converted.result.output).unwrap());
                assert!(
                    engine
                        .recovery_status(&converted.result.output)
                        .unwrap()
                        .is_empty()
                );
                let restored = engine.undo(&converted.result.output).unwrap();
                assert_eq!(std::fs::read(restored).unwrap(), source);
            }
            Err(error) => {
                assert!(error.is::<batch::Canceled>(), "{error:#}");
                canceled += 1;
                assert_eq!(std::fs::read(file).unwrap(), source);
                assert!(!file.with_extension("md").exists());
                assert!(engine.recovery_status(file).unwrap().is_empty());
            }
        }
    }
    assert!(finished > 0);
    assert!(canceled > 0);
    assert!(!std::fs::read_dir(temp.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".flip-")
    }));
}

#[test]
fn pre_canceled_batch_reports_each_file_without_touching_sources() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("note.txt");
    std::fs::write(&input, "original").unwrap();
    let cancellation = batch::Cancellation::default();
    cancellation.clone().cancel();
    let done = Mutex::new(Vec::new());
    let results = batch::convert_cancellable(
        &Engine::default(),
        std::slice::from_ref(&input),
        Some(flip::plan::Format::Md),
        Preset::Normal,
        &|_, _| panic!("canceled batch started conversion"),
        &|index, success| done.lock().unwrap().push((index, success)),
        &cancellation,
    )
    .unwrap();
    assert!(results[0].as_ref().unwrap_err().is::<batch::Canceled>());
    assert_eq!(*done.lock().unwrap(), [(0, false)]);
    assert_eq!(std::fs::read_to_string(input).unwrap(), "original");
}

#[cfg(windows)]
#[test]
fn windows_case_and_trailing_dot_aliases_cannot_convert_one_input_twice() {
    isolate::encoding_root();
    for alias_name in ["NOTE.TXT", "note.txt."] {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("note.txt");
        std::fs::write(&input, "original bytes\r\n").unwrap();
        let alias = temp.path().join(alias_name);
        let engine = Engine {
            store: StoreOptions {
                root: Some(temp.path().join("undo")),
                ..Default::default()
            },
        };
        let results = batch::convert(
            &engine,
            &[input.clone(), alias],
            Some(flip::plan::Format::Md),
            Preset::Normal,
            &|_, _| {},
            &|_, _| {},
        )
        .unwrap();
        assert!(results[0].is_ok(), "{alias_name}: {:?}", results[0]);
        assert!(results[1].is_err(), "{alias_name} was converted twice");
        let output = &results[0].as_ref().unwrap().result.output;
        let restored = engine.undo(output).unwrap();
        assert_eq!(std::fs::read(restored).unwrap(), b"original bytes\r\n");
        assert!(engine.recovery_status(&input).unwrap().is_empty());
    }
}

#[cfg(windows)]
#[test]
fn hardlinked_batch_inputs_are_rejected_without_replacing_either_name() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("note.txt");
    let alias = temp.path().join("linked.txt");
    std::fs::write(&input, "keep both names safe").unwrap();
    std::fs::hard_link(&input, &alias).unwrap();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let results = batch::convert(
        &engine,
        &[input.clone(), alias.clone()],
        Some(flip::plan::Format::Md),
        Preset::Normal,
        &|_, _| {},
        &|_, _| {},
    )
    .unwrap();
    assert!(results.iter().all(Result::is_err));
    for path in [input, alias] {
        assert_eq!(std::fs::read(&path).unwrap(), b"keep both names safe");
        assert!(!path.with_extension("md").exists());
        assert!(engine.recovery_status(&path).unwrap().is_empty());
    }
}
