//! Unit tests for `app.rs`'s paste notices, and paste image limit.

use super::*;

#[test]
fn payload_failures_keep_short_reasons_without_paths_or_codes() {
    assert_eq!(PayloadFailure::MissingFiles { missing: 1, total: 1 }.notice(), "Couldn't paste. This file is missing.");
    assert_eq!(PayloadFailure::MissingFiles { missing: 2, total: 5 }.notice(), "Couldn't paste. 2 of 5 files are missing.");
    assert_eq!(PayloadFailure::LargeImage.notice(), "Couldn't paste this image. It is too large.");
}

#[test]
fn paste_decodes_a_twelve_megapixel_photo_within_the_file_limit() {
    // A common 12 MP phone photo is 4000 × 3000, or 48 MB of RGBA.
    let pixels = image::Pixels { width: 4000, height: 3000, rgba: vec![255; 4000 * 3000 * 4] };
    let png = image::encode_png(&pixels).unwrap();
    assert!(png.len() as u64 <= history_paste::MAX_PASTE_IMAGE_BYTES);
    let decoded = image::decode_png(&png).unwrap();
    assert_eq!((decoded.width, decoded.height), (pixels.width, pixels.height));
    assert_eq!(decoded.rgba, pixels.rgba);
}
