//! Reads the text in a saved image with Windows' built-in OCR, off the UI thread.

use windows::{
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform, ColorManagementMode,
        ExifOrientationMode,
    },
    Media::Ocr::OcrEngine,
    Storage::{FileAccessMode, StorageFile},
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize},
    core::{HSTRING, Result},
};

/// Crops thinner than this many pixels are enlarged to it before recognition. A heuristic, not a measurement:
/// text in a tiny crop has too few pixels per letter for the engine to separate them.
const MIN_SHORT_SIDE: u32 = 64;
/// The most a small crop is enlarged, so a one-pixel-high pick doesn't become a huge blur.
const MAX_UPSCALE: u32 = 4;

/// The size to recognize an image of `width` by `height` at: small crops enlarged (up to `MAX_UPSCALE` times) until
/// their short side reaches `MIN_SHORT_SIDE`, then everything shrunk, keeping the aspect ratio, until the long side
/// fits `max_dimension` (`OcrEngine::MaxImageDimension`, which the engine rejects images above). Sizes are at least 1.
fn recognition_size(width: u32, height: u32, max_dimension: u32) -> (u32, u32) {
    let short = width.min(height).max(1);
    let grow = if short < MIN_SHORT_SIDE { (MIN_SHORT_SIDE.div_ceil(short)).min(MAX_UPSCALE) } else { 1 };
    let (w, h) = (u64::from(width) * u64::from(grow), u64::from(height) * u64::from(grow));
    let long = w.max(h);
    let max = u64::from(max_dimension);
    if long <= max {
        return (w.max(1) as u32, h.max(1) as u32);
    }
    // Shrinking by max / long; the results are at most `max_dimension`, so they fit a u32.
    (((w * max / long).max(1)) as u32, ((h * max / long).max(1)) as u32)
}

pub fn read_text(path: &str) -> Result<String> {
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.join()?;
    let stream = file.OpenAsync(FileAccessMode::Read)?.join()?;
    let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
    let (width, height) = (decoder.PixelWidth()?, decoder.PixelHeight()?);
    let (fit_width, fit_height) = recognition_size(width, height, OcrEngine::MaxImageDimension()?);
    let transform = BitmapTransform::new()?;
    if (fit_width, fit_height) != (width, height) {
        transform.SetScaledWidth(fit_width)?;
        transform.SetScaledHeight(fit_height)?;
        transform.SetInterpolationMode(BitmapInterpolationMode::Fant)?;
    }
    let bitmap = decoder
        .GetSoftwareBitmapTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?;
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;
    let mut lines = Vec::new();
    for line in result.Lines()? {
        lines.push(line.Text()?.to_string());
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A typical `OcrEngine::MaxImageDimension`, for the pure sizing tests.
    const MAX: u32 = 2600;

    #[test]
    fn ordinary_crops_keep_their_size() {
        assert_eq!(recognition_size(800, 600, MAX), (800, 600));
        assert_eq!(recognition_size(MIN_SHORT_SIDE, 2000, MAX), (MIN_SHORT_SIDE, 2000));
    }

    #[test]
    fn thin_crops_grow_to_the_minimum_but_no_more_than_the_cap() {
        assert_eq!(recognition_size(400, 20, MAX), (400 * 4, 20 * 4));
        assert_eq!(recognition_size(30, 30, MAX), (90, 90));
        assert_eq!(recognition_size(500, 1, MAX), (500 * MAX_UPSCALE, MAX_UPSCALE));
    }

    #[test]
    fn large_images_shrink_to_fit_with_the_same_aspect_ratio() {
        assert_eq!(recognition_size(5200, 2600, MAX), (2600, 1300));
        assert_eq!(recognition_size(1000, 7800, MAX), (333, 2600));
    }

    #[test]
    fn growing_then_fitting_never_exceeds_the_limit() {
        let (w, h) = recognition_size(3000, 10, MAX);
        assert!(w <= MAX && (1..=MAX).contains(&h));
    }
}
