//! Rotate: a quarter turn saved without loss. A JPEG turns through its EXIF orientation tag, so its picture data
//! is untouched (every viewer that reads the tag, including Windows', shows it turned). PNG, BMP, TIFF, and WebP
//! are decoded, turned pixel for pixel, and written back in their own format with lossless encoding. The save goes
//! through the undo journal like a conversion (`Engine::rotate`), so Flip's Undo takes it back.
use crate::{images, metadata};
use anyhow::{Context, Result, ensure};
use img_parts::{ImageEXIF, jpeg::Jpeg};
use std::path::Path;

/// A quarter turn in either direction, or two combined quarter turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    Clockwise,
    CounterClockwise,
    /// Two queued quarter turns, encoded and journaled as one save.
    Half,
}

/// The file extensions (lowercase) `Engine::rotate` takes: the formats that turn without loss. GIF stays out
/// (it may animate), as do SVG, HEIC, and AVIF.
pub const EXTENSIONS: [&str; 7] = ["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp"];
const JPEG_EXTENSIONS: [&str; 2] = ["jpg", "jpeg"];
/// EXIF orientation 1: the picture is stored the way it is shown.
const ORIENTATION_UPRIGHT: u16 = 1;
const ORIENTATION_COUNT: usize = 8;
/// What each EXIF orientation (1 to 8, indexed from 1) becomes after the shown picture turns a quarter turn
/// clockwise. 1, 6, 3, and 8 are the plain rotations (0, 90, 180, and 270 degrees clockwise to show); 2, 7, 4, and
/// 5 are the same four after a horizontal mirror (EXIF 2.32, table 7).
const TURNED_CLOCKWISE: [u16; ORIENTATION_COUNT + 1] = [0, 6, 7, 8, 5, 2, 3, 4, 1];

/// The extension of `path`, lowercased, if it has one.
fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|x| x.to_str())
        .map(str::to_ascii_lowercase)
}

/// Whether `path` is a file `Engine::rotate` takes, by its extension alone.
pub fn supports(path: &Path) -> bool {
    extension(path).is_some_and(|ext| EXTENSIONS.contains(&ext.as_str()))
}

/// The EXIF orientation after the picture shown with `orientation` turns a quarter turn. An orientation outside 1
/// to 8 counts as upright.
pub fn turned(orientation: u16, turn: Turn) -> u16 {
    let current = if (1..=ORIENTATION_COUNT as u16).contains(&orientation) {
        orientation
    } else {
        ORIENTATION_UPRIGHT
    };
    match turn {
        Turn::Clockwise => TURNED_CLOCKWISE[current as usize],
        Turn::Half => TURNED_CLOCKWISE[TURNED_CLOCKWISE[current as usize] as usize],
        Turn::CounterClockwise => TURNED_CLOCKWISE
            .iter()
            .position(|&after| after == current)
            .map_or(ORIENTATION_UPRIGHT, |before| before as u16),
    }
}

/// Writes `input` turned by `turn` to `output`, a new file beside it (`Engine::rotate` publishes it).
pub(crate) fn write_rotated(input: &Path, output: &Path, turn: Turn) -> Result<()> {
    let ext = extension(input).context("file has no extension")?;
    ensure!(
        EXTENSIONS.contains(&ext.as_str()),
        "{ext} files can't be rotated without loss"
    );
    if JPEG_EXTENSIONS.contains(&ext.as_str()) {
        let turned = rotate_jpeg(std::fs::read(input)?, turn)?;
        std::fs::write(output, turned)?;
        return Ok(());
    }
    let (width, height) = rotate_pixels(input, output, &ext, turn)?;
    let written = image::image_dimensions(output).context("reading the rotated file back")?;
    ensure!(
        written
            == if turn == Turn::Half {
                (width, height)
            } else {
                (height, width)
            },
        "rotated file has the wrong size"
    );
    Ok(())
}

/// Whether a JPEG segment is an EXIF block: APP1 starting "Exif\0\0".
fn is_exif(segment: &img_parts::jpeg::JpegSegment) -> bool {
    segment.marker() == img_parts::jpeg::markers::APP1
        && segment.contents().starts_with(metadata::EXIF_PREFIX)
}

/// A JPEG turned through its orientation tag: the segments stay as they were but APP1, which gets the new tag
/// (added to a file that had none). `img_parts` hands out and takes the block without its "Exif\0\0" prefix.
///
/// `set_exif` drops every EXIF segment and silently writes nothing when the new block won't fit in one segment, so
/// a file with several EXIF segments is refused (only the first would survive), and the write is read back: a
/// block that grew past the segment limit fails here instead of saving a file with no EXIF and no turn.
fn rotate_jpeg(bytes: Vec<u8>, turn: Turn) -> Result<Vec<u8>> {
    let mut jpeg = Jpeg::from_bytes(bytes.into()).context("reading JPEG segments")?;
    let blocks = jpeg.segments().iter().filter(|s| is_exif(s)).count();
    ensure!(
        blocks <= 1,
        "the JPEG has {blocks} EXIF blocks; turning it would keep only the first"
    );
    let mut exif = match jpeg.exif() {
        Some(exif) => {
            let mut exif = exif.to_vec();
            let current = metadata::orientation(&exif)?.unwrap_or(ORIENTATION_UPRIGHT);
            metadata::set_orientation(&mut exif, turned(current, turn))?;
            exif
        }
        None => metadata::exif_with_orientation(turned(ORIENTATION_UPRIGHT, turn)),
    };
    if exif.starts_with(metadata::EXIF_PREFIX) {
        exif.drain(..metadata::EXIF_PREFIX.len());
    }
    let exif = img_parts::Bytes::from(exif);
    jpeg.set_exif(Some(exif.clone()));
    ensure!(
        jpeg.exif().as_ref() == Some(&exif),
        "the EXIF block has no room for the orientation tag"
    );
    Ok(jpeg.encoder().bytes().to_vec())
}

/// Decodes `input` (upright, whatever its own orientation tag says), turns it, and saves it as `ext` with the
/// format's lossless encoding. The source's size, for the caller's check of the result.
fn rotate_pixels(input: &Path, output: &Path, ext: &str, turn: Turn) -> Result<(u32, u32)> {
    let encoded = std::fs::metadata(input)?.len();
    let mut memory = None;
    let decoded = images::decode_admitted(input, ext, |width, height| {
        memory = Some(images::ImageMemory::reserve(images::estimated_peak(
            width, height, encoded,
        )));
        Ok(())
    })?;
    let (width, height) = (decoded.pixels.width(), decoded.pixels.height());
    let turned = match turn {
        Turn::Clockwise => decoded.pixels.rotate90(),
        Turn::Half => decoded.pixels.rotate180(),
        Turn::CounterClockwise => decoded.pixels.rotate270(),
    };
    drop(decoded.pixels);
    match ext {
        "png" => {
            use image::ImageEncoder;
            let file = std::io::BufWriter::new(std::fs::File::create(output)?);
            let mut encoder = image::codecs::png::PngEncoder::new(file);
            if let Some(icc) = decoded.icc {
                encoder
                    .set_icc_profile(icc)
                    .map_err(|e| anyhow::anyhow!("PNG ICC profile: {e}"))?;
            }
            encoder.write_image(
                turned.as_bytes(),
                turned.width(),
                turned.height(),
                turned.color().into(),
            )?;
        }
        "bmp" => turned.save_with_format(output, image::ImageFormat::Bmp)?,
        "tif" | "tiff" => turned.save_with_format(output, image::ImageFormat::Tiff)?,
        // The image crate's WebP encoder writes lossless only.
        "webp" => turned.save_with_format(output, image::ImageFormat::WebP)?,
        other => anyhow::bail!("{other} files can't be rotated without loss"),
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_clockwise_turns_come_back_and_counter_clockwise_undoes_one() {
        for start in 1..=8u16 {
            let mut o = start;
            for _ in 0..4 {
                o = turned(o, Turn::Clockwise);
            }
            assert_eq!(o, start, "four turns from {start}");
            assert_eq!(
                turned(turned(start, Turn::Clockwise), Turn::CounterClockwise),
                start
            );
        }
        assert_eq!(turned(1, Turn::Clockwise), 6);
        assert_eq!(turned(6, Turn::Clockwise), 3);
        assert_eq!(turned(3, Turn::Clockwise), 8);
        assert_eq!(turned(8, Turn::Clockwise), 1);
        assert_eq!(turned(0, Turn::Clockwise), 6);
        assert_eq!(turned(1, Turn::CounterClockwise), 8);
    }

    fn sample_jpeg(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("photo.jpg");
        image::RgbImage::from_fn(12, 8, |x, y| image::Rgb([x as u8 * 20, y as u8 * 30, 90]))
            .save(&path)
            .unwrap();
        path
    }

    #[test]
    fn a_jpeg_turns_through_its_orientation_tag_and_keeps_its_picture_data() {
        let dir = tempfile::tempdir().unwrap();
        let input = sample_jpeg(dir.path());
        let output = dir.path().join("turned.jpg");
        write_rotated(&input, &output, Turn::Clockwise).unwrap();
        let before = Jpeg::from_bytes(std::fs::read(&input).unwrap().into()).unwrap();
        let after = Jpeg::from_bytes(std::fs::read(&output).unwrap().into()).unwrap();
        assert!(before.exif().is_none());
        assert_eq!(
            metadata::orientation(&after.exif().unwrap()).unwrap(),
            Some(6)
        );
        // One "Exif\0\0" prefix, then the TIFF header: what every other reader expects.
        let app1 = after
            .segments()
            .iter()
            .find(|s| s.marker() == img_parts::jpeg::markers::APP1)
            .unwrap()
            .contents()
            .to_vec();
        assert!(
            app1.starts_with(b"Exif\0\0II*\0"),
            "APP1 starts {:?}",
            &app1[..12]
        );
        let mut decoder = image::ImageReader::open(&output)
            .unwrap()
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap();
        assert_eq!(
            image::ImageDecoder::orientation(&mut decoder).unwrap(),
            image::metadata::Orientation::Rotate90
        );
        let scan = |jpeg: &Jpeg| -> Vec<Vec<u8>> {
            jpeg.segments()
                .iter()
                .filter(|s| s.marker() != img_parts::jpeg::markers::APP1)
                .map(|s| s.contents().to_vec())
                .collect()
        };
        assert_eq!(scan(&before), scan(&after));
        // A second turn on the output finds the tag and advances it.
        let twice = dir.path().join("twice.jpg");
        write_rotated(&output, &twice, Turn::Clockwise).unwrap();
        let twice = Jpeg::from_bytes(std::fs::read(&twice).unwrap().into()).unwrap();
        assert_eq!(
            metadata::orientation(&twice.exif().unwrap()).unwrap(),
            Some(3)
        );
    }

    /// `sample_jpeg` with `blocks` as its EXIF segments (each given without the "Exif\0\0" prefix).
    fn jpeg_with_exif(dir: &Path, blocks: &[Vec<u8>]) -> std::path::PathBuf {
        use img_parts::jpeg::{JpegSegment, markers::APP1};
        let path = sample_jpeg(dir);
        let mut jpeg = Jpeg::from_bytes(std::fs::read(&path).unwrap().into()).unwrap();
        for (at, block) in blocks.iter().enumerate() {
            let contents = [metadata::EXIF_PREFIX, block].concat();
            jpeg.segments_mut().insert(
                at + 1,
                JpegSegment::new_with_contents(APP1, contents.into()),
            );
        }
        std::fs::write(&path, jpeg.encoder().bytes()).unwrap();
        path
    }

    /// A little-endian TIFF header with an empty first directory and no orientation tag, padded to `len` bytes.
    fn tiff_without_orientation(len: usize) -> Vec<u8> {
        let mut tiff = b"II*\0".to_vec();
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.resize(len, 0);
        tiff
    }

    #[test]
    fn a_full_exif_block_or_several_fail_and_leave_nothing_written() {
        // One APP1 segment holds at most 65,535 bytes: its 2-byte length, the "Exif\0\0" prefix, and the block.
        const SEGMENT_MAX: usize = 65_535;
        let block_max = SEGMENT_MAX - 2 - metadata::EXIF_PREFIX.len();
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("turned.jpg");
        // Adding the tag copies the directory with one more entry, which no longer fits.
        let full = jpeg_with_exif(dir.path(), &[tiff_without_orientation(block_max - 4)]);
        let error = write_rotated(&full, &output, Turn::Clockwise).unwrap_err();
        assert!(format!("{error:#}").contains("no room"), "{error:#}");
        assert!(!output.exists());
        let small = tiff_without_orientation(64);
        let two = jpeg_with_exif(dir.path(), &[small.clone(), small.clone()]);
        let error = write_rotated(&two, &output, Turn::Clockwise).unwrap_err();
        assert!(format!("{error:#}").contains("2 EXIF blocks"), "{error:#}");
        assert!(!output.exists());
        // The same block, alone and small, turns.
        let one = jpeg_with_exif(dir.path(), &[small]);
        write_rotated(&one, &output, Turn::Clockwise).unwrap();
        let after = Jpeg::from_bytes(std::fs::read(&output).unwrap().into()).unwrap();
        assert_eq!(
            metadata::orientation(&after.exif().unwrap()).unwrap(),
            Some(6)
        );
    }

    #[test]
    fn a_png_turns_pixel_for_pixel() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("grid.png");
        // 3 wide, 2 tall; each pixel's red channel is its index.
        image::RgbImage::from_fn(3, 2, |x, y| image::Rgb([(y * 3 + x) as u8, 0, 0]))
            .save(&input)
            .unwrap();
        let output = dir.path().join("turned.png");
        write_rotated(&input, &output, Turn::Clockwise).unwrap();
        let turned = image::open(&output).unwrap().to_rgb8();
        assert_eq!((turned.width(), turned.height()), (2, 3));
        // Clockwise: the old bottom-left (index 3) becomes the top-left.
        let reds: Vec<u8> = turned.pixels().map(|p| p[0]).collect();
        assert_eq!(reds, vec![3, 0, 4, 1, 5, 2]);
        let back = dir.path().join("back.png");
        write_rotated(&output, &back, Turn::CounterClockwise).unwrap();
        assert_eq!(
            image::open(&back).unwrap().to_rgb8().as_raw(),
            image::open(&input).unwrap().to_rgb8().as_raw()
        );
    }

    #[test]
    fn the_engine_rotates_in_place_and_undo_restores_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let input = sample_jpeg(dir.path());
        let original = std::fs::read(&input).unwrap();
        let engine = crate::Engine {
            store: crate::undo::StoreOptions {
                root: Some(dir.path().join("undo")),
                ..Default::default()
            },
        };
        // The journal publishes under the file's canonical (`\\?\`) path.
        let result = engine.rotate(&input, Turn::Clockwise).unwrap();
        assert_eq!(result.output.file_name(), input.file_name());
        assert!(
            result
                .output
                .parent()
                .unwrap()
                .ends_with(dir.path().file_name().unwrap())
        );
        let turned = Jpeg::from_bytes(std::fs::read(&input).unwrap().into()).unwrap();
        assert_eq!(
            metadata::orientation(&turned.exif().unwrap()).unwrap(),
            Some(6)
        );
        assert!(engine.can_undo(&input).unwrap());
        assert_eq!(engine.undo(&input).unwrap().file_name(), input.file_name());
        assert_eq!(std::fs::read(&input).unwrap(), original);
    }

    #[test]
    fn queued_saves_undo_one_save_at_a_time_to_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let input = sample_jpeg(dir.path());
        let original = std::fs::read(&input).unwrap();
        let engine = crate::Engine {
            store: crate::undo::StoreOptions {
                root: Some(dir.path().join("undo")),
                ..Default::default()
            },
        };
        engine.rotate(&input, Turn::Clockwise).unwrap();
        let first = std::fs::read(&input).unwrap();
        engine.rotate(&input, Turn::Half).unwrap();
        let jpeg = Jpeg::from_bytes(std::fs::read(&input).unwrap().into()).unwrap();
        assert_eq!(
            metadata::orientation(&jpeg.exif().unwrap()).unwrap(),
            Some(8)
        );
        engine.undo(&input).unwrap();
        assert_eq!(std::fs::read(&input).unwrap(), first);
        assert!(engine.can_undo(&input).unwrap());
        engine.undo(&input).unwrap();
        assert_eq!(std::fs::read(&input).unwrap(), original);
        assert!(!engine.can_undo(&input).unwrap());
    }

    #[test]
    fn a_half_turn_keeps_png_dimensions_and_turns_every_pixel() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("grid.png");
        image::RgbImage::from_fn(3, 2, |x, y| image::Rgb([(y * 3 + x) as u8, 0, 0]))
            .save(&input)
            .unwrap();
        let output = dir.path().join("turned.png");
        write_rotated(&input, &output, Turn::Half).unwrap();
        let pixels = image::open(output).unwrap().to_rgb8();
        assert_eq!(pixels.dimensions(), (3, 2));
        assert_eq!(
            pixels.pixels().map(|p| p[0]).collect::<Vec<_>>(),
            vec![5, 4, 3, 2, 1, 0]
        );
        // Every EXIF orientation, including mirrored ones, composes exactly like two quarter turns.
        for orientation in 1..=8 {
            assert_eq!(
                turned(turned(orientation, Turn::Clockwise), Turn::Clockwise),
                turned(orientation, Turn::Half)
            );
        }
    }

    #[test]
    fn a_tiff_with_more_than_one_page_is_refused_and_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("scan.tif");
        let page = image::DynamicImage::new_rgb8(4, 2);
        crate::tiff::write_two_pages(&input, &page);
        let before = std::fs::read(&input).unwrap();
        let error =
            write_rotated(&input, &dir.path().join("out.tif"), Turn::Clockwise).unwrap_err();
        assert_eq!(error.to_string(), crate::tiff::MULTIPLE_PAGES);
        assert_eq!(std::fs::read(&input).unwrap(), before);
        page.save(&input).unwrap();
        write_rotated(&input, &dir.path().join("out.tif"), Turn::Clockwise).unwrap();
    }

    #[test]
    fn unsupported_files_are_refused_by_extension() {
        assert!(supports(Path::new("a.JPG")));
        assert!(supports(Path::new("b.webp")));
        assert!(!supports(Path::new("c.gif")));
        assert!(!supports(Path::new("d.heic")));
        assert!(!supports(Path::new("noext")));
    }
}
