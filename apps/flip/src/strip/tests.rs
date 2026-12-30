use super::*;
use crate::metadata::{
    self,
    camera::{chain_tests, tests::sample_exif},
};
use image::ImageEncoder;

const ORIENTATION_ROTATED: u16 = 6;
const XMP_PACKET: &str =
    "<x:xmpmeta><rdf:Description exif:GPSLatitude=\"38,25.1N\" tiff:Make=\"Acme\"/></x:xmpmeta>";
const GAIN_MAP_XMP: &str =
    "<x:xmpmeta><rdf:Description hdrgm:Version=\"1.0\" hdrgm:GainMapMax=\"3\"/></x:xmpmeta>";
const ICC_PAYLOAD: &[u8] = b"ICC_PROFILE\0\x01\x01profile-bytes";
const SIZE: u32 = 8;

fn pixels() -> Vec<u8> {
    (0..SIZE * SIZE * 3).map(|i| (i * 7 % 251) as u8).collect()
}

fn encoded_jpeg() -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut out)
        .write_image(&pixels(), SIZE, SIZE, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn encoded_png() -> Vec<u8> {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&pixels(), SIZE, SIZE, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

/// Camera, lens, and location strings the fixtures carry; none may survive anywhere in an output file.
const LEFTOVER_STRINGS: [&[u8]; 6] = [
    b"Acme",
    b"Model X",
    b"Lens 50",
    b"Google",
    b"Pixel 9",
    b"GPSLatitude",
];

fn assert_no_leftover_strings(bytes: &[u8]) {
    for word in LEFTOVER_STRINGS {
        assert!(
            !bytes.windows(word.len()).any(|w| w == word),
            "{} is still in the file",
            String::from_utf8_lossy(word)
        );
    }
}

fn exif_with_orientation_6() -> Vec<u8> {
    let exif = sample_exif();
    assert_eq!(
        metadata::orientation(&exif).unwrap(),
        Some(ORIENTATION_ROTATED)
    );
    exif
}

fn jpeg_segment(marker: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![JPEG_PREFIX, marker];
    out.extend(
        u16::try_from(payload.len() + JPEG_LENGTH_BYTES)
            .unwrap()
            .to_be_bytes(),
    );
    out.extend(payload);
    out
}

fn with_jpeg_segments(jpeg: &[u8], segments: &[Vec<u8>]) -> Vec<u8> {
    let mut out = JPEG_SOI.to_vec();
    for segment in segments {
        out.extend(segment);
    }
    out.extend(&jpeg[JPEG_SOI.len()..]);
    out
}

/// The segments before the scan as (marker, payload), and the bytes from the scan on.
fn split_jpeg(bytes: &[u8]) -> (Vec<(u8, Vec<u8>)>, Vec<u8>) {
    let mut at = JPEG_SOI.len();
    let mut segments = Vec::new();
    while bytes[at + 1] != JPEG_SOS {
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        segments.push((bytes[at + 1], bytes[at + 4..at + 2 + length].to_vec()));
        at += 2 + length;
    }
    (segments, bytes[at..].to_vec())
}

fn photo_jpeg() -> Vec<u8> {
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(exif_with_orientation_6());
    let mut xmp = XMP_LABELS[0].to_vec();
    xmp.extend(XMP_PACKET.as_bytes());
    with_jpeg_segments(
        &encoded_jpeg(),
        &[
            jpeg_segment(JPEG_APP1, &exif),
            jpeg_segment(JPEG_APP1, &xmp),
            jpeg_segment(0xe2, ICC_PAYLOAD),
        ],
    )
}

fn exif_of(segments: &[(u8, Vec<u8>)]) -> Vec<u8> {
    segments
        .iter()
        .find(|(marker, payload)| {
            *marker == JPEG_APP1 && payload.starts_with(metadata::EXIF_PREFIX)
        })
        .map(|(_, payload)| payload.clone())
        .unwrap()
}

#[test]
fn a_jpeg_loses_location_camera_and_xmp_and_keeps_orientation_profile_and_picture() {
    let before = photo_jpeg();
    let after = strip_bytes(&before)
        .unwrap()
        .expect("there was something to remove");
    let (old_segments, old_scan) = split_jpeg(&before);
    let (new_segments, new_scan) = split_jpeg(&after);
    assert_eq!(old_scan, new_scan, "entropy-coded data is byte-identical");
    // No XMP segment is left, and the profile segment is byte-identical.
    assert!(
        !new_segments
            .iter()
            .any(|(_, p)| XMP_LABELS.iter().any(|l| p.starts_with(l)))
    );
    let icc = |segments: &[(u8, Vec<u8>)]| segments.iter().find(|(m, _)| *m == 0xe2).cloned();
    assert_eq!(icc(&old_segments), icc(&new_segments));
    assert!(icc(&new_segments).is_some());
    // The picture's other segments (tables, frame header) are untouched.
    let others = |segments: &[(u8, Vec<u8>)]| {
        segments
            .iter()
            .filter(|(m, _)| *m != JPEG_APP1 && *m != 0xe2)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&old_segments), others(&new_segments));
    // EXIF: Orientation stays, the rest of the named tags are gone with their values.
    let exif = exif_of(&new_segments);
    assert_eq!(exif.len(), exif_of(&old_segments).len());
    assert_eq!(
        metadata::orientation(&exif).unwrap(),
        Some(ORIENTATION_ROTATED)
    );
    let tiff = &exif[metadata::EXIF_PREFIX.len()..];
    for word in [&b"Acme"[..], b"Model X", b"Lens 50"] {
        assert!(!tiff.windows(word.len()).any(|w| w == word), "{word:?}");
    }
    assert!(
        !tiff.contains(&0x47) && !tiff.contains(&0x4d),
        "GPS and MakerNote bytes are blanked"
    );
    let mut again = exif.clone();
    assert!(!metadata::remove_camera_and_location(&mut again).unwrap());
    assert!(image::load_from_memory(&after).is_ok());
    assert_no_leftover_strings(&after);
}

#[test]
fn a_jpeg_and_a_png_lose_camera_and_gps_from_the_thumbnail_directory_too() {
    let exif = chain_tests::pixel_like_exif();
    let mut jpeg_exif = metadata::EXIF_PREFIX.to_vec();
    jpeg_exif.extend(&exif);
    let jpeg = with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &jpeg_exif)]);
    let after = strip_bytes(&jpeg).unwrap().expect("tags to remove");
    assert_no_leftover_strings(&after);
    let (segments, _) = split_jpeg(&after);
    assert_eq!(
        metadata::orientation(&exif_of(&segments)).unwrap(),
        Some(ORIENTATION_ROTATED)
    );
    let mut png = PNG_SIGNATURE.to_vec();
    let chunks = png_chunks(&encoded_png());
    png.extend(&chunks[0].1);
    png.extend(png_chunk(PNG_EXIF, &exif));
    for chunk in &chunks[1..] {
        png.extend(&chunk.1);
    }
    let after = strip_bytes(&png).unwrap().expect("tags to remove");
    assert_no_leftover_strings(&after);
}

#[test]
fn a_jpeg_without_any_of_it_has_nothing_to_remove() {
    assert!(strip_bytes(&encoded_jpeg()).unwrap().is_none());
    let mut exif = metadata::exif_with_orientation(ORIENTATION_ROTATED);
    exif.truncate(exif.len());
    let plain = with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &exif)]);
    assert!(strip_bytes(&plain).unwrap().is_none());
}

#[test]
fn a_gain_map_xmp_stays_unless_it_names_a_location_or_camera() {
    let packet = |text: &str| {
        let mut payload = XMP_LABELS[0].to_vec();
        payload.extend(text.as_bytes());
        with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &payload)])
    };
    assert!(strip_bytes(&packet(GAIN_MAP_XMP)).unwrap().is_none());
    let both = format!("{GAIN_MAP_XMP}{XMP_PACKET}");
    assert!(strip_bytes(&packet(&both)).unwrap().is_some());
}

#[test]
fn malformed_exif_is_an_error_not_a_rewrite() {
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(b"II*\0\x08\0\0\0\xff\xff");
    let broken = with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &exif)]);
    assert!(strip_bytes(&broken).is_err());
    assert!(strip_bytes(b"\xff\xd8\xff").is_err());
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
    out.extend(kind);
    out.extend(data);
    out.extend(crc32(&[kind, data]).to_be_bytes());
    out
}

/// (type, whole chunk bytes) for each chunk of a PNG.
fn png_chunks(bytes: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let mut at = PNG_SIGNATURE.len();
    let mut out = Vec::new();
    while at < bytes.len() {
        let length = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        let end = at + PNG_CHUNK_OVERHEAD + length;
        out.push((
            bytes[at + 4..at + 8].try_into().unwrap(),
            bytes[at..end].to_vec(),
        ));
        at = end;
    }
    out
}

fn photo_png() -> Vec<u8> {
    let plain = encoded_png();
    let chunks = png_chunks(&plain);
    let mut out = PNG_SIGNATURE.to_vec();
    out.extend(&chunks[0].1);
    out.extend(png_chunk(b"iCCP", b"icc\0\0profile-data"));
    out.extend(png_chunk(PNG_EXIF, &exif_with_orientation_6()));
    let mut itxt = PNG_XMP_KEYWORD.to_vec();
    itxt.extend(b"\0\0\0\0");
    itxt.extend(XMP_PACKET.as_bytes());
    out.extend(png_chunk(PNG_ITXT, &itxt));
    out.extend(png_chunk(PNG_ITXT, b"Comment\0\0\0\0\0kept note"));
    for chunk in &chunks[1..] {
        out.extend(&chunk.1);
    }
    out
}

#[test]
fn a_png_loses_exif_tags_and_xmp_and_keeps_profile_data_and_other_text() {
    let before = photo_png();
    let after = strip_bytes(&before)
        .unwrap()
        .expect("there was something to remove");
    let (old, new) = (png_chunks(&before), png_chunks(&after));
    let names = |chunks: &[([u8; 4], Vec<u8>)]| chunks.iter().map(|c| c.0).collect::<Vec<_>>();
    assert_eq!(
        names(&new).len(),
        names(&old).len() - 1,
        "only the XMP chunk is dropped"
    );
    let same = |kind: &[u8; 4]| {
        let pick = |chunks: &[([u8; 4], Vec<u8>)]| {
            chunks
                .iter()
                .filter(|c| &c.0 == kind)
                .map(|c| c.1.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(pick(&old), pick(&new), "{}", String::from_utf8_lossy(kind));
    };
    same(b"IHDR");
    same(b"iCCP");
    same(b"IDAT");
    same(b"IEND");
    // The comment's iTXt stays; the XMP one is gone.
    let itxt: Vec<_> = new.iter().filter(|c| &c.0 == PNG_ITXT).collect();
    assert_eq!(itxt.len(), 1);
    assert!(itxt[0].1.windows(9).any(|w| w == b"kept note"));
    // The EXIF chunk keeps its length and orientation, carries a correct CRC, and has lost the tags.
    let exif_chunk = &new.iter().find(|c| &c.0 == PNG_EXIF).unwrap().1;
    let data = &exif_chunk[8..exif_chunk.len() - 4];
    assert_eq!(data.len(), sample_exif().len());
    assert_eq!(
        metadata::orientation(data).unwrap(),
        Some(ORIENTATION_ROTATED)
    );
    let crc = u32::from_be_bytes(exif_chunk[exif_chunk.len() - 4..].try_into().unwrap());
    assert_eq!(crc, crc32(&[PNG_EXIF, data]));
    assert!(!data.windows(4).any(|w| w == b"Acme"));
    assert!(image::load_from_memory(&after).is_ok());
    assert_no_leftover_strings(&after);
}

#[test]
fn a_png_without_any_of_it_has_nothing_to_remove() {
    assert!(strip_bytes(&encoded_png()).unwrap().is_none());
}

#[test]
fn the_crc_matches_the_pngs_own() {
    let plain = encoded_png();
    for (kind, chunk) in png_chunks(&plain) {
        let data = &chunk[8..chunk.len() - 4];
        let stored = u32::from_be_bytes(chunk[chunk.len() - 4..].try_into().unwrap());
        assert_eq!(crc32(&[&kind, data]), stored);
    }
}

fn riff_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = kind.to_vec();
    out.extend(u32::try_from(data.len()).unwrap().to_le_bytes());
    out.extend(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
    out
}

/// An extended WebP: VP8X (EXIF and XMP flags), a (not decodable) image chunk, EXIF, and XMP.
fn photo_webp() -> Vec<u8> {
    const VP8X_EXIF_AND_XMP: u8 = 0x08 | WEBP_XMP_FLAG;
    let mut vp8x = vec![VP8X_EXIF_AND_XMP, 0, 0, 0];
    vp8x.extend([SIZE as u8 - 1, 0, 0, SIZE as u8 - 1, 0, 0]);
    let mut body = b"WEBP".to_vec();
    body.extend(riff_chunk(WEBP_VP8X, &vp8x));
    body.extend(riff_chunk(b"VP8L", b"not-a-real-bitstream"));
    body.extend(riff_chunk(WEBP_EXIF, &exif_with_orientation_6()));
    body.extend(riff_chunk(WEBP_XMP, XMP_PACKET.as_bytes()));
    let mut out = b"RIFF".to_vec();
    out.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
    out.extend(body);
    out
}

#[test]
fn a_webp_loses_xmp_and_exif_tags_and_its_header_follows() {
    let before = photo_webp();
    let after = strip_bytes(&before)
        .unwrap()
        .expect("there was something to remove");
    let size = u32::from_le_bytes(after[4..8].try_into().unwrap()) as usize;
    assert_eq!(size + 8, after.len());
    assert_eq!(
        after[RIFF_HEADER_BYTES + RIFF_CHUNK_HEADER_BYTES] & WEBP_XMP_FLAG,
        0
    );
    assert_ne!(
        after[RIFF_HEADER_BYTES + RIFF_CHUNK_HEADER_BYTES] & 0x08,
        0,
        "the EXIF flag stays"
    );
    assert!(!after.windows(4).any(|w| w == WEBP_XMP));
    assert!(!after.windows(4).any(|w| w == b"Acme"));
    let image_chunk = riff_chunk(b"VP8L", b"not-a-real-bitstream");
    assert!(after.windows(image_chunk.len()).any(|w| w == image_chunk));
    assert!(strip_bytes(&after).unwrap().is_none());
    assert_no_leftover_strings(&after);
}

#[test]
fn other_formats_are_refused() {
    assert!(strip_bytes(b"GIF89a....").is_err());
}

#[test]
fn write_replaces_through_the_engine_and_undo_restores_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("photo.jpg");
    let original = photo_jpeg();
    std::fs::write(&path, &original).unwrap();
    let engine = crate::Engine {
        store: crate::undo::StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        },
    };
    let done = engine
        .convert(
            &path,
            crate::plan::Format::Jpg,
            crate::plan::Preset::Strip,
            &|_| {},
        )
        .unwrap();
    assert!(!done.is_unchanged());
    assert_eq!(done.result.output, std::fs::canonicalize(&path).unwrap());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        strip_bytes(&original).unwrap().unwrap()
    );
    engine.undo(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    // A second run on a file with none reports it and writes nothing.
    let clean = dir.path().join("clean.jpg");
    std::fs::write(&clean, encoded_jpeg()).unwrap();
    let nothing = engine
        .convert(
            &clean,
            crate::plan::Format::Jpg,
            crate::plan::Preset::Strip,
            &|_| {},
        )
        .unwrap();
    assert!(nothing.is_unchanged());
    assert_eq!(nothing.unchanged.unwrap().reason, NOTHING_TO_REMOVE);
    assert_eq!(std::fs::read(&clean).unwrap(), encoded_jpeg());
    assert!(!engine.can_undo(&clean).unwrap());
}

#[test]
fn a_malformed_file_fails_and_the_original_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.jpg");
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(b"II*\0\x08\0\0\0\xff\xff");
    let broken = with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &exif)]);
    std::fs::write(&path, &broken).unwrap();
    let engine = crate::Engine {
        store: crate::undo::StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        },
    };
    assert!(
        engine
            .convert(
                &path,
                crate::plan::Format::Jpg,
                crate::plan::Preset::Strip,
                &|_| {}
            )
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), broken);
}

#[test]
fn a_two_image_file_keeps_its_second_image_and_gets_a_correct_index() {
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(exif_with_orientation_6());
    let primary = with_jpeg_segments(&encoded_jpeg(), &[jpeg_segment(JPEG_APP1, &exif)]);
    let gain_map = encoded_jpeg();
    for xmp in [XMP_PACKET, GAIN_MAP_XMP] {
        let original = crate::mpf::builder::multi_picture(
            &primary,
            std::slice::from_ref(&gain_map),
            true,
            Some(xmp.as_bytes()),
        );
        let after = strip_bytes(&original)
            .unwrap()
            .expect("the EXIF block had tags");
        let primary_len = chunks::jpeg_structure(&mut Cursor::new(&after[..]))
            .unwrap()
            .primary_len as usize;
        let layout = mpf::inspect(&after, primary_len).unwrap();
        assert_eq!(&after[layout.secondaries[0].clone()], gain_map.as_slice());
        assert_eq!(layout.declared_primary_len, Some(primary_len as u32));
        let (segments, _) = split_jpeg(&after[..primary_len]);
        assert_eq!(
            metadata::orientation(&exif_of(&segments)).unwrap(),
            Some(ORIENTATION_ROTATED)
        );
        let has_xmp = segments
            .iter()
            .any(|(_, p)| XMP_LABELS.iter().any(|l| p.starts_with(l)));
        assert_eq!(
            has_xmp,
            xmp == GAIN_MAP_XMP,
            "only the gain-map description stays"
        );
    }
}

/// An MPO whose second frame carries its own GPS, camera tags, and XMP, behind a primary with none: the strip
/// cleans the second frame as it does a primary, the index states the new layout, and the picture data stays.
#[test]
fn a_secondary_image_loses_its_own_location_and_camera_info() {
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(exif_with_orientation_6());
    let frame = encoded_jpeg();
    let second = with_jpeg_segments(
        &frame,
        &[
            jpeg_segment(JPEG_APP1, &exif),
            jpeg_segment(JPEG_APP1, &[XMP_LABELS[0], XMP_PACKET.as_bytes()].concat()),
        ],
    );
    let original =
        crate::mpf::builder::multi_picture(&frame, std::slice::from_ref(&second), true, None);
    let after = strip_bytes(&original)
        .unwrap()
        .expect("the second frame had tags");
    assert_no_leftover_strings(&after);
    assert!(
        strip_bytes(&after).unwrap().is_none(),
        "nothing is left to remove"
    );
    let primary_len = chunks::jpeg_structure(&mut Cursor::new(&after[..]))
        .unwrap()
        .primary_len as usize;
    // Only the index's numbers change in the primary: its size and segments stay.
    assert_eq!(
        primary_len,
        chunks::jpeg_structure(&mut Cursor::new(&original[..]))
            .unwrap()
            .primary_len as usize
    );
    assert_eq!(
        split_jpeg(&after[..primary_len]).1,
        split_jpeg(&original[..primary_len]).1
    );
    let layout = mpf::inspect(&after, primary_len).unwrap();
    assert_eq!(layout.declared_primary_len, Some(primary_len as u32));
    let (segments, scan) = split_jpeg(&after[layout.secondaries[0].clone()]);
    let (_, original_scan) = split_jpeg(&second);
    assert_eq!(
        scan, original_scan,
        "the second frame's picture data is copied"
    );
    let mut cleaned = exif_of(&segments);
    assert_eq!(
        metadata::orientation(&cleaned).unwrap(),
        Some(ORIENTATION_ROTATED)
    );
    assert!(!metadata::remove_camera_and_location(&mut cleaned).unwrap());
    assert!(
        !segments
            .iter()
            .any(|(_, p)| XMP_LABELS.iter().any(|l| p.starts_with(l))),
        "the second frame's XMP goes"
    );
}

/// The primary's Ultra HDR container XMP, with the item namespace bound to `I` rather than the usual `Item`, so
/// only a namespace-aware length check sees `I:Length`.
fn container_xmp(gain_map_len: usize) -> String {
    format!(
        "<x:xmpmeta xmlns:hdrgm=\"http://ns.adobe.com/hdr-gain-map/1.0/\" \
         xmlns:I=\"http://ns.google.com/photos/1.0/container/item/\" hdrgm:Version=\"1.0\">\
         <Container:Item I:Semantic=\"Primary\" I:Length=\"0\"/>\
         <Container:Item I:Semantic=\"GainMap\" I:Length=\"{gain_map_len}\"/></x:xmpmeta>"
    )
}

/// An Ultra HDR-shaped file: a primary with container XMP, then a gain map with its own EXIF and `xmp`.
fn ultra_hdr(gain_map_xmp: &str) -> (Vec<u8>, Vec<u8>) {
    let mut exif = metadata::EXIF_PREFIX.to_vec();
    exif.extend(exif_with_orientation_6());
    let gain_map = with_jpeg_segments(
        &encoded_jpeg(),
        &[
            jpeg_segment(JPEG_APP1, &exif),
            jpeg_segment(
                JPEG_APP1,
                &[XMP_LABELS[0], gain_map_xmp.as_bytes()].concat(),
            ),
        ],
    );
    let file = crate::mpf::builder::multi_picture(
        &encoded_jpeg(),
        std::slice::from_ref(&gain_map),
        true,
        Some(container_xmp(gain_map.len()).as_bytes()),
    );
    (file, gain_map)
}

#[test]
fn an_ultra_hdr_gain_map_keeps_its_xmp_and_loses_its_exif_location() {
    let (original, gain_map) = ultra_hdr(GAIN_MAP_XMP);
    let after = strip_bytes(&original)
        .unwrap()
        .expect("the gain map's EXIF had tags");
    let primary_len = chunks::jpeg_structure(&mut Cursor::new(&after[..]))
        .unwrap()
        .primary_len as usize;
    let layout = mpf::inspect(&after, primary_len).unwrap();
    let cleaned = &after[layout.secondaries[0].clone()];
    // EXIF cleaning keeps lengths, so the container's I:Length stays right.
    assert_eq!(cleaned.len(), gain_map.len());
    let (segments, _) = split_jpeg(cleaned);
    assert!(
        segments
            .iter()
            .any(|(_, p)| p.starts_with(XMP_LABELS[0]) && p.ends_with(GAIN_MAP_XMP.as_bytes())),
        "the gain map's XMP stays exactly"
    );
    assert!(!metadata::remove_camera_and_location(&mut exif_of(&segments)).unwrap());
    let (primary_segments, _) = split_jpeg(&after[..primary_len]);
    assert!(
        primary_segments
            .iter()
            .any(|(_, p)| p.starts_with(XMP_LABELS[0])),
        "the primary's container XMP stays"
    );
}

#[test]
fn a_gain_map_xmp_that_names_the_camera_refuses_the_edit_rather_than_lose_hdr() {
    let with_make = GAIN_MAP_XMP.replace("hdrgm:Version", "tiff:Make=\"Acme\" hdrgm:Version");
    let (original, _) = ultra_hdr(&with_make);
    let error = strip_bytes(&original).unwrap_err();
    assert_eq!(error.to_string(), GAIN_MAP_REFUSAL);
}

/// A secondary that shrinks (its non-gain-map XMP goes) behind a primary whose container states its old length
/// under a custom prefix: refused, since the container would point past the image.
#[test]
fn a_stale_container_length_under_any_prefix_refuses_the_edit() {
    let (original, _) = ultra_hdr(XMP_PACKET);
    let error = strip_bytes(&original).unwrap_err();
    assert!(error.to_string().contains("image length"), "{error:#}");
}
