//! "Smaller, no loss" (design, Smaller no loss). `plan::lossless_move` picks the move for a file; this module
//! makes the candidate in a temporary file and proves it kept everything before the engine lets it replace
//! the original. Image moves live here; audio and video moves are in `media::lossless`, beside ffmpeg.
//!
//! Any failed check, and any candidate that doesn't save enough, ends as `Candidate::Unchanged` with the
//! reason: the original was never touched, so nothing was wrong with it. Only a real failure (an unreadable
//! file, a full disk, a cancel) is an error.
use crate::{
    batch::Cancellation,
    chunks,
    images::{self, ImageMemory},
    media::{self, Progress},
    plan::{self, Move, Plan},
};
use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder, ImageReader};
use std::{io::Cursor, path::Path};

/// oxipng's preset level for the PNG move (design: "oxipng, level 2").
#[cfg(feature = "presets")]
const OXIPNG_LEVEL: u8 = 2;
/// libwebp's lossless "quality" is its effort, and method 4 is its default; both from the design table
/// ("Lossless WebP (`exact`, method 4, quality 75)").
const WEBP_LOSSLESS_QUALITY: f32 = 75.0;
const WEBP_LOSSLESS_METHOD: i32 = 4;
/// A WebP file starts with "RIFF", a size, and "WEBP", then its first chunk header (type and size).
const WEBP_RIFF_HEADER_BYTES: usize = 12;
const WEBP_CHUNK_HEADER_BYTES: usize = 8;
/// VP8X payload: flags (1), reserved (3), canvas width minus one (3), height minus one (3) (WebP
/// container specification). Flags: ICC 0x20, alpha 0x10, EXIF 0x08, XMP 0x04.
const WEBP_VP8X_PAYLOAD_BYTES: usize = 10;
const WEBP_FLAG_ICC: u8 = 0x20;
const WEBP_FLAG_ALPHA: u8 = 0x10;
const WEBP_FLAG_EXIF: u8 = 0x08;
const WEBP_FLAG_XMP: u8 = 0x04;
/// A VP8L stream starts with a signature byte, then a 32-bit field: width - 1 (14 bits), height - 1 (14
/// bits), and a 1-bit "alpha is used" flag (WebP lossless bitstream specification).
const VP8L_SIGNATURE_BYTES: usize = 1;
const VP8L_DIMENSION_BITS: u32 = 14;
const VP8L_ALPHA_BIT: u32 = 2 * VP8L_DIMENSION_BITS;
/// The WebP chunks a lossless WebP may carry and Flip rewrites: any other chunk would be dropped.
const WEBP_CHUNKS_FLIP_CARRIES: [&[u8; 4]; 5] = [b"VP8X", b"VP8L", b"ICCP", b"EXIF", b"XMP "];

/// What a candidate came to.
pub(crate) enum Candidate {
    /// The candidate in the temporary file passed every check and saves enough.
    Ready,
    /// Keep the original; the text is the reason.
    Unchanged(String),
}

/// A reason to keep the original, carried as an error through the move functions to `run`.
#[derive(Debug)]
pub(crate) struct Keep(pub String);
impl std::fmt::Display for Keep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Keep {}

/// Ends a move with "keep the original" because of `reason`.
pub(crate) fn keep<T>(reason: impl Into<String>) -> Result<T> {
    Err(Keep(reason.into()).into())
}
/// Turns a codec or parser error into a reason to keep the original, saying what was being done.
pub(crate) fn keep_because<E: std::fmt::Display>(doing: &str) -> impl FnOnce(E) -> anyhow::Error {
    move |error| Keep(format!("{doing}: {error}")).into()
}

/// Makes the candidate for `mv` into `temp` and checks it. `Err` is a real failure, `Unchanged` is a result.
pub(crate) fn run(
    plan: &Plan,
    mv: Move,
    temp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancellation: &Cancellation,
) -> Result<Candidate> {
    let made = match mv {
        Move::NoMove(reason) => return Ok(Candidate::Unchanged(reason.into())),
        Move::PngToWebp => png_to_webp(plan, temp),
        Move::PngOptimize { reductions } => png_optimize(plan, temp, reductions),
        Move::JpegTranscode => jpeg_transcode(plan, temp),
        Move::WebpRecompress => webp_recompress(plan, temp),
        Move::WavToFlac | Move::FlacRecompress => {
            media::lossless::audio(plan, temp, progress, cancellation)
        }
        Move::Remux => media::lossless::remux(plan, temp, progress, cancellation),
    };
    if let Err(error) = made {
        return match error.downcast::<Keep>() {
            Ok(Keep(reason)) => Ok(Candidate::Unchanged(reason)),
            Err(error) => Err(error),
        };
    }
    cancellation.check()?;
    let original = std::fs::metadata(&plan.input)?.len();
    let candidate = std::fs::metadata(temp)?.len();
    if plan::lossless_saving_enough(original, candidate) {
        Ok(Candidate::Ready)
    } else {
        Ok(Candidate::Unchanged(format!(
            "the best candidate is {candidate} bytes against {original}, not enough smaller"
        )))
    }
}

/// A decoded image kept as comparable samples: RGBA at 8 or 16 bits per channel, whichever the source has.
#[derive(PartialEq, Eq)]
struct Samples {
    width: u32,
    height: u32,
    data: SampleData,
}
#[derive(PartialEq, Eq)]
enum SampleData {
    Eight(Vec<u8>),
    Sixteen(Vec<u16>),
}
fn is_sixteen_bit(image: &DynamicImage) -> bool {
    matches!(
        image,
        DynamicImage::ImageLuma16(_)
            | DynamicImage::ImageLumaA16(_)
            | DynamicImage::ImageRgb16(_)
            | DynamicImage::ImageRgba16(_)
    )
}
fn samples(image: DynamicImage, sixteen: bool) -> Samples {
    let (width, height) = (image.width(), image.height());
    let data = if sixteen {
        SampleData::Sixteen(image.into_rgba16().into_raw())
    } else {
        SampleData::Eight(image.into_rgba8().into_raw())
    };
    Samples {
        width,
        height,
        data,
    }
}

/// An image as Flip's decoders read it, with orientation not applied ("no loss" never bakes rotation in).
struct Decoded {
    image: DynamicImage,
    icc: Option<Vec<u8>>,
}
fn decode(bytes: &[u8]) -> Result<Decoded> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()?;
    anyhow::ensure!(
        decoder.total_bytes() <= images::MAX_DECODED_BYTES,
        "image exceeds 400 MB decoded limit"
    );
    let icc = decoder.icc_profile()?;
    Ok(Decoded {
        image: DynamicImage::from_decoder(decoder)?,
        icc,
    })
}

/// The memory a job on this image reserves, as every image conversion does, after the usual size limits.
fn reserve(bytes: &[u8]) -> Result<ImageMemory> {
    let (width, height) = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_dimensions()
        .map_err(keep_because("couldn't read the image size"))?;
    images::check_dimensions(width, height).map_err(keep_because("image too large"))?;
    Ok(ImageMemory::reserve(images::estimated_peak(
        width,
        height,
        bytes.len() as u64,
    )))
}

fn write_candidate(temp: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(temp, bytes).context("writing the candidate")
}

/// Decodes the source and the candidate file at `temp` and compares every sample, alpha and hidden RGB
/// included. Returns the decoded source and candidate (for the caller's metadata checks).
fn check_samples(source: &[u8], temp: &Path) -> Result<(Decoded, Decoded)> {
    let before = decode(source).map_err(keep_because("couldn't decode the original"))?;
    let sixteen = is_sixteen_bit(&before.image);
    let candidate_bytes = images::read_encoded(temp)?;
    let after = decode(&candidate_bytes).map_err(keep_because("the candidate doesn't decode"))?;
    let (original, rebuilt) = (
        samples(before.image.clone(), sixteen),
        samples(after.image.clone(), sixteen),
    );
    if original != rebuilt {
        return keep("the decoded pixels differ after recompression");
    }
    Ok((before, after))
}

fn png_layout(bytes: &[u8]) -> Result<chunks::PngLayout> {
    chunks::png_chunks(&mut Cursor::new(bytes))
        .map_err(keep_because("couldn't read the PNG's chunks"))
}

/// Without the `presets` feature there is no oxipng, so the move isn't made.
#[cfg(not(feature = "presets"))]
fn png_optimize(_: &Plan, _: &Path, _: bool) -> Result<()> {
    keep("this build has no PNG optimizer")
}

#[cfg(feature = "presets")]
fn png_optimize(plan: &Plan, temp: &Path, reductions: bool) -> Result<()> {
    let bytes = images::read_encoded(&plan.input)?;
    let source = png_layout(&bytes)?;
    let _memory = reserve(&bytes)?;
    let mut options = oxipng::Options::from_preset(OXIPNG_LEVEL);
    // Every chunk stays (oxipng keeps all but iDOT and a C2PA caBX, which `lossless_move` already refused);
    // alpha optimization is off so the RGB under transparent pixels survives.
    options.strip = oxipng::StripChunks::None;
    options.optimize_alpha = false;
    if !reductions {
        options.bit_depth_reduction = false;
        options.color_type_reduction = false;
        options.palette_reduction = false;
        options.grayscale_reduction = false;
    }
    let optimized = oxipng::optimize_from_memory(&bytes, &options)
        .map_err(keep_because("oxipng couldn't recompress the PNG"))?;
    write_candidate(temp, &optimized)?;
    let candidate = png_layout(&optimized)?;
    let lost = chunks::png_lost_chunks(&source, &candidate);
    if !lost.is_empty() {
        return keep(format!(
            "the candidate lost PNG chunks: {}",
            lost.join(", ")
        ));
    }
    check_samples(&bytes, temp)?;
    Ok(())
}

/// libwebp's lossless encode of `image` as a simple (VP8L only) WebP file, RGB under transparent pixels kept.
fn encode_lossless_webp(image: &DynamicImage) -> Result<Vec<u8>> {
    let (width, height) = (image.width(), image.height());
    let (rgb, rgba);
    let encoder = if image.color().has_alpha() {
        rgba = image.to_rgba8();
        webp::Encoder::from_rgba(&rgba, width, height)
    } else {
        rgb = image.to_rgb8();
        webp::Encoder::from_rgb(&rgb, width, height)
    };
    let mut config =
        webp::WebPConfig::new().map_err(|_| anyhow::anyhow!("WebP encoder configuration"))?;
    config.lossless = 1;
    config.exact = 1;
    config.method = WEBP_LOSSLESS_METHOD;
    config.quality = WEBP_LOSSLESS_QUALITY;
    let encoded = encoder
        .encode_advanced(&config)
        .map_err(|error| Keep(format!("WebP encoding: {error:?}")))?;
    Ok(encoded.to_vec())
}

fn webp_chunk(out: &mut Vec<u8>, kind: &[u8; 4], payload: &[u8]) {
    out.extend(kind);
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
}

/// Wraps libwebp's simple WebP in a VP8X file carrying `icc`, `exif`, and `xmp` verbatim, in the order the
/// container specification gives (ICCP, image, EXIF, XMP). Without metadata the simple file is returned.
fn webp_with_metadata(
    simple: Vec<u8>,
    icc: Option<&[u8]>,
    exif: Option<&[u8]>,
    xmp: Option<&[u8]>,
) -> Result<Vec<u8>> {
    if icc.is_none() && exif.is_none() && xmp.is_none() {
        return Ok(simple);
    }
    let chunk = simple
        .get(WEBP_RIFF_HEADER_BYTES..WEBP_RIFF_HEADER_BYTES + WEBP_CHUNK_HEADER_BYTES)
        .context("short WebP")?;
    anyhow::ensure!(
        &chunk[..4] == b"VP8L",
        "libwebp's lossless output isn't plain VP8L"
    );
    let length = u32::from_le_bytes(chunk[4..].try_into()?) as usize;
    let start = WEBP_RIFF_HEADER_BYTES + WEBP_CHUNK_HEADER_BYTES;
    let image = simple
        .get(start..start + length)
        .context("short VP8L chunk")?;
    let dimensions = u32::from_le_bytes(
        image
            .get(VP8L_SIGNATURE_BYTES..VP8L_SIGNATURE_BYTES + 4)
            .context("short VP8L header")?
            .try_into()?,
    );
    let dimension_mask = (1u32 << VP8L_DIMENSION_BITS) - 1;
    let width_minus_one = dimensions & dimension_mask;
    let height_minus_one = (dimensions >> VP8L_DIMENSION_BITS) & dimension_mask;
    let mut flags = 0;
    if icc.is_some() {
        flags |= WEBP_FLAG_ICC;
    }
    if dimensions >> VP8L_ALPHA_BIT & 1 == 1 {
        flags |= WEBP_FLAG_ALPHA;
    }
    if exif.is_some() {
        flags |= WEBP_FLAG_EXIF;
    }
    if xmp.is_some() {
        flags |= WEBP_FLAG_XMP;
    }
    let mut vp8x = [0u8; WEBP_VP8X_PAYLOAD_BYTES];
    vp8x[0] = flags;
    vp8x[4..7].copy_from_slice(&width_minus_one.to_le_bytes()[..3]);
    vp8x[7..10].copy_from_slice(&height_minus_one.to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    webp_chunk(&mut body, b"VP8X", &vp8x);
    if let Some(icc) = icc {
        webp_chunk(&mut body, b"ICCP", icc);
    }
    webp_chunk(&mut body, b"VP8L", image);
    if let Some(exif) = exif {
        webp_chunk(&mut body, b"EXIF", exif);
    }
    if let Some(xmp) = xmp {
        webp_chunk(&mut body, b"XMP ", xmp);
    }
    let mut file = b"RIFF".to_vec();
    file.extend((body.len() as u32).to_le_bytes());
    file.extend(body);
    Ok(file)
}

/// The EXIF chunk of the WebP at `bytes`, read with the pure-Rust decoder.
fn webp_exif(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut decoder = image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))?;
    Ok(decoder.exif_metadata()?)
}

fn png_to_webp(plan: &Plan, temp: &Path) -> Result<()> {
    let bytes = images::read_encoded(&plan.input)?;
    let layout = png_layout(&bytes)?;
    let _memory = reserve(&bytes)?;
    let source = decode(&bytes).map_err(keep_because("couldn't decode the original"))?;
    let exif = layout
        .chunks
        .iter()
        .find(|chunk| &chunk.kind == b"eXIf")
        .map(|chunk| chunk.data.as_slice());
    let simple = encode_lossless_webp(&source.image)?;
    let file = webp_with_metadata(simple, source.icc.as_deref(), exif, None)?;
    write_candidate(temp, &file)?;
    let (_, candidate) = check_samples(&bytes, temp)?;
    if candidate.icc != source.icc {
        return keep("the ICC profile differs after recompression");
    }
    let candidate_exif =
        webp_exif(&file).map_err(keep_because("couldn't read the candidate's EXIF"))?;
    if candidate_exif.as_deref() != exif {
        return keep("the EXIF block differs after recompression");
    }
    Ok(())
}

fn webp_recompress(plan: &Plan, temp: &Path) -> Result<()> {
    let bytes = images::read_encoded(&plan.input)?;
    let found = chunks::riff_chunks(&mut Cursor::new(&bytes), b"WEBP")
        .map_err(keep_because("couldn't read the WebP's chunks"))?;
    if let Some(other) = found
        .iter()
        .find(|chunk| !WEBP_CHUNKS_FLIP_CARRIES.contains(&&chunk.kind))
    {
        return keep(format!(
            "the WebP carries a {} chunk Flip can't rewrite",
            String::from_utf8_lossy(&other.kind)
        ));
    }
    // A metadata chunk too large to read can't be copied, so it can't be proved copied.
    let metadata = |kind: &[u8; 4]| -> Result<Option<&[u8]>> {
        match found.iter().find(|chunk| &chunk.kind == kind) {
            Some(chunk) if chunk.data.len() != chunk.length as usize => {
                keep("a metadata chunk is too large to copy")
            }
            Some(chunk) => Ok(Some(chunk.data.as_slice())),
            None => Ok(None),
        }
    };
    let (icc, exif, xmp) = (metadata(b"ICCP")?, metadata(b"EXIF")?, metadata(b"XMP ")?);
    let _memory = reserve(&bytes)?;
    let source = decode(&bytes).map_err(keep_because("couldn't decode the original"))?;
    let simple = encode_lossless_webp(&source.image)?;
    let file = webp_with_metadata(simple, icc, exif, xmp)?;
    write_candidate(temp, &file)?;
    check_samples(&bytes, temp)?;
    let written = chunks::riff_chunks(&mut Cursor::new(&file), b"WEBP")
        .map_err(keep_because("couldn't read the candidate's chunks"))?;
    for kind in [b"ICCP", b"EXIF", b"XMP "] {
        let get = |chunks: &[chunks::RiffChunk]| {
            chunks
                .iter()
                .find(|chunk| &chunk.kind == kind)
                .map(|chunk| chunk.data.clone())
        };
        if get(&found) != get(&written) {
            return keep(format!(
                "the {} chunk differs after recompression",
                String::from_utf8_lossy(kind)
            ));
        }
    }
    Ok(())
}

/// The metadata segments (APPn, COM) before the first scan, in order. The MPF index is left out: its
/// offsets change with the primary image, and `mpf::verify` proves it instead.
#[cfg(feature = "presets")]
fn jpeg_metadata(bytes: &[u8]) -> Result<Vec<chunks::JpegSegment>> {
    let mut segments = chunks::jpeg_segments(&mut Cursor::new(bytes))
        .map_err(keep_because("couldn't read the JPEG's segments"))?;
    segments
        .retain(|segment| chunks::jpeg_is_metadata(segment) && !chunks::jpeg_is_mpf_index(segment));
    Ok(segments)
}

/// Without the `presets` feature there is no mozjpeg, so the move isn't made.
#[cfg(not(feature = "presets"))]
fn jpeg_transcode(_: &Plan, _: &Path) -> Result<()> {
    keep("this build has no JPEG optimizer")
}

#[cfg(feature = "presets")]
fn jpeg_transcode(plan: &Plan, temp: &Path) -> Result<()> {
    let bytes = images::read_encoded(&plan.input)?;
    // Ultra HDR photos and MPO files hold more than one image. The primary is recompressed; the others
    // are carried byte for byte behind a rewritten MPF index. Bytes no index accounts for can't be
    // carried, so they keep the original.
    let structure = chunks::jpeg_structure(&mut Cursor::new(&bytes))
        .map_err(keep_because("couldn't read the JPEG's structure"))?;
    let primary_len = usize::try_from(structure.primary_len)?;
    let layout = crate::mpf::inspect(&bytes, primary_len)
        .map_err(keep_because("can't carry the JPEG's other images"))?;
    crate::mpf::check_xmp_lengths(&bytes[..primary_len], &layout)
        .map_err(keep_because("can't carry the JPEG's other images"))?;
    let mut memory = None;
    let encoded_primary = crate::mozjpeg::transcode(&bytes[..primary_len], |width, height| {
        images::check_dimensions(width, height)?;
        memory = Some(ImageMemory::reserve(images::estimated_peak(
            width,
            height,
            bytes.len() as u64,
        )));
        Ok(())
    })
    .map_err(keep_because("mozjpeg couldn't recompress the JPEG"))?;
    let _memory = memory;
    let encoded = crate::mpf::assemble(&bytes, &layout, encoded_primary)
        .map_err(keep_because("couldn't carry the JPEG's other images"))?;
    write_candidate(temp, &encoded)?;
    let candidate = chunks::jpeg_structure(&mut Cursor::new(&encoded))
        .map_err(keep_because("couldn't read the candidate's structure"))?;
    crate::mpf::verify(
        &bytes,
        &layout,
        &encoded,
        usize::try_from(candidate.primary_len)?,
    )
    .map_err(keep_because("the candidate's images"))?;
    if jpeg_metadata(&bytes)? != jpeg_metadata(&encoded)? {
        return keep("the candidate's marker segments differ from the original's");
    }
    check_samples(&bytes, temp)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Format, Preset};
    use image::{
        ImageEncoder,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };

    const WIDTH: u32 = 160;
    const HEIGHT: u32 = 120;

    fn gradient() -> image::RgbaImage {
        image::RgbaImage::from_fn(WIDTH, HEIGHT, |x, y| {
            image::Rgba([
                x as u8,
                y as u8,
                ((x + y) / 2) as u8,
                if x < 20 { 0 } else { 255 },
            ])
        })
    }
    /// A PNG with no compression or filtering, optionally with an ICC profile and EXIF.
    fn loose_png(image: &image::RgbaImage, icc: Option<Vec<u8>>, exif: Option<Vec<u8>>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = PngEncoder::new_with_quality(
            Cursor::new(&mut out),
            CompressionType::Fast,
            FilterType::NoFilter,
        );
        if let Some(icc) = icc {
            encoder.set_icc_profile(icc).unwrap();
        }
        if let Some(exif) = exif {
            encoder.set_exif_metadata(exif).unwrap();
        }
        encoder
            .write_image(
                image.as_raw(),
                WIDTH,
                HEIGHT,
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        out
    }
    fn plan_for(path: &Path, target: Format) -> Plan {
        plan::plan(path, target, Preset::Lossless).unwrap()
    }
    fn no_progress(_: Progress) {}

    #[test]
    fn a_single_changed_pixel_fails_the_sample_compare() {
        let dir = tempfile::tempdir().unwrap();
        let original = gradient();
        let mut corrupted = original.clone();
        corrupted.get_pixel_mut(70, 50).0[2] ^= 1;
        let bytes = loose_png(&original, None, None);
        let same = dir.path().join("same.png");
        let off_by_one = dir.path().join("off.png");
        std::fs::write(&same, &bytes).unwrap();
        std::fs::write(&off_by_one, loose_png(&corrupted, None, None)).unwrap();
        assert!(check_samples(&bytes, &same).is_ok());
        let error = check_samples(&bytes, &off_by_one).err().unwrap();
        assert!(error.downcast_ref::<Keep>().is_some(), "{error:#}");
    }

    #[test]
    fn hidden_rgb_under_transparent_pixels_is_part_of_the_compare() {
        let dir = tempfile::tempdir().unwrap();
        let original = gradient();
        let mut cleaned = original.clone();
        for pixel in cleaned.pixels_mut().filter(|p| p.0[3] == 0) {
            pixel.0[..3].fill(0);
        }
        let bytes = loose_png(&original, None, None);
        let other = dir.path().join("cleaned.png");
        std::fs::write(&other, loose_png(&cleaned, None, None)).unwrap();
        assert!(check_samples(&bytes, &other).is_err());
    }

    #[test]
    fn png_to_webp_carries_the_icc_profile_and_exif_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
        let exif = b"II*\0\x08\0\0\0\0\0\0\0\0\0\0\0 camera notes".to_vec();
        let input = dir.path().join("tagged.png");
        std::fs::write(
            &input,
            loose_png(&gradient(), Some(icc.clone()), Some(exif.clone())),
        )
        .unwrap();
        let temp = dir.path().join("candidate.webp");
        png_to_webp(&plan_for(&input, Format::Webp), &temp).unwrap();
        let bytes = std::fs::read(&temp).unwrap();
        let found = chunks::riff_chunks(&mut Cursor::new(&bytes), b"WEBP").unwrap();
        let get = |kind: &[u8; 4]| {
            found
                .iter()
                .find(|c| &c.kind == kind)
                .map(|c| c.data.clone())
        };
        assert_eq!(get(b"ICCP"), Some(icc));
        assert_eq!(get(b"EXIF"), Some(exif));
        // The container says it has them, and that the image has alpha.
        let flags = get(b"VP8X").unwrap()[0];
        assert_eq!(flags, WEBP_FLAG_ICC | WEBP_FLAG_ALPHA | WEBP_FLAG_EXIF);
    }

    /// A lossless WebP made as wastefully as libwebp allows (method 0), with the given metadata.
    fn loose_webp(
        icc: Option<&[u8]>,
        exif: Option<&[u8]>,
        xmp: Option<&[u8]>,
        extra: Option<(&[u8; 4], &[u8])>,
    ) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(gradient());
        let rgba = image.to_rgba8();
        let mut config = webp::WebPConfig::new().unwrap();
        config.lossless = 1;
        config.exact = 1;
        config.method = 0;
        config.quality = 0.0;
        let simple = webp::Encoder::from_rgba(&rgba, WIDTH, HEIGHT)
            .encode_advanced(&config)
            .unwrap()
            .to_vec();
        let mut file = webp_with_metadata(simple, icc, exif, xmp).unwrap();
        if let Some((kind, payload)) = extra {
            webp_chunk(&mut file, kind, payload);
            let size = (file.len() - 8) as u32;
            file[4..8].copy_from_slice(&size.to_le_bytes());
        }
        file
    }

    #[test]
    fn lossless_webp_recompress_keeps_icc_exif_and_xmp_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let (icc, exif, xmp) = (
            &[7u8; 100][..],
            &b"II*\0 exif bytes"[..],
            &b"<x:xmpmeta/>"[..],
        );
        let source = loose_webp(Some(icc), Some(exif), Some(xmp), None);
        let input = dir.path().join("loose.webp");
        std::fs::write(&input, &source).unwrap();
        let temp = dir.path().join("candidate.webp");
        webp_recompress(&plan_for(&input, Format::Webp), &temp).unwrap();
        let read = |bytes: &[u8]| chunks::riff_chunks(&mut Cursor::new(bytes), b"WEBP").unwrap();
        let (before, after) = (read(&source), read(&std::fs::read(&temp).unwrap()));
        for kind in [b"ICCP", b"EXIF", b"XMP ", b"VP8X"] {
            let get = |all: &[chunks::RiffChunk]| {
                all.iter().find(|c| &c.kind == kind).map(|c| c.data.clone())
            };
            assert_eq!(
                get(&before),
                get(&after),
                "{}",
                String::from_utf8_lossy(kind)
            );
            assert!(get(&after).is_some());
        }
        assert!(std::fs::metadata(&temp).unwrap().len() < source.len() as u64);
    }

    #[test]
    fn a_webp_with_a_chunk_flip_cannot_rewrite_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("signed.webp");
        std::fs::write(
            &input,
            loose_webp(None, None, None, Some((b"C2PA", b"manifest"))),
        )
        .unwrap();
        let error = webp_recompress(&plan_for(&input, Format::Webp), &dir.path().join("x.webp"))
            .unwrap_err();
        assert!(error.to_string().contains("C2PA"), "{error:#}");
        assert!(error.downcast_ref::<Keep>().is_some());
    }

    #[test]
    fn run_turns_a_failed_check_into_unchanged_and_a_real_error_into_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A file named .png that is not a PNG: the chunk reader refuses it, which is a reason, not a failure.
        let input = dir.path().join("fake.png");
        std::fs::write(&input, b"\x89PNG\r\n\x1a\nnot really").unwrap();
        let temp = dir.path().join("candidate.png");
        std::fs::write(&temp, b"").unwrap();
        let cancellation = Cancellation::default();
        let found = run(
            &plan_for(&input, Format::Png),
            Move::PngOptimize { reductions: true },
            &temp,
            &no_progress,
            &cancellation,
        )
        .unwrap();
        assert!(matches!(found, Candidate::Unchanged(_)));
        // A missing input is a real error.
        let gone = dir.path().join("gone.png");
        std::fs::copy(&input, &gone).unwrap();
        let plan = plan_for(&gone, Format::Png);
        std::fs::remove_file(&gone).unwrap();
        assert!(
            run(
                &plan,
                Move::PngOptimize { reductions: true },
                &temp,
                &no_progress,
                &cancellation
            )
            .is_err()
        );
    }
}
