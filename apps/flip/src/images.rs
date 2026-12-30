use crate::{
    chunks, heif,
    jpeg_quality::{self, Subsampling},
    metadata,
    plan::{self, Format, ImagePreset, Plan},
};
use anyhow::{Context, Result, bail, ensure};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader, codecs::png::PngEncoder};
use img_parts::{ImageEXIF, ImageICC};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    path::Path,
};

// Existing per-decode limit; two workers previously allowed 800 MB of pixels alone.
pub(crate) const MAX_DECODED_BYTES: u64 = 400_000_000;
// image::Rgba8 stores red, green, blue, and alpha as one byte each.
const RGBA_BYTES_PER_PIXEL: u64 = 4;
const RGB_CHANNELS: usize = 3;
const ALPHA_CHANNEL: usize = RGB_CHANNELS;
// Round 8-bit alpha compositing to nearest, rather than truncating it.
const CHANNEL_MAX: u32 = u8::MAX as u32;
const COMPOSITE_ROUNDING: u32 = CHANNEL_MAX / 2;
// 100 megapixels keeps a full RGBA decode within the existing 400 MB limit.
const MAX_IMAGE_PIXELS: u64 = MAX_DECODED_BYTES / RGBA_BYTES_PER_PIXEL;
// Match the shared engine's two conversion workers while accounting for codec copies.
const MAX_SIMULTANEOUS_IMAGE_JOBS: u64 = 2;
pub(crate) const IMAGE_MEMORY_BUDGET: u64 = MAX_SIMULTANEOUS_IMAGE_JOBS * MAX_DECODED_BYTES;
// Estimate simultaneous buffers: high-bit-depth/orientation (16), RGBA and typed
// encoder input (8), validation (8), and codec working space (16) bytes per pixel.
// Native codec memory is an estimate, not a hard allocator limit.
const PEAK_BYTES_PER_PIXEL: u64 = 48;
const ENCODED_COPIES: u64 = 3; // input, encoded output, and metadata/container copy.
const WEBP_ENCODER_METHOD: i32 = 2;
const GIF_ENCODER_SPEED: i32 = 10;
// CIPA EXIF header prefix and RIFF/WebP four-byte chunk identifiers.
const EXIF_PREFIX_LENGTH: usize = b"Exif\0\0".len();
const WEBP_CHUNK_TYPE_BYTES: usize = b"VP8L".len();
// Preserve Flip's small prefix sniff for a WebP lossless chunk.
const WEBP_LOSSLESS_PROBE_BYTES: usize = 64;
static IMAGE_MEMORY: (std::sync::Mutex<u64>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

pub(crate) fn estimated_peak(width: u32, height: u32, encoded: u64) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(PEAK_BYTES_PER_PIXEL)
        .saturating_add(encoded.saturating_mul(ENCODED_COPIES))
}
/// A job's share of the image memory budget, held while it runs.
pub(crate) struct ImageMemory(u64);
impl ImageMemory {
    pub(crate) fn reserve(peak: u64) -> Self {
        // Preserve support for a single large image, but let it run alone.
        let charge = peak.min(IMAGE_MEMORY_BUDGET);
        let (used, ready) = &IMAGE_MEMORY;
        let mut used = used.lock().unwrap_or_else(|e| e.into_inner());
        while *used > IMAGE_MEMORY_BUDGET - charge {
            used = ready.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += charge;
        Self(charge)
    }
}
impl Drop for ImageMemory {
    fn drop(&mut self) {
        let (used, ready) = &IMAGE_MEMORY;
        *used.lock().unwrap_or_else(|e| e.into_inner()) -= self.0;
        ready.notify_all();
    }
}

pub(crate) fn check_dimensions(width: u32, height: u32) -> Result<()> {
    ensure!(width > 0 && height > 0, "invalid image dimensions");
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_IMAGE_PIXELS,
        "image exceeds 100 megapixel decode limit"
    );
    Ok(())
}

pub(crate) fn read_encoded(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_DECODED_BYTES,
        "encoded image exceeds 400 MB limit"
    );
    let mut bytes = Vec::new();
    file.take(MAX_DECODED_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_DECODED_BYTES,
        "encoded image exceeds 400 MB limit"
    );
    Ok(bytes)
}

pub(crate) struct Decoded {
    pub(crate) pixels: DynamicImage,
    pub(crate) exif: Option<Vec<u8>>,
    pub(crate) icc: Option<Vec<u8>>,
    /// A WebP whose image chunk is VP8L (lossless). False for every other source.
    pub(crate) lossless: bool,
}
pub(crate) fn decode(path: &Path, source: &str) -> Result<Decoded> {
    decode_admitted(path, source, |_, _| Ok(()))
}
/// Decodes `path`, calling `admit` with the dimensions before pixels are allocated so the caller can
/// reserve memory or refuse. Orientation is applied; EXIF keeps its `Exif\0\0` prefix when the
/// container had one.
pub(crate) fn decode_admitted(
    path: &Path,
    source: &str,
    admit: impl FnOnce(u32, u32) -> Result<()>,
) -> Result<Decoded> {
    if matches!(source, "avif" | "heic") {
        let h = heif::decode_admitted(path, admit)?;
        return Ok(Decoded {
            pixels: h.pixels,
            exif: h.exif,
            icc: h.icc,
            lossless: false,
        });
    }
    if matches!(source, "tif" | "tiff") {
        crate::tiff::require_single_page(path)?;
    }
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut decoder = reader.into_decoder()?;
    let exif = decoder.exif_metadata()?;
    let icc = decoder.icc_profile()?;
    let orientation = decoder.orientation()?;
    ensure!(
        decoder.total_bytes() <= MAX_DECODED_BYTES,
        "image exceeds 400 MB decoded limit"
    );
    let (width, height) = decoder.dimensions();
    check_dimensions(width, height)?;
    admit(width, height)?;
    if source == "png" {
        let png = image::codecs::png::PngDecoder::new(BufReader::new(File::open(path)?))?;
        ensure!(
            !png.is_apng()?,
            "animated PNG needs animation-preserving conversion"
        );
    }
    // Check animation through the format-specific decoder, before a static decode.
    if source == "gif" {
        use image::AnimationDecoder;
        let mut frames =
            image::codecs::gif::GifDecoder::new(BufReader::new(File::open(path)?))?.into_frames();
        frames.next().transpose()?.context("empty GIF")?;
        ensure!(
            frames.next().transpose()?.is_none(),
            "animated GIF needs animation-preserving conversion"
        );
    }
    if source == "webp" {
        ensure!(
            !image::codecs::webp::WebPDecoder::new(BufReader::new(File::open(path)?))?
                .has_animation(),
            "animated WebP needs animation-preserving conversion"
        );
    }
    let mut pixels = DynamicImage::from_decoder(decoder)?;
    pixels.apply_orientation(orientation);
    let lossless = if source == "webp" {
        let mut bytes = [0u8; WEBP_LOSSLESS_PROBE_BYTES];
        let n = File::open(path)?.read(&mut bytes)?;
        bytes[..n]
            .windows(WEBP_CHUNK_TYPE_BYTES)
            .any(|x| x == b"VP8L")
    } else {
        false
    };
    Ok(Decoded {
        pixels,
        exif,
        icc,
        lossless,
    })
}
pub fn convert(plan: &Plan, output: &Path) -> Result<()> {
    let encoded = std::fs::metadata(&plan.input)?.len();
    let mut memory = None;
    let mut decoded = decode_admitted(&plan.input, &plan.detection.source, |width, height| {
        memory = Some(ImageMemory::reserve(estimated_peak(width, height, encoded)));
        Ok(())
    })?;
    if let Some(exif) = &mut decoded.exif
        && exif.starts_with(b"Exif\0\0")
    {
        exif.drain(..EXIF_PREFIX_LENGTH);
    }
    let source = if decoded.lossless {
        "webp-lossless"
    } else {
        &plan.detection.source
    };
    // A JPEG's own quality and subsampling, which a plain conversion matches. Unreadable headers mean
    // no estimate (the fixed values), not a failure: the decode above already read the file.
    let jpeg = (plan.detection.source == "jpg")
        .then(|| chunks::jpeg_segments(&mut BufReader::new(File::open(&plan.input).ok()?)).ok())
        .flatten()
        .and_then(|headers| jpeg_quality::read(&headers));
    let preset = plan::image_preset(
        plan::is_graphics(source, &decoded.pixels),
        plan.preset,
        jpeg.as_ref(),
    );
    if let Some(exif) = &mut decoded.exif {
        metadata::normalize(exif, preset.drop_gps)?;
    }
    if let Some(max) = preset.max_side
        && decoded.pixels.width().max(decoded.pixels.height()) > max
    {
        decoded.pixels = decoded
            .pixels
            .resize(max, max, image::imageops::FilterType::Lanczos3);
    }
    let width = decoded.pixels.width();
    let height = decoded.pixels.height();
    let mut out = BufWriter::new(File::create(output)?);
    encode_pixels(
        &mut out,
        plan.target,
        &decoded,
        &EncodeOptions::plain(&preset),
    )?;
    out.flush()?;
    out.get_ref().sync_all()?;
    validate_output(output, plan.target, &decoded, width, height)
}

/// The encoder settings one conversion uses; the presets choose them (`plan::image_preset`, and the
/// quality search in `smallest`).
pub(crate) struct EncodeOptions {
    pub(crate) jpeg_quality: u8,
    pub(crate) jpeg_subsampling: Subsampling,
    /// Progressive scans with optimized Huffman tables: smaller, and what "Smallest" writes.
    pub(crate) jpeg_progressive: bool,
    pub(crate) webp_quality: f32,
    pub(crate) webp_lossless: bool,
    pub(crate) avif_quality: u8,
    pub(crate) avif_subsampling: Subsampling,
}
impl EncodeOptions {
    /// A plain conversion's (and the sharing preset's) settings: baseline JPEG, as the preset says.
    pub(crate) fn plain(preset: &ImagePreset) -> Self {
        Self {
            jpeg_quality: preset.jpeg_quality,
            jpeg_subsampling: preset.jpeg_subsampling,
            jpeg_progressive: false,
            webp_quality: preset.webp_quality,
            webp_lossless: preset.webp_lossless,
            avif_quality: preset.avif_quality,
            avif_subsampling: preset.avif_subsampling,
        }
    }
}

/// Encodes `pixels`, with no metadata, as `target` at `quality` on that format's own scale, with the
/// encoder settings a plain conversion uses; `subsampling` applies to JPEG and AVIF (lossy WebP is
/// always 4:2:0). For the calibration and measurement example, `examples/jpeg-match.rs`.
pub fn encode_photo(
    pixels: &DynamicImage,
    target: Format,
    quality: u8,
    subsampling: Subsampling,
) -> Result<Vec<u8>> {
    let decoded = Decoded {
        pixels: pixels.clone(),
        exif: None,
        icc: None,
        lossless: false,
    };
    let options = EncodeOptions {
        jpeg_quality: quality,
        jpeg_subsampling: subsampling,
        jpeg_progressive: false,
        webp_quality: f32::from(quality),
        webp_lossless: false,
        avif_quality: quality,
        avif_subsampling: subsampling,
    };
    let mut bytes = Vec::new();
    encode_pixels(&mut bytes, target, &decoded, &options)?;
    Ok(bytes)
}

/// `jpeg-encoder`'s name for a subsampling.
fn sampling_factor(subsampling: Subsampling) -> jpeg_encoder::SamplingFactor {
    match subsampling {
        Subsampling::S444 => jpeg_encoder::SamplingFactor::R_4_4_4,
        Subsampling::S422 => jpeg_encoder::SamplingFactor::R_4_2_2,
        Subsampling::S420 => jpeg_encoder::SamplingFactor::R_4_2_0,
        Subsampling::S440 => jpeg_encoder::SamplingFactor::R_4_4_0,
    }
}

/// Encodes `decoded` as `target` into `out`, with its EXIF and ICC attached. Shared by every image
/// conversion so there is one encoder path per format.
pub(crate) fn encode_pixels(
    out: &mut impl Write,
    target: Format,
    decoded: &Decoded,
    options: &EncodeOptions,
) -> Result<()> {
    let width = decoded.pixels.width();
    let height = decoded.pixels.height();
    match target {
        Format::Jpg => {
            ensure!(
                width <= u16::MAX as u32 && height <= u16::MAX as u32,
                "JPEG dimensions exceed 65535"
            );
            // JPEG has no alpha: composite transparent pixels onto white explicitly.
            let rgba = decoded.pixels.to_rgba8();
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * RGB_CHANNELS);
            for p in rgba.pixels() {
                for c in &p.0[..RGB_CHANNELS] {
                    let alpha = u32::from(p[ALPHA_CHANNEL]);
                    rgb.push(
                        ((u32::from(*c) * alpha
                            + CHANNEL_MAX * (CHANNEL_MAX - alpha)
                            + COMPOSITE_ROUNDING)
                            / CHANNEL_MAX) as u8,
                    );
                }
            }
            let mut encoder = jpeg_encoder::Encoder::new(out, options.jpeg_quality);
            encoder.set_sampling_factor(sampling_factor(options.jpeg_subsampling));
            if options.jpeg_progressive {
                encoder.set_progressive(true);
                encoder.set_optimized_huffman_tables(true);
            }
            if let Some(icc) = &decoded.icc {
                encoder.add_icc_profile(icc)?;
            }
            if let Some(exif) = &decoded.exif {
                encoder.add_exif_metadata(exif)?;
            }
            encoder.encode(
                &rgb,
                width as u16,
                height as u16,
                jpeg_encoder::ColorType::Rgb,
            )?;
        }
        Format::Png => {
            let rgba = decoded.pixels.to_rgba8();
            let mut encoder = PngEncoder::new(out);
            if let Some(icc) = &decoded.icc {
                encoder.set_icc_profile(icc.clone())?;
            }
            if let Some(exif) = &decoded.exif {
                encoder.set_exif_metadata(exif.clone())?;
            }
            encoder.write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)?;
        }
        Format::Webp => {
            // Skip the 4-byte-per-pixel copy when the source has no alpha channel.
            // Skip the copy when the source already has the layout libwebp takes.
            let (rgb, rgba);
            let encoder = if decoded.pixels.color().has_alpha() {
                rgba = decoded.pixels.to_rgba8();
                webp::Encoder::from_rgba(&rgba, width, height)
            } else if let Some(source) = decoded.pixels.as_rgb8() {
                webp::Encoder::from_rgb(source, width, height)
            } else {
                rgb = decoded.pixels.to_rgb8();
                webp::Encoder::from_rgb(&rgb, width, height)
            };
            let mut config = webp::WebPConfig::new()
                .map_err(|_| anyhow::anyhow!("WebP encoder configuration"))?;
            config.lossless = i32::from(options.webp_lossless);
            config.alpha_compression = i32::from(!options.webp_lossless);
            config.quality = options.webp_quality;
            if !options.webp_lossless {
                // libwebp's default method 4 turns on rate-distortion mode search,
                // which takes 5x longer at quality 95 for the same size and score.
                config.method = WEBP_ENCODER_METHOD;
            }
            let bytes = encoder
                .encode_advanced(&config)
                .map_err(|e| anyhow::anyhow!("WebP encoding: {e:?}"))?;
            let mut image = img_parts::webp::WebP::from_bytes(bytes.to_vec().into())?;
            image.set_icc_profile(decoded.icc.clone().map(Into::into));
            image.set_exif(decoded.exif.clone().map(Into::into));
            image.encoder().write_to(out)?;
        }
        Format::Avif => {
            let bytes = heif::encode_avif(
                &decoded.pixels,
                i32::from(options.avif_quality),
                options.avif_subsampling,
                decoded.exif.as_deref(),
                decoded.icc.as_deref(),
            )?;
            out.write_all(&bytes)?;
        }
        Format::Gif => {
            ensure!(
                decoded.exif.is_none() && decoded.icc.is_none(),
                "GIF cannot preserve EXIF/ICC; original left intact"
            );
            let mut encoder =
                image::codecs::gif::GifEncoder::new_with_speed(out, GIF_ENCODER_SPEED);
            encoder.encode_frame(image::Frame::new(decoded.pixels.to_rgba8()))?;
        }
        _ => bail!("unsupported image target"),
    }
    Ok(())
}

/// Reads `output` back and checks that its EXIF, ICC, and dimensions are what was encoded.
pub(crate) fn validate_output(
    output: &Path,
    target: Format,
    expected: &Decoded,
    width: u32,
    height: u32,
) -> Result<()> {
    let (out_exif, out_icc, out_width, out_height) = if target == Format::Webp {
        read_back_webp(output)?
    } else {
        let result = decode(output, target.extension())?;
        (
            result.exif,
            result.icc,
            result.pixels.width(),
            result.pixels.height(),
        )
    };
    ensure!(
        out_exif == expected.exif,
        "EXIF validation failed; original left intact"
    );
    ensure!(
        out_icc == expected.icc,
        "ICC validation failed; original left intact"
    );
    ensure!(
        out_width == width && out_height == height,
        "output dimensions changed"
    );
    Ok(())
}
type ReadBack = (Option<Vec<u8>>, Option<Vec<u8>>, u32, u32);
/// Reads WebP metadata with the pure-Rust parser and checks the pixel data with
/// libwebp, which decodes a 40 MP lossy file about three times faster.
fn read_back_webp(path: &Path) -> Result<ReadBack> {
    let bytes = read_encoded(path)?;
    let mut decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&bytes))?;
    let exif = decoder.exif_metadata()?;
    let icc = decoder.icc_profile()?;
    let image = webp::Decoder::new(&bytes)
        .decode()
        .context("WebP output failed to decode")?;
    Ok((exif, icc, image.width(), image.height()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, plan::Preset, undo::StoreOptions};
    #[test]
    fn dimensions_and_peak_estimate_are_checked_without_allocating_pixels() {
        assert!(check_dimensions(0, 1).is_err());
        assert!(check_dimensions(10_000, 10_000).is_ok());
        assert!(check_dimensions(10_001, 10_000).is_err());
        assert!(check_dimensions(u32::MAX, u32::MAX).is_err());
        assert_eq!(
            estimated_peak(100, 200, 10),
            20_000 * PEAK_BYTES_PER_PIXEL + 30
        );
        assert!(estimated_peak(10_000, 10_000, 0) > IMAGE_MEMORY_BUDGET);
        assert_eq!(estimated_peak(u32::MAX, u32::MAX, u64::MAX), u64::MAX);
        let rgba = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            64,
            64,
            image::Rgba([20, 30, 40, 100]),
        ));
        assert_eq!(
            plan::is_graphics("png", &rgba),
            plan::is_graphics("png", &rgba.to_rgb8())
        );
        assert!(!plan::is_graphics("jpg", &rgba));
    }

    /// A 4:2:0 JPEG at 75 converts to a 4:2:0 JPEG at 75, and to WebP and AVIF below the fixed settings'
    /// size (`plan::jpeg_match`); the same pixels as a PNG keep the fixed settings.
    #[test]
    fn a_jpeg_source_is_matched_by_a_plain_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let pixels = image::RgbImage::from_fn(96, 64, |x, y| {
            image::Rgb([
                ((x * 5) ^ (y * 3)) as u8,
                (x * 2 + y) as u8,
                ((y * 7) ^ x) as u8,
            ])
        });
        let input = dir.path().join("web.jpg");
        let mut jpeg = jpeg_encoder::Encoder::new_file(&input, 75).unwrap();
        jpeg.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
        jpeg.encode(pixels.as_raw(), 96, 64, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let engine = Engine {
            store: StoreOptions {
                root: Some(dir.path().join("undo")),
                ..Default::default()
            },
        };
        let source = std::fs::read(&input).unwrap();
        let headers =
            |bytes: &[u8]| chunks::jpeg_segments(&mut std::io::Cursor::new(bytes)).unwrap();
        for target in [Format::Jpg, Format::Webp, Format::Avif] {
            if target == Format::Avif && !heif::avif_tests_available() {
                continue;
            }
            std::fs::write(&input, &source).unwrap();
            let decoded = decode(&input, "jpg").unwrap();
            let output = engine
                .convert(&input, target, Preset::Normal, &|_| {})
                .unwrap()
                .result
                .output;
            let bytes = std::fs::read(&output).unwrap();
            if target == Format::Jpg {
                let matched = jpeg_quality::read(&headers(&bytes)).unwrap();
                assert_eq!(
                    (matched.quality, matched.subsampling),
                    (75, Subsampling::S420)
                );
            } else {
                let fixed = plan::image_preset(false, Preset::Normal, None);
                let mut fixed_bytes = Vec::new();
                encode_pixels(
                    &mut fixed_bytes,
                    target,
                    &decoded,
                    &EncodeOptions::plain(&fixed),
                )
                .unwrap();
                assert!(bytes.len() < fixed_bytes.len(), "{target:?}");
            }
            std::fs::remove_file(&output).unwrap();
        }
    }

    #[test]
    fn large_image_reservation_waits_for_other_jobs_and_releases_on_drop() {
        let small = ImageMemory::reserve(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _large = ImageMemory::reserve(IMAGE_MEMORY_BUDGET + 1);
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(30))
                .is_err()
        );
        drop(small);
        rx.recv_timeout(crate::UNHURRIED).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn metadata_orientation_gps_and_actual_jpeg_sampling() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("metadata.png");
        let mut exif = vec![0u8; 84];
        exif[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        exif[8..10].copy_from_slice(&2u16.to_le_bytes());
        exif[10..22].copy_from_slice(&[0x12, 1, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0]);
        exif[22..34].copy_from_slice(&[0x25, 0x88, 4, 0, 1, 0, 0, 0, 40, 0, 0, 0]);
        exif[40..42].copy_from_slice(&1u16.to_le_bytes());
        exif[42..54].copy_from_slice(&[2, 0, 5, 0, 3, 0, 0, 0, 60, 0, 0, 0]);
        exif[60..84].fill(77);
        let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
        let mut png = PngEncoder::new(File::create(&input).unwrap());
        png.set_exif_metadata(exif.clone()).unwrap();
        png.set_icc_profile(icc.clone()).unwrap();
        png.write_image(&[90; 8 * 4 * 3], 8, 4, image::ExtendedColorType::Rgb8)
            .unwrap();
        let original = std::fs::read(&input).unwrap();
        let engine = Engine {
            store: StoreOptions {
                root: Some(dir.path().join("undo")),
                ..Default::default()
            },
        };
        for target in [Format::Webp, Format::Png, Format::Avif, Format::Jpg] {
            if target == Format::Avif && !heif::avif_tests_available() {
                continue;
            }
            let normal = engine
                .convert(&input, target, Preset::Normal, &|_| {})
                .unwrap()
                .result
                .output;
            let decoded = decode(&normal, target.extension()).unwrap();
            assert_eq!((decoded.pixels.width(), decoded.pixels.height()), (4, 8));
            assert_eq!(decoded.icc.as_deref(), Some(icc.as_slice()));
            let exif = decoded
                .exif
                .unwrap_or_else(|| panic!("EXIF missing after {target:?}"));
            assert_eq!(&exif[60..84], &[77; 24]);
            engine.undo(&normal).unwrap();
            assert_eq!(std::fs::read(&input).unwrap(), original);
        }
        let small = engine
            .convert(&input, Format::Jpg, Preset::Smaller, &|_| {})
            .unwrap()
            .result
            .output;
        let decoded = decode(&small, "jpg").unwrap();
        assert!(decoded.exif.unwrap()[40..84].iter().all(|b| *b == 0));
        let bytes = std::fs::read(&small).unwrap();
        let sof = bytes.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
        assert_eq!(
            [bytes[sof + 11], bytes[sof + 14], bytes[sof + 17]],
            [0x11; 3]
        );
        engine.undo(&small).unwrap();
        let large = dir.path().join("large.png");
        image::RgbImage::new(3000, 600).save(&large).unwrap();
        let small = engine
            .convert(&large, Format::Png, Preset::Smaller, &|_| {})
            .unwrap()
            .result
            .output;
        let decoded = image::open(&small).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2560, 512));
        engine.undo(&small).unwrap();
    }
}
