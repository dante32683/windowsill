#![cfg(feature = "presets")]
#[path = "fixtures/isolate.rs"]
mod isolate;

use image::{ImageDecoder, Rgb, RgbImage};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(args)
        .env("FLIP_UNDO_ROOT", dir.join("undo"))
        .env("FLIP_SETTINGS", dir.join("settings.json"))
        .env(
            flip::calibration::store::PATH_OVERRIDE,
            dir.join("calibration.json"),
        )
        .env(flip::learned::PATH_OVERRIDE, dir.join("learned.json"))
        .output()
        .unwrap()
}

fn result(output: Output) -> Value {
    assert!(
        output.status.success(),
        "stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn share(dir: &Path, input: &Path) -> Value {
    let value = result(cli(
        dir,
        &[
            "convert",
            "--json",
            "--preset",
            "sharing",
            input.to_str().unwrap(),
        ],
    ));
    assert_eq!(value["ok"], true);
    assert_eq!(value["results"][0]["ok"], true);
    value["results"][0]["conversion"].clone()
}

fn output_path(conversion: &Value) -> PathBuf {
    conversion["result"]["output"].as_str().unwrap().into()
}

fn image(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        Rgb([(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8])
    })
}

fn save_jpeg(path: &Path, width: u32, height: u32, exif: Option<&[u8]>) {
    let pixels = image(width, height);
    let mut output = std::fs::File::create(path).unwrap();
    let mut encoder = jpeg_encoder::Encoder::new(&mut output, 90);
    if let Some(exif) = exif {
        encoder.add_exif_metadata(exif).unwrap();
    }
    encoder
        .encode(
            pixels.as_raw(),
            width as u16,
            height as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
}

#[test]
fn sharing_cli_lists_the_experimental_preset_and_saves_numbered_copies_with_undo() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("photo.png");
    image(2400, 1200).save(&input).unwrap();
    let before = std::fs::read(&input).unwrap();
    let targets = result(cli(
        dir.path(),
        &["targets", "--json", input.to_str().unwrap()],
    ));
    let preset = targets["presets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["preset"] == "sharing")
        .expect("sharing offered for images");
    assert_eq!(preset["experimental"], true);

    let first = output_path(&share(dir.path(), &input));
    assert_eq!(first.file_name().unwrap(), "photo (shared).jpg");
    assert_eq!(image::image_dimensions(&first).unwrap(), (2048, 1024));
    let first_bytes = std::fs::read(&first).unwrap();
    let second = output_path(&share(dir.path(), &input));
    assert_eq!(second.file_name().unwrap(), "photo (shared) (2).jpg");
    assert_eq!(std::fs::read(&first).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&input).unwrap(), before);

    // Undo follows the shared file after a user rename, and removes only that derived copy.
    let renamed = dir.path().join("renamed.jpg");
    std::fs::rename(&second, &renamed).unwrap();
    let undone = result(cli(
        dir.path(),
        &["undo", "--json", renamed.to_str().unwrap()],
    ));
    assert_eq!(undone["removed"], true);
    assert!(!renamed.exists());
    assert_eq!(std::fs::read(&input).unwrap(), before);
    assert_eq!(std::fs::read(&first).unwrap(), first_bytes);
}

#[test]
fn sharing_does_not_enlarge_small_images_and_keeps_a_suitable_jpeg_unchanged() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("small.png");
    image(320, 200).save(&png).unwrap();
    let converted = share(dir.path(), &png);
    assert_eq!(
        image::image_dimensions(output_path(&converted)).unwrap(),
        (320, 200)
    );
    let report = &converted["sharing"];
    assert_eq!(report["encodes"], 1);
    assert_eq!(report["rung"], Value::Null);
    assert_eq!(
        report["output_bytes"],
        std::fs::metadata(output_path(&converted)).unwrap().len()
    );

    let jpeg = dir.path().join("suitable.jpg");
    save_jpeg(&jpeg, 800, 600, None);
    let before = std::fs::read(&jpeg).unwrap();
    let unchanged = share(dir.path(), &jpeg);
    assert_eq!(
        unchanged["unchanged"]["reason"],
        "Already small enough to share"
    );
    assert_eq!(output_path(&unchanged), jpeg.canonicalize().unwrap());
    assert_eq!(std::fs::read(&jpeg).unwrap(), before);
    assert!(!dir.path().join("suitable (shared).jpg").exists());
    let human = cli(
        dir.path(),
        &["convert", "--preset", "sharing", jpeg.to_str().unwrap()],
    );
    assert!(human.status.success());
    assert!(
        String::from_utf8(human.stdout)
            .unwrap()
            .starts_with("Already small enough to share: ")
    );
}

#[test]
fn sharing_rotates_pixels_and_removes_gps_from_a_small_jpeg_copy() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("located.jpg");
    // TIFF: orientation 6, and a GPS IFD with three rationals at offset 60.
    let mut exif = vec![0u8; 84];
    exif[..8].copy_from_slice(b"II*\0\x08\0\0\0");
    exif[8..10].copy_from_slice(&2u16.to_le_bytes());
    exif[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
    exif[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
    exif[40..42].copy_from_slice(&1u16.to_le_bytes());
    exif[42..54].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 60, 0, 0, 0]);
    exif[60..84].fill(77);
    save_jpeg(&input, 800, 600, Some(&exif));
    let before = std::fs::read(&input).unwrap();
    let converted = share(dir.path(), &input);
    assert!(converted.get("unchanged").is_none());
    let output = output_path(&converted);
    assert_eq!(image::image_dimensions(&output).unwrap(), (600, 800));
    let mut decoder = image::ImageReader::open(&output)
        .unwrap()
        .with_guessed_format()
        .unwrap()
        .into_decoder()
        .unwrap();
    let output_exif = decoder
        .exif_metadata()
        .unwrap()
        .expect("non-GPS EXIF retained");
    let output_exif = output_exif
        .strip_prefix(b"Exif\0\0")
        .unwrap_or(&output_exif);
    assert_eq!(output_exif[18], 1, "orientation normalized");
    assert!(
        output_exif[40..84].iter().all(|byte| *byte == 0),
        "GPS IFD and values erased"
    );
    assert_eq!(std::fs::read(&input).unwrap(), before);
}
