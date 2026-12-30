#[path = "fixtures/mpf_builder.rs"]
mod builder;
#[path = "fixtures/isolate.rs"]
mod isolate;
// "Smallest, near-identical" on generated images, through the engine and the CLI, in a temp folder.
use flip::{
    Engine,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use image::{ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// Every test in this process learns into one temp file, never the user's `%LOCALAPPDATA%\Flip\learned.json`.
fn learned_path() -> PathBuf {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: the tests in this binary all set the same value, and nothing reads the environment
        // concurrently with a write except through this same initializer.
        unsafe {
            std::env::set_var(
                flip::learned::PATH_OVERRIDE,
                dir.path().join("learned.json"),
            )
        };
        dir
    });
    dir.path().join("learned.json")
}

fn engine(dir: &Path) -> Engine {
    learned_path();
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

/// A small pseudo-random stream (a linear congruential generator) so the noise is the same every run.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        // Knuth's MMIX constants.
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn noise(&mut self, amplitude: i32) -> i32 {
        (self.next() % (2 * amplitude as u32 + 1)) as i32 - amplitude
    }
}

/// A photo-like image: smooth gradients, soft discs, and low grain, so the graphics classifier sees a
/// photo and the lossy encoders have something to save.
fn photo(width: u32, height: u32, grain: i32) -> RgbImage {
    let mut rng = Lcg(7);
    let mut image = RgbImage::new(width, height);
    for (x, y, p) in image.enumerate_pixels_mut() {
        let fx = x as f64 / width as f64;
        let fy = y as f64 / height as f64;
        let disc = |cx: f64, cy: f64, r: f64| {
            let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
            (1.0 - (d / r).min(1.0)).powi(2)
        };
        let base = [
            60.0 + 150.0 * fx + 60.0 * disc(0.3, 0.4, 0.25),
            80.0 + 120.0 * fy + 90.0 * disc(0.7, 0.6, 0.3),
            120.0 + 80.0 * (fx * fy) + 70.0 * disc(0.5, 0.2, 0.2),
        ];
        let c = base.map(|v| (v as i32 + rng.noise(grain)).clamp(0, 255) as u8);
        *p = Rgb(c);
    }
    image
}

/// A graphics image: two colors with hard edges, as a logo or text has.
fn graphics(width: u32, height: u32) -> RgbImage {
    RgbImage::from_fn(width, height, |x, y| {
        if (x / 40 + y / 40) % 2 == 0 || (x % 17 == 0) {
            Rgb([20, 30, 200])
        } else {
            Rgb([250, 250, 250])
        }
    })
}

fn save_jpeg(path: &Path, image: &RgbImage, quality: u8, exif: Option<&[u8]>) {
    save_jpeg_as(path, image, quality, exif, false);
}

/// `progressive` also turns on optimized Huffman tables, as a camera or a prior "Smallest" run would.
fn save_jpeg_as(
    path: &Path,
    image: &RgbImage,
    quality: u8,
    exif: Option<&[u8]>,
    progressive: bool,
) {
    let mut out = std::fs::File::create(path).unwrap();
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    if progressive {
        encoder.set_progressive(true);
        encoder.set_optimized_huffman_tables(true);
    }
    if let Some(exif) = exif {
        encoder.add_exif_metadata(exif).unwrap();
    }
    encoder
        .encode(
            image.as_raw(),
            image.width() as u16,
            image.height() as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .unwrap();
}

/// The TIFF fixture from `images.rs`: orientation 6, a GPS IFD with one value of 77s at offset 60.
fn exif_with_gps() -> Vec<u8> {
    let mut exif = vec![0u8; 84];
    exif[..8].copy_from_slice(b"II*\0\x08\0\0\0");
    exif[8..10].copy_from_slice(&2u16.to_le_bytes());
    exif[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
    exif[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
    exif[40..42].copy_from_slice(&1u16.to_le_bytes());
    exif[42..54].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 60, 0, 0, 0]);
    exif[60..84].fill(77);
    exif
}

fn convert(engine: &Engine, input: &Path, target: Format) -> flip::Conversion {
    engine
        .convert(input, target, Preset::Smallest, &|_| {})
        .unwrap()
}

#[test]
fn a_noisy_photo_jpeg_gets_smaller_passes_the_check_and_undoes() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("grain.jpg");
    save_jpeg(&input, &photo(900, 700, 6), 96, None);
    let original = std::fs::read(&input).unwrap();
    let engine = engine(dir.path());
    let conversion = convert(&engine, &input, Format::Jpg);
    assert!(!conversion.is_unchanged(), "{:?}", conversion.smallest);
    assert_eq!(conversion.result.output, input.canonicalize().unwrap());
    let report = conversion.smallest.unwrap();
    let chosen = report.chosen.unwrap();
    assert!(chosen.mean >= 85.0 && chosen.min >= 75.0, "{report:?}");
    let after = std::fs::metadata(&input).unwrap().len();
    assert_eq!(after, chosen.bytes);
    assert!(
        after * 100 <= original.len() as u64 * 90,
        "{after} of {}",
        original.len()
    );
    assert!(!report.rounds.is_empty() && report.rounds.len() <= 3);
    // The source's 4:2:0 sampling is kept: the SOF's Y component reads 0x22.
    let sof = original.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    assert_eq!(original[sof + 11], 0x22);
    let result = std::fs::read(&input).unwrap();
    let sof = result
        .windows(2)
        .position(|w| w == [0xff, 0xc2] || w == [0xff, 0xc0])
        .unwrap();
    assert_eq!(result[sof + 11], 0x22);
    assert!(engine.can_undo(&input).unwrap());
    engine.undo(&input).unwrap();
    assert_eq!(std::fs::read(&input).unwrap(), original);
    // A value was learned for JPEG photos.
    let learned = std::fs::read_to_string(learned_path()).unwrap();
    assert!(learned.contains("photo/jpg"), "{learned}");
}

#[test]
fn a_photo_png_becomes_a_webp_and_a_graphics_png_never_goes_lossy() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let input = dir.path().join("photo.png");
    photo(640, 480, 5).save(&input).unwrap();
    let before = std::fs::metadata(&input).unwrap().len();
    let conversion = convert(&engine, &input, Format::Png);
    assert!(!conversion.is_unchanged(), "{:?}", conversion.smallest);
    assert_eq!(conversion.plan.target, Format::Webp);
    assert_eq!(
        conversion.result.output,
        dir.path().canonicalize().unwrap().join("photo.webp")
    );
    assert!(!input.exists());
    let after = std::fs::metadata(&conversion.result.output).unwrap().len();
    assert!(after * 100 <= before * 90);
    assert_eq!(
        conversion.smallest.unwrap().kind.as_deref(),
        Some("photo/webp")
    );
    engine.undo(&conversion.result.output).unwrap();
    assert!(input.exists());

    let logo = dir.path().join("logo.png");
    graphics(500, 300).save(&logo).unwrap();
    let original = std::fs::read(&logo).unwrap();
    let conversion = convert(&engine, &logo, Format::Png);
    assert!(!conversion.is_unchanged(), "{:?}", conversion.unchanged);
    assert!(conversion.smallest.as_ref().unwrap().graphics);
    assert!(conversion.smallest.as_ref().unwrap().rounds.is_empty());
    assert_eq!(
        image::open(&conversion.result.output).unwrap().to_rgb8(),
        graphics(500, 300)
    );
    engine.undo(&conversion.result.output).unwrap();
    assert_eq!(std::fs::read(&logo).unwrap(), original);
    // No journal and no temp file were left beside it.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with(".flip-")), "{names:?}");
}

#[test]
fn a_jpeg_at_the_bottom_of_the_range_cannot_save_enough_and_keeps_its_original() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let input = dir.path().join("low.jpg");
    // Already at quality 70, progressive with optimized tables: the search's floor, so no candidate at
    // 70 or above saves 10% (a baseline source would, since the progressive transcode alone saves that).
    save_jpeg_as(&input, &photo(800, 600, 4), 70, None, true);
    let original = std::fs::read(&input).unwrap();
    let conversion = convert(&engine, &input, Format::Jpg);
    let reason = conversion
        .unchanged
        .clone()
        .unwrap_or_else(|| {
            panic!(
                "no candidate clears the saving floor: {:?}",
                conversion.smallest
            )
        })
        .reason;
    assert!(!reason.is_empty());
    assert_eq!(conversion.smallest.unwrap().chosen, None);
    assert_eq!(std::fs::read(&input).unwrap(), original);
}

#[test]
fn gps_is_removed_and_the_rest_of_the_exif_stays() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let input = dir.path().join("tagged.jpg");
    save_jpeg(&input, &photo(700, 500, 5), 95, Some(&exif_with_gps()));
    let conversion = convert(&engine, &input, Format::Jpg);
    assert!(!conversion.is_unchanged(), "{:?}", conversion.smallest);
    let decoder = image::ImageReader::open(&input)
        .unwrap()
        .with_guessed_format()
        .unwrap()
        .into_decoder()
        .unwrap();
    let mut decoder = decoder;
    let exif = image::ImageDecoder::exif_metadata(&mut decoder)
        .unwrap()
        .expect("EXIF kept");
    let exif = exif.strip_prefix(b"Exif\0\0".as_slice()).unwrap_or(&exif);
    // IFD0 and its orientation entry (normalized to 1) are still there; the GPS IFD and value are zeroed.
    assert_eq!(&exif[..8], b"II*\0\x08\0\0\0");
    assert_eq!(&exif[10..12], &[0x12, 1]);
    assert_eq!(exif[18], 1, "orientation normalized");
    assert!(exif[40..84].iter().all(|b| *b == 0), "GPS erased");
}

#[test]
fn an_image_with_alpha_keeps_its_alpha_exactly() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let input = dir.path().join("cutout.png");
    let base = photo(600, 400, 5);
    let rgba = RgbaImage::from_fn(600, 400, |x, y| {
        let Rgb([r, g, b]) = *base.get_pixel(x, y);
        // A soft edge of varying alpha across the middle, opaque left, transparent right.
        let alpha = (255i32 - (x as i32 - 250) * 3).clamp(0, 255) as u8;
        Rgba([r, g, b, if y % 97 == 0 { 128 } else { alpha }])
    });
    rgba.save(&input).unwrap();
    let conversion = convert(&engine, &input, Format::Png);
    assert!(!conversion.is_unchanged(), "{:?}", conversion.smallest);
    assert_eq!(conversion.plan.target, Format::Webp);
    let result = image::open(&conversion.result.output).unwrap().to_rgba8();
    let alpha_before: Vec<u8> = rgba.pixels().map(|p| p.0[3]).collect();
    let alpha_after: Vec<u8> = result.pixels().map(|p| p.0[3]).collect();
    assert_eq!(alpha_before, alpha_after);
}

#[test]
fn cli_lists_the_preset_for_images_and_reports_rounds_and_unchanged_results() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cli.jpg");
    save_jpeg(&input, &photo(900, 700, 3), 95, None);
    let logo = dir.path().join("logo.png");
    graphics(300, 200).save(&logo).unwrap();
    let learned = dir.path().join("learned.json");
    let flip = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_flip"))
            .args(args)
            .env("FLIP_UNDO_ROOT", dir.path().join("undo"))
            .env(flip::learned::PATH_OVERRIDE, &learned)
            .output()
            .unwrap()
    };
    let targets = flip(&["targets", input.to_str().unwrap()]);
    assert!(targets.status.success());
    let text = String::from_utf8(targets.stdout).unwrap();
    assert!(
        text.lines().any(|line| line == "smallest (preset)"),
        "{text}"
    );
    let targets = flip(&["targets", "--json", input.to_str().unwrap()]);
    let json: serde_json::Value = serde_json::from_slice(&targets.stdout).unwrap();
    assert_eq!(json["presets"][0]["preset"], "smallest");
    assert_eq!(json["presets"][0]["experimental"], false);

    // --to is optional with a preset.
    let output = flip(&[
        "convert",
        "--json",
        "--preset",
        "smallest",
        input.to_str().unwrap(),
        logo.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["ok"], true);
    let rows = json["results"].as_array().unwrap();
    assert_eq!(rows[0]["ok"], true);
    let rounds = rows[0]["conversion"]["smallest"]["rounds"]
        .as_array()
        .unwrap();
    assert!(!rounds.is_empty());
    for round in rounds {
        assert!(round["quality"].is_u64() && round["mean"].is_f64() && round["bytes"].is_u64());
    }
    assert!(
        rows[0]["conversion"].get("unchanged").is_none(),
        "{}",
        rows[0]
    );
    assert!(
        rows[1]["conversion"]["unchanged"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert!(learned.is_file());

    // The human output names both results, and --to without a preset is still required.
    let output = flip(&["convert", "--preset", "smallest", logo.to_str().unwrap()]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("Already as small as it gets"), "{text}");
    let output = flip(&["convert", logo.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn a_copy_refuses_an_unchanged_answer_and_a_video_without_a_move_is_unchanged() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let logo = dir.path().join("logo.png");
    graphics(300, 200).save(&logo).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let error = engine
        .convert_copy(
            &logo,
            Format::Png,
            Preset::Smallest,
            &out,
            &|_| {},
            &flip::batch::Cancellation::default(),
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("Already as small as it gets"),
        "{error:#}"
    );
    assert!(std::fs::read_dir(&out).unwrap().next().is_none());

    // A text file has no image move: unchanged, nothing written.
    let note = dir.path().join("note.txt");
    std::fs::write(&note, "plain").unwrap();
    let conversion = engine
        .convert(&note, Format::Md, Preset::Smallest, &|_| {})
        .unwrap();
    assert!(
        conversion
            .unchanged
            .unwrap()
            .reason
            .contains("no move for txt")
    );
    assert!(!dir.path().join("note.md").exists());
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "plain");
}

#[test]
fn a_png_photo_encoder_writes_a_valid_png_source() {
    isolate::encoding_root();
    // Guards the generator itself: the classifier must call it a photo, else the tests above test nothing.
    let image = photo(400, 300, 5);
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(image.as_raw(), 400, 300, image::ExtendedColorType::Rgb8)
        .unwrap();
    assert!(!flip::plan::is_graphics("png", &image));
    assert!(flip::plan::is_graphics("png", &graphics(400, 300)));
}

#[test]
fn smallest_keeps_jpeg_secondary_images_and_every_unrecognized_metadata_segment() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let input = dir.path().join("multi.jpg");
    save_jpeg(&input, &photo(800, 600, 4), 98, None);
    let primary = std::fs::read(&input).unwrap();
    let secondary = primary.clone();
    let mut original = builder::multi_picture(
        &primary,
        &[secondary],
        true,
        Some(b"<gainmap>keep</gainmap>"),
    );
    // Unknown marker goes before the MPF index, so rebuild offsets after inserting it.
    let layout = flip::mpf::inspect(
        &original,
        flip::chunks::jpeg_structure(&mut std::io::Cursor::new(&original))
            .unwrap()
            .primary_len as usize,
    )
    .unwrap();
    let mut new_primary = original[..2].to_vec();
    for (marker, payload) in [
        (0xfe, b"comment".as_slice()),
        (0xed, b"unknown APP13"),
        (0xe1, b"unknown APP1"),
    ] {
        new_primary.extend([0xff, marker]);
        new_primary.extend((payload.len() as u16 + 2).to_be_bytes());
        new_primary.extend(payload);
    }
    new_primary.extend(&original[2..layout.primary_len]);
    original = flip::mpf::assemble(&original, &layout, new_primary).unwrap();
    std::fs::write(&input, &original).unwrap();
    let layout = flip::mpf::inspect(
        &original,
        flip::chunks::jpeg_structure(&mut std::io::Cursor::new(&original))
            .unwrap()
            .primary_len as usize,
    )
    .unwrap();
    let converted = convert(&engine, &input, Format::Jpg);
    assert!(!converted.is_unchanged(), "{:?}", converted.unchanged);
    let after = std::fs::read(&converted.result.output).unwrap();
    let primary_len = flip::chunks::jpeg_structure(&mut std::io::Cursor::new(&after))
        .unwrap()
        .primary_len as usize;
    flip::mpf::verify(&original, &layout, &after, primary_len).unwrap();
    let headers = flip::chunks::jpeg_segments(&mut std::io::Cursor::new(&after)).unwrap();
    let before = flip::chunks::jpeg_segments(&mut std::io::Cursor::new(&original)).unwrap();
    for segment in before
        .iter()
        .filter(|s| matches!(s.marker, 0xfe | 0xed | 0xe1))
    {
        assert!(headers.contains(segment));
    }
    engine.undo(&converted.result.output).unwrap();
    assert_eq!(std::fs::read(input).unwrap(), original);
}

#[test]
fn png_color_signaling_and_unknown_chunks_take_the_lossless_path() {
    isolate::encoding_root();
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    for (name, kind, data) in [
        ("gamma", b"gAMA", 100000u32.to_be_bytes().to_vec()),
        ("cicp", b"cICP", vec![9, 16, 0, 1]),
        ("text", b"tEXt", b"Author\0keep me".to_vec()),
        (
            "xmp",
            b"iTXt",
            b"XML:com.adobe.xmp\0\0\0\0\0<xmp>keep me</xmp>".to_vec(),
        ),
    ] {
        let path = dir.path().join(format!("{name}.png"));
        photo(400, 300, 4).save(&path).unwrap();
        let base = std::fs::read(&path).unwrap();
        let mut original = base[..33].to_vec();
        let mut body = kind.to_vec();
        body.extend(&data);
        original.extend((data.len() as u32).to_be_bytes());
        original.extend(&body);
        original.extend(crc32(&body).to_be_bytes());
        original.extend(&base[33..]);
        std::fs::write(&path, &original).unwrap();
        let converted = convert(&engine, &path, Format::Png);
        if name == "xmp" {
            assert!(!converted.is_unchanged());
            assert_eq!(converted.plan.target, Format::Webp);
            let chunks = flip::chunks::riff_chunks(
                &mut std::io::Cursor::new(std::fs::read(&converted.result.output).unwrap()),
                b"WEBP",
            )
            .unwrap();
            assert!(
                chunks
                    .iter()
                    .any(|c| &c.kind == b"XMP " && c.data == b"<xmp>keep me</xmp>")
            );
        } else {
            assert!(converted.smallest.as_ref().unwrap().rounds.is_empty());
            assert_eq!(converted.plan.target, Format::Png);
            let after = flip::chunks::png_chunks(&mut std::io::Cursor::new(
                std::fs::read(&converted.result.output).unwrap(),
            ))
            .unwrap();
            assert!(
                after
                    .chunks
                    .iter()
                    .any(|c| &c.kind == kind && c.data == data)
            );
        }
        if !converted.is_unchanged() {
            engine.undo(&converted.result.output).unwrap();
        }
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
}

/// Run against the externally licensed upstream fixture, copied into a temp folder like every test.
#[test]
#[ignore = "external fixture: set FLIP_ULTRAHDR_FIXTURE to the manifest's upstream JPEG"]
fn real_ultrahdr_keeps_its_gain_map_and_valid_mpf() {
    isolate::encoding_root();
    let fixture = std::env::var_os("FLIP_ULTRAHDR_FIXTURE").expect("FLIP_ULTRAHDR_FIXTURE");
    let original = std::fs::read(fixture).unwrap();
    let structure = flip::chunks::jpeg_structure(&mut std::io::Cursor::new(&original)).unwrap();
    let layout = flip::mpf::inspect(&original, structure.primary_len as usize).unwrap();
    assert!(
        !layout.secondaries.is_empty(),
        "fixture needs a real gain map"
    );
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let path = dir.path().join("ultrahdr.jpg");
    std::fs::write(&path, &original).unwrap();
    let conversion = convert(&engine, &path, Format::Jpg);
    let after = std::fs::read(&conversion.result.output).unwrap();
    let candidate = flip::chunks::jpeg_structure(&mut std::io::Cursor::new(&after)).unwrap();
    flip::mpf::verify(&original, &layout, &after, candidate.primary_len as usize).unwrap();
    if !conversion.is_unchanged() {
        engine.undo(&conversion.result.output).unwrap();
    }
    assert_eq!(std::fs::read(path).unwrap(), original);
}
