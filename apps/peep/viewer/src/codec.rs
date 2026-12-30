//! Which of Windows' optional codecs a picture is missing. WIC answers `WINCODEC_ERR_COMPONENTNOTFOUND` for a damaged
//! file as well as for a format with no codec, and a HEIC or AVIF opens through the HEIF codec alone and fails only
//! when its pixels are read, so a failure's code can't name the cause. This asks Windows what it has instead.

use std::{ffi::c_void, path::Path};
use windows::{
    Win32::{
        Graphics::Imaging::{GUID_ContainerFormatHeif, GUID_ContainerFormatWebp, IWICImagingFactory},
        Media::MediaFoundation::{
            IMFActivate, MFMediaType_Video, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
            MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
            MFVideoFormat_AV1, MFVideoFormat_HEVC,
        },
        System::Com::CoTaskMemFree,
    },
    core::{GUID, Result},
};

/// The decoders a player or WIC gets: not the ones `MFT_ENUM_FLAG_ALL` adds, which only transcode or need unlocking.
const PLAYER_DECODERS: MFT_ENUM_FLAG =
    MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);

/// Whether Windows has a decoder for the video format `subtype` (an `MFVideoFormat_*`). HEVC's and AV1's come in
/// Microsoft Store extensions that a PC may lack.
pub fn has_video_decoder(subtype: GUID) -> Result<bool> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let mut found: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: on success `found` is a CoTaskMem array of `count` activation objects, which this takes over: each is
    // released by its drop, then the array is freed. On failure it stays null.
    unsafe {
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, PLAYER_DECODERS, Some(&input), None, &mut found, &mut count)?;
        if !found.is_null() {
            std::slice::from_raw_parts_mut(found, count as usize).iter_mut().for_each(|decoder| drop(decoder.take()));
            CoTaskMemFree(Some(found.cast_const().cast::<c_void>()));
        }
    }
    Ok(count > 0)
}

/// Why a picture at `path` that failed to open or decode can't show on this PC: the Store extension it needs, by its
/// Store name, or None when Windows has what the format takes (the file itself is the problem).
pub(crate) fn missing(wic: &IWICImagingFactory, path: &Path) -> Option<&'static str> {
    missing_for(
        &crate::extension(path),
        // SAFETY: a plain WIC call; the empty decoder is dropped at once.
        |container| unsafe { wic.CreateDecoder(&container, std::ptr::null()) }.is_ok(),
        // A check that fails doesn't blame the PC.
        |video| has_video_decoder(video).unwrap_or(true),
    )
}

fn missing_for(extension: &str, has_container: impl Fn(GUID) -> bool, has_video: impl Fn(GUID) -> bool) -> Option<&'static str> {
    match extension {
        "webp" => (!has_container(GUID_ContainerFormatWebp)).then_some(NO_WEBP),
        "heic" | "heif" | "avif" if !has_container(GUID_ContainerFormatHeif) => Some(NO_HEIF),
        // HEIF holds its picture as one video frame: HEVC in a HEIC, AV1 in an AVIF.
        "heic" | "heif" => (!has_video(MFVideoFormat_HEVC)).then_some(NO_HEVC),
        "avif" => (!has_video(MFVideoFormat_AV1)).then_some(NO_AV1),
        _ => None,
    }
}

pub(crate) const NO_WEBP: &str = "Couldn't preview image: WebP Image Extension not installed";
pub(crate) const NO_HEIF: &str = "Couldn't preview image: HEIF Image Extension not installed";
pub(crate) const NO_HEVC: &str = "Couldn't preview image: HEVC Video Extensions not installed";
pub(crate) const NO_AV1: &str = "Couldn't preview image: AV1 Video Extension not installed";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_names_the_first_codec_a_format_lacks() {
        for (extension, container, video, reason) in [
            ("heic", false, false, Some(NO_HEIF)),
            ("heic", true, false, Some(NO_HEVC)),
            ("heif", true, false, Some(NO_HEVC)),
            ("avif", false, true, Some(NO_HEIF)),
            ("avif", true, false, Some(NO_AV1)),
            ("webp", false, true, Some(NO_WEBP)),
            // With every codec there, the file is damaged: the generic reason.
            ("heic", true, true, None),
            ("avif", true, true, None),
            ("webp", true, false, None),
            ("jpg", false, false, None),
        ] {
            assert_eq!(missing_for(extension, |_| container, |_| video), reason, "{extension} {container} {video}");
        }
    }

    #[test]
    fn each_format_asks_for_its_own_decoder() {
        let only = |have: GUID| move |asked: GUID| asked == have;
        assert_eq!(missing_for("heic", |_| true, only(MFVideoFormat_HEVC)), None);
        assert_eq!(missing_for("avif", |_| true, only(MFVideoFormat_HEVC)), Some(NO_AV1));
        assert_eq!(missing_for("webp", only(GUID_ContainerFormatWebp), |_| false), None);
        assert_eq!(missing_for("heic", only(GUID_ContainerFormatWebp), |_| true), Some(NO_HEIF));
    }

    #[test]
    fn windows_knows_its_own_decoders() {
        assert!(has_video_decoder(windows::Win32::Media::MediaFoundation::MFVideoFormat_H264).unwrap());
        // A made-up format, 'made' as a FOURCC.
        assert!(!has_video_decoder(GUID::from_u128(0x6d61_6465_0000_0010_8000_00aa_0038_9b71)).unwrap());
    }
}
