use super::*;

#[test]
fn pending_guesses_use_extensions_and_selection_intersection() {
    let image = guess(&["missing.JPG".into(), "cloud.png".into()]);
    assert_eq!(
        image.targets,
        targets(&Detection {
            kind: Kind::Image,
            source: "jpg".into(),
            animated: false,
        })
    );
    assert!(image.smaller);
    assert!(
        guess(&["image.png".into(), "movie.mp4".into()])
            .targets
            .is_empty()
    );
    assert_eq!(
        guess(&["notes.md".into()]).targets,
        [Format::Txt, Format::Html]
    );
    assert!(guess(&["unknown.bin".into()]).targets.is_empty());
    assert!(!guess(&["photo.heic".into()]).smaller);
}

#[test]
fn intersection_retains_engine_order_and_any_undo() {
    let a = Availability {
        targets: vec![Format::Webp, Format::Jpg, Format::Png],
        smaller: true,
        ..Default::default()
    };
    let b = Availability {
        targets: vec![Format::Png, Format::Webp],
        undo: true,
        ..Default::default()
    };
    let common = intersect([a, b]);
    assert_eq!(common.targets, [Format::Webp, Format::Png]);
    assert!(!common.smaller);
    assert!(common.undo);
}

#[test]
fn guessing_a_video_offers_more_formats_and_a_gif_does_not() {
    assert!(!guess(&["clip.mp4".into()]).more.is_empty());
    assert!(guess(&["anim.gif".into()]).more.is_empty());
}

#[test]
fn copy_plans_name_the_output_in_the_copy_folder_and_keep_dotted_stems() {
    let dir = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let input = dir.path().join("v1.2.png");
    std::fs::write(&input, b"\x89PNG\r\n\x1a\n").unwrap();
    let plan = plan_copy(&input, Format::Jpg, Preset::Normal, out.path()).unwrap();
    assert_eq!(plan.output, out.path().join("v1.2.jpg"));
    assert!(!plan.more);
    // The same format is a new copy too, not a recompression in place.
    let same = plan_copy(&input, Format::Png, Preset::Smaller, out.path()).unwrap();
    assert_eq!(same.output, out.path().join("v1.2.png"));
    // A name that already exists in the copy folder is refused; one beside the input is not.
    std::fs::write(dir.path().join("v1.2.jpg"), b"beside").unwrap();
    std::fs::write(out.path().join("v1.2.jpg"), b"there").unwrap();
    assert!(plan_copy(&input, Format::Jpg, Preset::Normal, out.path()).is_err());
    let other = tempfile::tempdir().unwrap();
    assert!(plan_copy(&input, Format::Jpg, Preset::Normal, other.path()).is_ok());
}

#[cfg(feature = "engine")]
#[test]
fn format_parser_accepts_each_extension_and_the_jpeg_alias() {
    use clap::ValueEnum;

    let variants = Format::value_variants();
    assert_eq!(SUPPORTED_FORMATS.len(), variants.len());
    for &format in variants {
        assert!(SUPPORTED_FORMATS.contains(&format));
        assert_eq!(format.extension().parse::<Format>().unwrap(), format);
        assert_eq!(
            serde_json::to_value(format).unwrap().as_str(),
            Some(format.extension())
        );
    }
    assert_eq!("JPEG".parse::<Format>().unwrap(), Format::Jpg);
    assert_eq!("MP4".parse::<Format>().unwrap(), Format::Mp4);
    assert_eq!(
        "heic".parse::<Format>().unwrap_err().to_string(),
        "unsupported format: heic"
    );
}

#[test]
fn ftyp_reads_aligned_brands_and_rejects_sequences() {
    let ftyp = |major: &[u8; 4], minor: &[u8; 4], compatible: &[u8]| {
        let mut bytes = ((16 + compatible.len()) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(major);
        bytes.extend_from_slice(minor);
        bytes.extend_from_slice(compatible);
        bytes
    };
    assert_eq!(
        image_brand(&ftyp(b"avif", b"\0\0\0\0", b"mif1")).unwrap(),
        Some("avif")
    );
    assert_eq!(
        image_brand(&ftyp(b"mif1", b"\0\0\0\0", b"heic")).unwrap(),
        Some("heic")
    );
    for brands in [b"avis".as_slice(), b"avifavis", b"msf1", b"hevc", b"hevx"] {
        assert!(image_brand(&ftyp(b"avif", b"\0\0\0\0", brands)).is_err());
    }
    assert!(image_brand(&ftyp(b"mif1", b"\0\0\0\0", b"")).is_err());
    assert_eq!(image_brand(&ftyp(b"isom", b"avif", b"xxxx")).unwrap(), None);
    // A brand in the following box is not part of ftyp.
    let mut bytes = ftyp(b"isom", b"\0\0\0\0", b"");
    bytes.extend_from_slice(b"avif");
    assert_eq!(image_brand(&bytes).unwrap(), None);
    assert!(image_brand(&bytes[..12]).is_err());
}

#[test]
fn presets_match_decision() {
    for (small, jpg, webp) in [(false, 90, 95.), (true, 80, 90.)] {
        let p = if small {
            Preset::Smaller
        } else {
            Preset::Normal
        };
        let photo = image_preset(false, p, None);
        assert_eq!(photo.jpeg_quality, jpg);
        assert_eq!(photo.jpeg_subsampling, Subsampling::S444);
        assert_eq!(photo.webp_quality, webp);
        assert_eq!(photo.avif_quality, if small { 87 } else { 94 });
        assert_eq!(photo.avif_subsampling, Subsampling::S444);
        assert_eq!(image_preset(true, p, None).jpeg_quality, 95);
        assert!(image_preset(true, p, None).webp_lossless);
        assert_eq!(photo.max_side, small.then_some(2560));
    }
}

fn jpeg(quality: u8, subsampling: Subsampling) -> JpegSource {
    JpegSource {
        quality,
        exact: true,
        subsampling,
    }
}

#[test]
fn a_jpeg_source_is_matched_below_the_fixed_values() {
    // A typical phone or web JPEG: 4:2:0 at 80.
    let source = jpeg(80, Subsampling::S420);
    let normal = image_preset(false, Preset::Normal, None);
    let matched = image_preset(false, Preset::Normal, Some(&source));
    assert_eq!(matched.jpeg_quality, 80);
    assert_eq!(matched.jpeg_subsampling, Subsampling::S420);
    assert_eq!(matched.avif_subsampling, Subsampling::S420);
    assert!(matched.webp_quality <= normal.webp_quality);
    assert!(matched.avif_quality <= normal.avif_quality);
    // 4:2:2 keeps 4:2:2 in a JPEG, and full color in AVIF (AV1's 4:2:2 is its professional profile).
    let wide = image_preset(false, Preset::Normal, Some(&jpeg(80, Subsampling::S422)));
    assert_eq!(wide.jpeg_subsampling, Subsampling::S422);
    assert_eq!(wide.avif_subsampling, Subsampling::S444);
}

#[test]
fn matching_never_goes_above_the_fixed_values() {
    for subsampling in [Subsampling::S420, Subsampling::S444] {
        for quality in 1..=100 {
            for preset in [Preset::Normal, Preset::Smaller] {
                let fixed = image_preset(false, preset, None);
                let m = image_preset(false, preset, Some(&jpeg(quality, subsampling)));
                assert!(
                    m.jpeg_quality <= fixed.jpeg_quality,
                    "q{quality} {preset:?}"
                );
                assert!(
                    m.webp_quality <= fixed.webp_quality,
                    "q{quality} {preset:?}"
                );
                assert!(
                    m.avif_quality <= fixed.avif_quality,
                    "q{quality} {preset:?}"
                );
                assert_eq!((m.max_side, m.drop_gps), (fixed.max_side, fixed.drop_gps));
            }
        }
    }
    // A q100 4:4:4 source gets exactly the fixed values.
    let top = image_preset(false, Preset::Normal, Some(&jpeg(100, Subsampling::S444)));
    assert_eq!(top, image_preset(false, Preset::Normal, None));
}

#[test]
fn sharing_and_graphics_keep_the_fixed_values() {
    let source = jpeg(60, Subsampling::S420);
    assert_eq!(
        image_preset(false, Preset::Sharing, Some(&source)),
        image_preset(false, Preset::Sharing, None)
    );
    assert_eq!(
        image_preset(true, Preset::Normal, Some(&source)),
        image_preset(true, Preset::Normal, None)
    );
}
#[test]
fn graphics_source_and_pixels() {
    let flat = image::RgbImage::new(100, 100);
    assert!(is_graphics("png", &flat));
    assert!(!is_graphics("jpg", &flat));
    let photo = image::RgbImage::from_fn(256, 256, |x, y| {
        image::Rgb([x as u8, y as u8, (x ^ y) as u8])
    });
    assert!(!is_graphics("png", &photo));
}
#[test]
fn sparse_text_with_many_antialias_colors_is_graphics() {
    let sparse = image::RgbImage::from_fn(512, 256, |x, y| {
        if y < 12 {
            image::Rgb([x as u8, y as u8, (x ^ y) as u8])
        } else if (30..65).contains(&y) && x % 16 < 3 {
            image::Rgb([0, 0, 0])
        } else {
            image::Rgb([255, 255, 255])
        }
    });
    assert!(is_graphics("png", &sparse));
    assert!(!is_graphics("jpg", &sparse));
}
// One image block: separator, 9-byte descriptor without a local table,
// LZW minimum code size, one two-byte data sub-block, and the terminator.
const GIF_FRAME: &[u8] = &[
    GIF_IMAGE_SEPARATOR,
    0,
    0,
    0,
    0,
    1,
    0,
    1,
    0,
    0,
    2,
    2,
    0x44,
    0x01,
    0,
];
// Graphic control extension: introducer, label, one 4-byte sub-block, terminator.
const GIF_CONTROL: &[u8] = &[GIF_EXTENSION_INTRODUCER, 0xf9, 4, 0, 10, 0, 0, 0];
const GIF_TRAILER: u8 = 0x3b;

fn gif(frames: usize) -> Vec<u8> {
    // Header, then a screen descriptor with a two-entry global color table.
    let mut bytes = b"GIF89a".to_vec();
    bytes.extend([1, 0, 1, 0, GIF_COLOR_TABLE_FLAG, 0, 0]);
    bytes.extend([0, 0, 0, 255, 255, 255]);
    for _ in 0..frames {
        bytes.extend(GIF_CONTROL);
        bytes.extend(GIF_FRAME);
    }
    bytes.push(GIF_TRAILER);
    bytes
}

#[test]
fn only_a_gif_with_two_frames_is_animated() {
    let dir = tempfile::tempdir().unwrap();
    let animated_of = |frames: usize| {
        let path = dir.path().join(format!("{frames}.gif"));
        std::fs::write(&path, gif(frames)).unwrap();
        let detection = detect(&path).unwrap();
        assert_eq!(detection.source, "gif");
        detection.animated
    };
    assert!(!animated_of(1));
    assert!(animated_of(2));
    assert!(animated_of(3));
    // A truncated file counts as static instead of failing the menu.
    let cut = dir.path().join("cut.gif");
    std::fs::write(&cut, &gif(2)[..30]).unwrap();
    assert!(!detect(&cut).unwrap().animated);
    // Only GIFs are scanned.
    let png = dir.path().join("a.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();
    assert!(!detect(&png).unwrap().animated);
}

#[test]
fn more_targets_are_possible_but_lossy_conversions() {
    let detection = |kind, source: &str, animated| Detection {
        kind,
        source: source.into(),
        animated,
    };
    assert_eq!(
        more_targets(&detection(Kind::Video, "mp4", false)),
        [Format::Mp3, Format::Wav, Format::Flac, Format::Gif]
    );
    assert_eq!(
        more_targets(&detection(Kind::Image, "gif", true)),
        [Format::Mp4, Format::Webm]
    );
    for (kind, source) in [
        (Kind::Image, "gif"),
        (Kind::Image, "png"),
        (Kind::Heic, "heic"),
        (Kind::Audio, "mp3"),
        (Kind::Markdown, "md"),
        (Kind::Text, "txt"),
    ] {
        assert!(more_targets(&detection(kind, source, false)).is_empty());
    }
    // A "more" target is never also a normal one, so the CLI needs no flag.
    for (kind, source, animated) in [(Kind::Video, "mp4", false), (Kind::Image, "gif", true)] {
        let d = detection(kind, source, animated);
        assert!(more_targets(&d).iter().all(|f| !targets(&d).contains(f)));
    }
}

#[test]
fn more_plans_name_a_new_file_beside_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    // A minimal ftyp box: size 16, "ftyp", brand "isom", minor version 0.
    let mut ftyp = 16u32.to_be_bytes().to_vec();
    ftyp.extend(b"ftypisom\0\0\0\0");
    std::fs::write(&input, &ftyp).unwrap();
    let canonical = std::fs::canonicalize(&input).unwrap();
    let normal = plan(&input, Format::Mkv, Preset::Normal).unwrap();
    assert!(!normal.more);
    let more = plan(&input, Format::Mp3, Preset::Normal).unwrap();
    assert!(more.more);
    assert_eq!(more.input, canonical);
    assert_eq!(more.output, canonical.with_extension("mp3"));
    assert!(plan(&input, Format::Gif, Preset::Normal).unwrap().more);
    // A taken name is not a planning error: the commit numbers the file when it publishes.
    std::fs::write(dir.path().join("clip.mp3"), b"taken").unwrap();
    let taken = plan(&input, Format::Mp3, Preset::Normal).unwrap();
    assert_eq!(taken.output, canonical.with_extension("mp3"));
    assert!(plan(&input, Format::Png, Preset::Normal).is_err());
    // A video named like its target never "recompresses" itself: its output is the input's own
    // name, which the commit numbers because the input holds it.
    let odd = dir.path().join("odd.gif");
    std::fs::write(&odd, &ftyp).unwrap();
    let odd_plan = plan(&odd, Format::Gif, Preset::Normal).unwrap();
    assert!(odd_plan.more);
    assert_eq!(odd_plan.output, odd_plan.input);
}

#[test]
fn numbered_names_follow_explorer_and_keep_dotted_stems() {
    let photo = Path::new("C:/pics/photo.jpg");
    assert_eq!(numbered_name(photo, 1), photo);
    assert_eq!(numbered_name(photo, 2), Path::new("C:/pics/photo (2).jpg"));
    assert_eq!(
        numbered_name(photo, 10),
        Path::new("C:/pics/photo (10).jpg")
    );
    assert_eq!(
        numbered_name(Path::new("C:/pics/v1.2.png"), 3),
        Path::new("C:/pics/v1.2 (3).png")
    );
    assert_eq!(
        numbered_name(Path::new("C:/pics/README"), 2),
        Path::new("C:/pics/README (2)")
    );
}

#[test]
fn text_targets_are_directional() {
    assert_eq!(
        targets(&Detection {
            kind: Kind::Markdown,
            source: "md".into(),
            animated: false
        }),
        vec![Format::Txt, Format::Html]
    );
    assert_eq!(
        targets(&Detection {
            kind: Kind::Text,
            source: "txt".into(),
            animated: false
        }),
        vec![Format::Md]
    );
}
