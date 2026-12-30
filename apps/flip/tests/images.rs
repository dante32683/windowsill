#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use std::fs;

#[test]
fn avif_and_jpeg_decode_validate_and_undo() {
    isolate::encoding_root();
    if let Err(error) = flip::heif::check_avif_support() {
        assert!(
            std::env::var_os("FLIP_HEIF_LIBRARY").is_none(),
            "configured libheif failed: {error:#}"
        );
        eprintln!("SKIP native AVIF test (set FLIP_HEIF_LIBRARY): {error:#}");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("colors.png");
    image::RgbImage::from_fn(32, 16, |x, y| {
        image::Rgb([(x * 7) as u8, (y * 13) as u8, 180])
    })
    .save(&input)
    .unwrap();
    let original = fs::read(&input).unwrap();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let avif = engine
        .convert(&input, Format::Avif, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    let jpeg = engine
        .convert(&avif, Format::Jpg, Preset::Smaller, &|_| {})
        .unwrap()
        .result
        .output;
    assert_eq!(image::open(&jpeg).unwrap().width(), 32);
    let restored_avif = engine.undo(&jpeg).unwrap();
    let restored_png = engine.undo(&restored_avif).unwrap();
    assert_eq!(fs::read(restored_png).unwrap(), original);
}
