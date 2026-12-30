//! `Engine::convert_copy`: converts into another folder and never touches the input.
//! Sources are generated in disposable directories; no ffmpeg or libheif is needed.
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine,
    batch::Cancellation,
    plan::{Format, Preset},
};
use std::{fs, path::Path, time::Duration};

const SIDE_PX: u32 = 32;

fn png(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    image::RgbImage::from_fn(SIDE_PX, SIDE_PX, |x, y| {
        image::Rgb([(x * 7) as u8, (y * 5) as u8, 90])
    })
    .save(&path)
    .unwrap();
    path
}

fn copy(input: &Path, target: Format, out: &Path) -> anyhow::Result<std::path::PathBuf> {
    Engine::default().convert_copy(
        input,
        target,
        Preset::Normal,
        out,
        &|_| {},
        &Cancellation::default(),
    )
}

#[test]
fn a_png_becomes_a_jpg_and_a_webp_and_the_input_is_untouched() {
    isolate::encoding_root();
    let source = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let input = png(source.path(), "shot.png");
    let bytes = fs::read(&input).unwrap();
    let modified = fs::metadata(&input).unwrap().modified().unwrap();
    // A coarse clock could hide a rewrite, so let it tick before converting.
    std::thread::sleep(Duration::from_millis(30));
    for (target, extension) in [(Format::Jpg, "jpg"), (Format::Webp, "webp")] {
        let output = copy(&input, target, out.path()).unwrap();
        assert_eq!(output, out.path().join(format!("shot.{extension}")));
        assert_eq!(image::open(&output).unwrap().width(), SIDE_PX);
    }
    assert_eq!(fs::read(&input).unwrap(), bytes);
    assert_eq!(fs::metadata(&input).unwrap().modified().unwrap(), modified);
    // Nothing else lands beside the input or the outputs: no undo journal, no temporary file.
    assert_eq!(fs::read_dir(source.path()).unwrap().count(), 1);
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 2);
}

#[test]
fn the_same_format_is_a_new_copy_not_a_replacement() {
    isolate::encoding_root();
    let source = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let input = png(source.path(), "shot.png");
    let bytes = fs::read(&input).unwrap();
    let output = Engine::default()
        .convert_copy(
            &input,
            Format::Png,
            Preset::Smaller,
            out.path(),
            &|_| {},
            &Cancellation::default(),
        )
        .unwrap();
    assert_eq!(output, out.path().join("shot.png"));
    assert_eq!(fs::read(&input).unwrap(), bytes);
}

#[test]
fn a_name_already_in_the_folder_fails_and_leaves_both_files() {
    isolate::encoding_root();
    let source = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let input = png(source.path(), "shot.png");
    let bytes = fs::read(&input).unwrap();
    let existing = out.path().join("shot.jpg");
    fs::write(&existing, b"already here").unwrap();
    let error = copy(&input, Format::Jpg, out.path()).unwrap_err();
    assert!(format!("{error:#}").contains("already exists"), "{error:#}");
    assert_eq!(fs::read(&existing).unwrap(), b"already here");
    assert_eq!(fs::read(&input).unwrap(), bytes);
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
}

#[test]
fn a_canceled_copy_writes_nothing() {
    isolate::encoding_root();
    let source = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let input = png(source.path(), "shot.png");
    let cancellation = Cancellation::default();
    cancellation.cancel();
    let error = Engine::default()
        .convert_copy(
            &input,
            Format::Jpg,
            Preset::Normal,
            out.path(),
            &|_| {},
            &cancellation,
        )
        .unwrap_err();
    assert!(error.downcast_ref::<flip::batch::Canceled>().is_some());
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0);
}

#[test]
fn encoders_that_need_native_tools_report_whether_they_are_available() {
    isolate::encoding_root();
    let engine = Engine::default();
    // Raster and text targets have no native dependency.
    assert!(engine.can_encode(Format::Jpg));
    assert!(engine.can_encode(Format::Txt));
    // The others agree with the lookups they are defined by.
    assert_eq!(engine.can_encode(Format::Avif), flip::heif::library_found());
    assert_eq!(
        engine.can_encode(Format::Mp4),
        flip::media::tool("ffmpeg").is_ok()
    );
}

#[test]
fn an_encoders_snapshot_answers_without_looking_and_defaults_to_nothing_found() {
    isolate::encoding_root();
    let none = flip::Encoders::default();
    assert!(none.can_encode(Format::Jpg));
    assert!(!none.can_encode(Format::Avif));
    assert!(!none.can_encode(Format::Mp4));
    assert!(!none.can_encode(Format::Mp3));
    let all = flip::Encoders {
        heif: true,
        media: true,
    };
    assert!(
        all.can_encode(Format::Avif) && all.can_encode(Format::Mp4) && all.can_encode(Format::Mp3)
    );
}
