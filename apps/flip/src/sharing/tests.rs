use super::*;
use image::{GenericImageView, ImageEncoder};

const LIMIT: u64 = 20_000_000;

fn run(input: &Path, output: &Path) -> Outcome {
    let plan = plan::plan_sharing(input).unwrap();
    convert(&plan, output, LIMIT, &|_| {}, &Cancellation::default()).unwrap()
}

#[test]
fn image_sharing_caps_the_long_side_and_never_enlarges() {
    let dir = tempfile::tempdir().unwrap();
    for (width, height, expected) in [
        (2048, 10, (2048, 10)),
        (128, 64, (128, 64)),
        (4096, 40, (2048, 20)),
    ] {
        let input = dir.path().join(format!("{width}.png"));
        let output = dir.path().join(format!("{width}.jpg"));
        image::RgbImage::new(width, height).save(&input).unwrap();
        let original = std::fs::read(&input).unwrap();
        assert!(matches!(run(&input, &output), Outcome::Written { .. }));
        assert_eq!(image::open(&output).unwrap().dimensions(), expected);
        assert_eq!(std::fs::read(&input).unwrap(), original);
    }
}

#[test]
fn jpeg_already_under_the_cap_creates_no_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("photo.jpg");
    let output = dir.path().join("output.jpg");
    image::RgbImage::new(2048, 2).save(&input).unwrap();
    assert!(matches!(run(&input, &output), Outcome::Unchanged { .. }));
    assert!(!output.exists());
}

#[test]
fn orientation_is_applied_before_the_sharing_jpeg_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("rotated.png");
    let output = dir.path().join("output.jpg");
    // TIFF little endian: first IFD at 8, one SHORT orientation entry, value 6 (90 degrees clockwise).
    let exif = [
        b'I', b'I', 42, 0, 8, 0, 0, 0, 1, 0, 0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0,
    ];
    let mut encoder = image::codecs::png::PngEncoder::new(File::create(&input).unwrap());
    encoder.set_exif_metadata(exif.to_vec()).unwrap();
    encoder
        .write_image(&[0; 12 * 8 * 3], 12, 8, image::ExtendedColorType::Rgb8)
        .unwrap();
    assert!(matches!(run(&input, &output), Outcome::Written { .. }));
    assert_eq!(image::open(&output).unwrap().dimensions(), (8, 12));
}

#[test]
fn sharing_uses_blind_test_quality_and_its_own_resize_cap() {
    assert_eq!(
        plan::image_preset(false, Preset::Sharing, None).jpeg_quality,
        80
    );
    assert_eq!(
        plan::image_preset(true, Preset::Sharing, None).jpeg_quality,
        95
    );
    assert_eq!(
        plan::image_preset(false, Preset::Sharing, None).max_side,
        Some(2048)
    );
    assert!(plan::image_preset(false, Preset::Sharing, None).drop_gps);
}

#[test]
fn an_image_never_publishes_past_a_small_configured_budget() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("photo.png");
    image::RgbImage::from_pixel(100, 100, image::Rgb([100, 120, 140]))
        .save(&input)
        .unwrap();
    let plan = plan::plan_sharing(&input).unwrap();
    let error = convert(
        &plan,
        &dir.path().join("candidate.jpg"),
        1,
        &|_| {},
        &Cancellation::default(),
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("couldn't fit this under"));
    assert!(input.exists());
}
