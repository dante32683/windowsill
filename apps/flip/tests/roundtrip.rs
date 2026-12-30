#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use std::{fs, path::Path};

fn engine(dir: &Path, cap: u64) -> Engine {
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo-store")),
            cap,
            ..Default::default()
        },
    }
}
#[test]
fn text_roundtrip_after_rename_and_move_and_later_conversion() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine(temp.path(), 5_000_000_000);
    let input = temp.path().join("notes.md");
    let original = b"# Original\n\nKeep **all** bytes.\r\n";
    fs::write(&input, original).unwrap();
    let converted = engine
        .convert(&input, Format::Txt, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    let moved_dir = temp.path().join("moved");
    fs::create_dir(&moved_dir).unwrap();
    let moved = moved_dir.join("renamed.txt");
    fs::rename(&converted, &moved).unwrap();
    assert!(engine.can_undo(&moved).unwrap());
    // Opening the store for another conversion must not recover this committed,
    // moved file as though publication had been interrupted.
    let other = temp.path().join("other.txt");
    fs::write(&other, "text").unwrap();
    engine
        .convert(&other, Format::Md, Preset::Normal, &|_| {})
        .unwrap();
    assert!(!input.exists());
    assert!(engine.can_undo(&moved).unwrap());
    let restored = engine.undo(&moved).unwrap();
    assert_eq!(
        restored,
        fs::canonicalize(moved_dir.join("renamed.md")).unwrap()
    );
    assert_eq!(fs::read(restored).unwrap(), original);
    assert!(!moved.exists());
}
#[test]
fn image_roundtrip_and_collision_safety() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine(temp.path(), 100_000);
    let input = temp.path().join("graphic.png");
    image::RgbImage::from_fn(64, 32, |x, _| {
        image::Rgb([if x < 32 { 255 } else { 0 }, 0, 0])
    })
    .save(&input)
    .unwrap();
    let original = fs::read(&input).unwrap();
    let converted = engine
        .convert(&input, Format::Webp, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    assert_eq!(
        image::open(&converted).unwrap().to_rgb8().get_pixel(5, 5).0,
        [255, 0, 0]
    );
    fs::write(&input, b"collision").unwrap();
    assert!(engine.undo(&converted).is_err());
    assert_eq!(fs::read(&input).unwrap(), b"collision");
    assert!(converted.exists());
    fs::remove_file(&input).unwrap();
    engine.undo(&converted).unwrap();
    assert_eq!(fs::read(&input).unwrap(), original);
}
#[test]
fn pruning_keeps_newest_and_same_format_undo() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine(temp.path(), 1);
    let a = temp.path().join("a.txt");
    let b = temp.path().join("b.txt");
    fs::write(&a, "first").unwrap();
    fs::write(&b, "second").unwrap();
    let a = engine
        .convert(&a, Format::Md, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    let b = engine
        .convert(&b, Format::Md, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    assert!(!engine.can_undo(&a).unwrap());
    assert!(engine.can_undo(&b).unwrap());
    engine.undo(&b).unwrap();
    assert_eq!(
        fs::read_to_string(b.with_extension("txt")).unwrap(),
        "second"
    );
    let png = temp.path().join("same.png");
    image::RgbImage::new(8, 8).save(&png).unwrap();
    let bytes = fs::read(&png).unwrap();
    engine
        .convert(&png, Format::Png, Preset::Smaller, &|_| {})
        .unwrap();
    assert!(engine.can_undo(&png).unwrap());
    engine.undo(&png).unwrap();
    assert_eq!(fs::read(png).unwrap(), bytes);
}
#[test]
fn corrupt_input_and_destination_do_not_replace_original() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine(temp.path(), 1000);
    let input = temp.path().join("bad.png");
    let bytes = b"\x89PNG\r\n\x1a\ninvalid";
    fs::write(&input, bytes).unwrap();
    assert!(
        engine
            .convert(&input, Format::Webp, Preset::Normal, &|_| {})
            .is_err()
    );
    assert_eq!(fs::read(&input).unwrap(), bytes);
    assert!(!input.with_extension("webp").exists());
}
#[cfg(windows)]
#[test]
fn protected_handle_prevents_writer_and_path_replacement() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("input.txt");
    fs::write(&path, "safe").unwrap();
    let guard = flip::undo::protected(&path).unwrap();
    assert!(fs::write(&path, "changed").is_err());
    assert!(fs::rename(&path, path.with_extension("moved")).is_err());
    drop(guard);
    assert_eq!(fs::read_to_string(path).unwrap(), "safe");
}

#[cfg(windows)]
#[test]
fn undo_rejects_symbolic_and_hard_links_before_canonicalizing() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let engine = engine(temp.path(), 100_000);
    let input = temp.path().join("source.png");
    image::RgbImage::new(32, 32).save(&input).unwrap();
    let original = fs::read(&input).unwrap();
    let output = engine
        .convert(&input, Format::Webp, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    let converted = fs::read(&output).unwrap();
    let symbolic = temp.path().join("symbolic.webp");
    std::os::windows::fs::symlink_file(&output, &symbolic).unwrap();
    assert!(engine.can_undo(&symbolic).is_err());
    assert!(engine.undo(&symbolic).is_err());
    assert_eq!(fs::read(&output).unwrap(), converted);
    assert!(!input.exists());
    fs::remove_file(symbolic).unwrap();
    let hard = temp.path().join("hard.webp");
    fs::hard_link(&output, &hard).unwrap();
    assert!(engine.can_undo(&hard).is_err());
    assert!(engine.undo(&hard).is_err());
    assert_eq!(fs::read(&output).unwrap(), converted);
    fs::remove_file(hard).unwrap();
    assert!(engine.can_undo(&output).unwrap());
    let restored = engine.undo(&output).unwrap();
    assert_eq!(fs::read(restored).unwrap(), original);
}
