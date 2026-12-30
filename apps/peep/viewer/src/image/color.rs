//! Color management: a picture's embedded ICC profile turned into sRGB, which the screen path assumes.

use windows::{
    Win32::Graphics::Imaging::{
        GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameDecode, IWICBitmapSource, IWICColorContext, IWICImagingFactory,
        WICColorContextProfile,
    },
    core::Interface,
};

/// EXIF color space value 1 is sRGB (`InitializeFromExifColorSpace`, WIC docs).
const EXIF_COLOR_SPACE_SRGB: u32 = 1;
/// How much of an ICC profile is searched for the name "sRGB": the description tag sits in the first few
/// hundred bytes of the profile's tag table and data. A chosen bound.
const ICC_NAME_SCAN_BYTES: usize = 4096;
const SRGB_NAME: &[u8] = b"sRGB";
const SRGB_NAME_UTF16BE: &[u8] = b"\0s\0R\0G\0B";
/// Profiles larger than this (a press CMYK profile can reach several MB) aren't read, and the image stays
/// uncorrected. A chosen bound.
const ICC_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Turns pixels in the image's own embedded color profile (Display P3, Adobe RGB, a CMYK press profile) into
/// sRGB, which is what the screen path assumes. An image with no profile, or an sRGB one, comes back as it was,
/// and so does one WIC can't transform: a wrong color beats no preview. This reads the profile each time; a
/// viewer that builds several bitmaps of one frame reads it once with `color_profile` and uses `apply_profile`.
pub(crate) fn to_srgb(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode, source: IWICBitmapSource) -> IWICBitmapSource {
    apply_profile(wic, color_profile(wic, frame).as_ref(), source)
}

/// The frame's embedded color profile, or None when it has none, is sRGB, or can't be read.
pub(crate) fn color_profile(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode) -> Option<IWICColorContext> {
    // SAFETY: plain WIC calls on valid objects; each out-parameter is a local that outlives its call.
    unsafe {
        let mut contexts = [Some(wic.CreateColorContext().ok()?)];
        let mut actual = 0;
        frame.GetColorContexts(&mut contexts, &mut actual).ok()?;
        let profile = contexts[0].take().filter(|_| actual > 0)?;
        if profile.GetType().ok()? != WICColorContextProfile || is_srgb_profile(&profile)? {
            return None;
        }
        Some(profile)
    }
}

/// `source` converted from `profile` to sRGB, or unchanged when there is no profile or WIC can't convert.
pub(crate) fn apply_profile(
    wic: &IWICImagingFactory,
    profile: Option<&IWICColorContext>,
    source: IWICBitmapSource,
) -> IWICBitmapSource {
    let Some(profile) = profile else { return source };
    srgb_transform(wic, profile, &source).unwrap_or(source)
}

fn srgb_transform(wic: &IWICImagingFactory, profile: &IWICColorContext, source: &IWICBitmapSource) -> Option<IWICBitmapSource> {
    // SAFETY: plain WIC calls on valid objects.
    unsafe {
        let srgb = wic.CreateColorContext().ok()?;
        srgb.InitializeFromExifColorSpace(EXIF_COLOR_SPACE_SRGB).ok()?;
        let transform = wic.CreateColorTransformer().ok()?;
        transform.Initialize(source, profile, &srgb, &GUID_WICPixelFormat32bppBGRA).ok()?;
        transform.cast().ok()
    }
}

/// Whether an ICC profile is the standard sRGB one, by its description: the profile's text names it ("sRGB
/// IEC61966-2.1" and its variants), and nothing else shipped in images does.
fn is_srgb_profile(context: &IWICColorContext) -> Option<bool> {
    let mut size = 0;
    // SAFETY: an empty buffer asks only for the profile's size, written to the local `size`. WIC reports the
    // size and then says the buffer was too small, so the result is read through `size`, not the status.
    let _too_small = unsafe { context.GetProfileBytes(&mut [], &mut size) };
    if size == 0 || size as usize > ICC_MAX_BYTES {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    // SAFETY: `bytes` is valid for the length the call is given; `size` is a local.
    unsafe { context.GetProfileBytes(&mut bytes, &mut size).ok()? };
    Some(names_srgb(&bytes))
}

/// True if the start of an ICC profile names sRGB: as ASCII (version 2 profiles' `desc` tag) or as UTF-16
/// big-endian text (version 4 profiles' `mluc` tag).
pub(super) fn names_srgb(profile: &[u8]) -> bool {
    let scanned = &profile[..profile.len().min(ICC_NAME_SCAN_BYTES)];
    scanned.windows(SRGB_NAME.len()).any(|window| window == SRGB_NAME)
        || scanned.windows(SRGB_NAME_UTF16BE.len()).any(|window| window == SRGB_NAME_UTF16BE)
}
