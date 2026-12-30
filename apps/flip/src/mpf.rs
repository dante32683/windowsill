//! Multi-Picture Format (CIPA DC-007): the APP2 index that Ultra HDR photos (a gain map after the
//! primary image) and MPO files (a second frame) use to say where each image sits in the file.
//!
//! A recompressed primary image changes length, so the index's sizes and offsets go stale. This module
//! splits the original into its primary image and the secondary images the index describes, and puts a
//! new primary back together with the secondaries appended byte for byte and the index rewritten.
//! Bytes the index doesn't account for are refused rather than carried (`inspect`), except a short gap
//! before a secondary image: Canon cameras start the second image on an aligned offset and leave the
//! bytes in between unreferenced (a PowerShot SX720 HS photo has 49), and those are dropped. Presets that
//! recompress a JPEG share it ("Smaller, no loss" and "Smallest"); "Remove location and camera info" hands
//! `assemble_with` secondaries with their own EXIF cleaned, since an MPO's second frame can carry GPS too.
//!
//! Layout used here (DC-007 section 5): an APP2 payload is `MPF\0`, then a TIFF-style header whose byte
//! order mark is the origin for every offset in the index. Its IFD lists `MPFVersion`, `NumberOfImages`
//! (N), and `MPEntry`, which points at N 16-byte entries: attributes, image size, data offset (from the
//! origin to the image's SOI; 0 for the primary), and two dependent-image numbers.
use anyhow::{Result, bail, ensure};
use std::ops::Range;

const MPF_LABEL: &[u8; 4] = b"MPF\0";
const JPEG_PREFIX: u8 = 0xff;
const JPEG_SOI: [u8; 2] = [0xff, 0xd8];
const JPEG_EOI: u8 = 0xd9;
const JPEG_SOS: u8 = 0xda;
const JPEG_TEM: u8 = 0x01;
const JPEG_RST: Range<u8> = 0xd0..0xd8;
const JPEG_APP2: u8 = 0xe2;
const JPEG_APP1: u8 = 0xe1;
/// TIFF header: byte order mark, the magic 0x002a, and the offset of the first IFD (all from the mark).
const TIFF_HEADER_BYTES: usize = 8;
const TIFF_MAGIC: u16 = 0x002a;
const IFD_ENTRY_BYTES: usize = 12;
const TAG_NUMBER_OF_IMAGES: u16 = 0xb001;
const TAG_MP_ENTRY: u16 = 0xb002;
/// An MP entry: attributes, size, offset, and two 2-byte dependent-image numbers.
const MP_ENTRY_BYTES: usize = 16;
const MP_ENTRY_SIZE_AT: usize = 4;
const MP_ENTRY_OFFSET_AT: usize = 8;
/// Where XMP lives in a JPEG: an APP1 segment that starts with this namespace label.
const XMP_LABEL: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
/// The longest unreferenced gap accepted before a secondary image, in bytes. Camera alignment padding is
/// under one 4 KiB block; a longer gap could be data the index forgot, so it is refused.
const MAX_ALIGNMENT_GAP: usize = 4096;

/// The images of an original file: the primary's length and where each secondary image sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub primary_len: usize,
    /// The secondary images in file order, contiguous from the end of the primary to the end of the file.
    pub secondaries: Vec<Range<usize>>,
    /// The size the index states for the primary image, when there is an index.
    pub declared_primary_len: Option<u32>,
}

/// The index of one JPEG's primary image: where it sits and what it lists.
struct Index {
    /// File offset of the TIFF byte order mark, the origin of every offset in the entries.
    origin: usize,
    little_endian: bool,
    /// File offset of the first MP entry.
    entries_at: usize,
    count: usize,
}

impl Index {
    fn u16(&self, bytes: &[u8], at: usize) -> Result<u16> {
        let field: [u8; 2] = bytes.get(at..at + 2).ok_or_else(truncated)?.try_into()?;
        Ok(if self.little_endian {
            u16::from_le_bytes(field)
        } else {
            u16::from_be_bytes(field)
        })
    }
    fn u32(&self, bytes: &[u8], at: usize) -> Result<u32> {
        let field: [u8; 4] = bytes.get(at..at + 4).ok_or_else(truncated)?.try_into()?;
        Ok(if self.little_endian {
            u32::from_le_bytes(field)
        } else {
            u32::from_be_bytes(field)
        })
    }
    fn put_u32(&self, bytes: &mut [u8], at: usize, value: u32) {
        let field = if self.little_endian {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        };
        bytes[at..at + 4].copy_from_slice(&field);
    }
    fn entry_size(&self, bytes: &[u8], index: usize) -> Result<u32> {
        self.u32(
            bytes,
            self.entries_at + index * MP_ENTRY_BYTES + MP_ENTRY_SIZE_AT,
        )
    }
    fn entry_offset(&self, bytes: &[u8], index: usize) -> Result<u32> {
        self.u32(
            bytes,
            self.entries_at + index * MP_ENTRY_BYTES + MP_ENTRY_OFFSET_AT,
        )
    }
}

fn truncated() -> anyhow::Error {
    anyhow::anyhow!("the MPF index is cut short")
}

/// The marker segments before the first scan: marker code and payload range, in file order.
fn segments_before_scan(bytes: &[u8]) -> Result<Vec<(u8, Range<usize>)>> {
    ensure!(bytes.starts_with(&JPEG_SOI), "not a JPEG");
    let mut at = JPEG_SOI.len();
    let mut found = Vec::new();
    loop {
        ensure!(bytes.get(at) == Some(&JPEG_PREFIX), "JPEG marker expected");
        while bytes.get(at) == Some(&JPEG_PREFIX) {
            at += 1;
        }
        let marker = *bytes.get(at).ok_or_else(truncated)?;
        at += 1;
        if marker == JPEG_SOS || marker == JPEG_EOI {
            return Ok(found);
        }
        if marker == JPEG_TEM || JPEG_RST.contains(&marker) {
            continue;
        }
        let length = usize::from(u16::from_be_bytes(
            bytes.get(at..at + 2).ok_or_else(truncated)?.try_into()?,
        ));
        ensure!(
            length >= 2 && at + length <= bytes.len(),
            "short JPEG segment"
        );
        found.push((marker, at + 2..at + length));
        at += length;
    }
}

/// The MPF index in the primary image's segments, if it has one.
fn find_index(primary: &[u8]) -> Result<Option<Index>> {
    let Some((_, payload)) =
        segments_before_scan(primary)?
            .into_iter()
            .find(|(marker, payload)| {
                *marker == JPEG_APP2 && primary[payload.clone()].starts_with(MPF_LABEL)
            })
    else {
        return Ok(None);
    };
    let origin = payload.start + MPF_LABEL.len();
    let end = payload.end;
    let little_endian = match primary.get(origin..origin + 2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => bail!("the MPF index has no byte order mark"),
    };
    let mut index = Index {
        origin,
        little_endian,
        entries_at: 0,
        count: 0,
    };
    ensure!(origin + TIFF_HEADER_BYTES <= end, "{}", truncated());
    ensure!(
        index.u16(primary, origin + 2)? == TIFF_MAGIC,
        "the MPF index header is wrong"
    );
    let ifd = origin + index.u32(primary, origin + 4)? as usize;
    ensure!(ifd + 2 <= end, "the MPF index is cut short");
    let tags = usize::from(index.u16(primary, ifd)?);
    let mut entries_offset = None;
    for tag in 0..tags {
        let at = ifd + 2 + tag * IFD_ENTRY_BYTES;
        ensure!(at + IFD_ENTRY_BYTES <= end, "the MPF index is cut short");
        let value = at + 8;
        match index.u16(primary, at)? {
            TAG_NUMBER_OF_IMAGES => index.count = index.u32(primary, value)? as usize,
            TAG_MP_ENTRY => entries_offset = Some(index.u32(primary, value)? as usize),
            _ => {}
        }
    }
    let entries_offset =
        entries_offset.ok_or_else(|| anyhow::anyhow!("the MPF index lists no entries"))?;
    index.entries_at = origin + entries_offset;
    ensure!(index.count >= 1, "the MPF index lists no images");
    ensure!(
        index.entries_at + index.count * MP_ENTRY_BYTES <= end,
        "the MPF index is cut short"
    );
    Ok(Some(index))
}

/// Describes `original`, whose first image is its first `primary_len` bytes. A file with bytes after
/// that is accepted only when an MPF index in the primary accounts for every one of them: secondary
/// images that start with SOI, follow one another with at most a `MAX_ALIGNMENT_GAP` before each (which
/// the rebuilt file drops), and end at the end of the file.
pub fn inspect(original: &[u8], primary_len: usize) -> Result<Layout> {
    let primary = &original[..primary_len];
    let index = find_index(primary)?;
    let declared_primary_len = match &index {
        Some(index) => Some(index.entry_size(primary, 0)?),
        None => None,
    };
    let mut secondaries = Vec::new();
    if primary_len < original.len() {
        let Some(index) = &index else {
            bail!("the JPEG has bytes after its image that no MPF index accounts for");
        };
        ensure!(
            index.entry_offset(primary, 0)? == 0,
            "the MPF index doesn't start with the primary image"
        );
        let mut next = primary_len;
        for entry in 1..index.count {
            let start = index.origin + index.entry_offset(primary, entry)? as usize;
            let end = start + index.entry_size(primary, entry)? as usize;
            ensure!(
                start >= next
                    && start - next < MAX_ALIGNMENT_GAP
                    && end <= original.len()
                    && original[start..].starts_with(&JPEG_SOI),
                "the MPF index doesn't describe the bytes after the first image"
            );
            secondaries.push(start..end);
            next = end;
        }
        ensure!(
            next == original.len(),
            "the JPEG has bytes after its last image that the MPF index doesn't account for"
        );
    }
    Ok(Layout {
        primary_len,
        secondaries,
        declared_primary_len,
    })
}

impl Layout {
    /// The bytes of each secondary image in `original`, in file order.
    pub fn images<'a>(&self, original: &'a [u8]) -> Vec<&'a [u8]> {
        self.secondaries
            .iter()
            .map(|image| &original[image.clone()])
            .collect()
    }
}

/// The new file: `new_primary` (the original's primary re-encoded, its APP2 index copied as it was) with
/// every secondary image of `original` appended byte for byte and the index's sizes and offsets rewritten
/// for the new layout.
pub fn assemble(original: &[u8], layout: &Layout, new_primary: Vec<u8>) -> Result<Vec<u8>> {
    assemble_with(layout, new_primary, &layout.images(original))
}

/// `assemble` with replacement secondary images, one for each of `layout`'s and in its order: "Remove
/// location and camera info" cleans each secondary's own EXIF, which changes nothing but those tags.
pub fn assemble_with(
    layout: &Layout,
    mut new_primary: Vec<u8>,
    images: &[&[u8]],
) -> Result<Vec<u8>> {
    ensure!(
        images.len() == layout.secondaries.len(),
        "a different number of secondary images than the original has"
    );
    if let Some(index) = find_index(&new_primary)? {
        ensure!(
            index.count == images.len() + 1 || images.is_empty(),
            "the re-encoded image's MPF index lists a different number of images"
        );
        let mut next = new_primary.len();
        index.put_u32(
            &mut new_primary,
            index.entries_at + MP_ENTRY_SIZE_AT,
            u32::try_from(next)?,
        );
        for (entry, image) in images.iter().enumerate() {
            let at = index.entries_at + (entry + 1) * MP_ENTRY_BYTES;
            index.put_u32(
                &mut new_primary,
                at + MP_ENTRY_SIZE_AT,
                u32::try_from(image.len())?,
            );
            index.put_u32(
                &mut new_primary,
                at + MP_ENTRY_OFFSET_AT,
                u32::try_from(next - index.origin)?,
            );
            next += image.len();
        }
    } else {
        ensure!(images.is_empty(), "the re-encoded image lost its MPF index");
    }
    for image in images {
        new_primary.extend_from_slice(image);
    }
    Ok(new_primary)
}

/// Proves `candidate` (whose first image is its first `candidate_primary_len` bytes) carries every
/// secondary image of `original` unchanged behind a valid index that states the new primary's size.
pub fn verify(
    original: &[u8],
    layout: &Layout,
    candidate: &[u8],
    candidate_primary_len: usize,
) -> Result<()> {
    verify_with(
        layout,
        &layout.images(original),
        candidate,
        candidate_primary_len,
    )
}

/// `verify` against the secondary images `assemble_with` was given, in place of the original's.
pub fn verify_with(
    layout: &Layout,
    images: &[&[u8]],
    candidate: &[u8],
    candidate_primary_len: usize,
) -> Result<()> {
    let rebuilt = inspect(candidate, candidate_primary_len)?;
    ensure!(
        rebuilt.secondaries.len() == images.len(),
        "the candidate lost a secondary image"
    );
    for (before, after) in images.iter().zip(&rebuilt.secondaries) {
        ensure!(
            *before == &candidate[after.clone()],
            "a secondary image differs in the candidate"
        );
    }
    if let Some(declared) = rebuilt.declared_primary_len {
        ensure!(
            declared as usize == candidate_primary_len,
            "the candidate's MPF index states the wrong primary size"
        );
    }
    ensure!(
        rebuilt.declared_primary_len.is_some() == layout.declared_primary_len.is_some(),
        "the candidate's MPF index appeared or went missing"
    );
    Ok(())
}

/// Ultra HDR describes its images in the primary's XMP (`Container:Directory`, each `Item:Length` the
/// byte length of that image). Secondary images are carried unchanged, so their lengths stay right; a
/// length that is neither zero nor a secondary image's size can only be the primary's, which is about to
/// change, so it can't be carried safely.
pub fn check_xmp_lengths(primary: &[u8], layout: &Layout) -> Result<()> {
    for (marker, payload) in segments_before_scan(primary)? {
        let text = &primary[payload];
        if marker != JPEG_APP1 || !text.starts_with(XMP_LABEL) {
            continue;
        }
        let text = String::from_utf8_lossy(&text[XMP_LABEL.len()..]);
        for length in item_lengths(&text) {
            let known = length == 0
                || layout
                    .secondaries
                    .iter()
                    .any(|image| image.len() as u64 == length);
            ensure!(
                known,
                "the XMP states an image length ({length}) that would change"
            );
        }
    }
    Ok(())
}

/// The Ultra HDR container's item namespace (Android's Ultra HDR image format, "Container" XMP). A packet may bind
/// it to any prefix, so lengths are found by the prefix it is bound to, not only the usual `Item`.
const ITEM_NAMESPACE: &str = "http://ns.google.com/photos/1.0/container/item/";
/// The prefix Ultra HDR writers use for the item namespace, also read when the packet doesn't declare it.
const ITEM_PREFIX: &str = "Item";

/// The numbers in `<prefix>:Length="n"` attributes and `<<prefix>:Length>n</...>` elements, for `Item` and every
/// prefix the packet binds to `ITEM_NAMESPACE` (`xmlns:I="..."`).
fn item_lengths(xmp: &str) -> Vec<u64> {
    let mut prefixes = vec![ITEM_PREFIX.to_owned()];
    let mut rest = xmp;
    while let Some(at) = rest.find("xmlns:") {
        rest = &rest[at + "xmlns:".len()..];
        let Some((prefix, after)) = rest.split_once('=') else {
            break;
        };
        let value = after.trim_start_matches(['"', '\'']);
        if value.starts_with(ITEM_NAMESPACE) && !prefixes.iter().any(|known| known == prefix.trim())
        {
            prefixes.push(prefix.trim().to_owned());
        }
    }
    let mut found = Vec::new();
    for prefix in &prefixes {
        let name = format!("{prefix}:Length");
        let mut rest = xmp;
        while let Some(at) = rest.find(&name) {
            // A name character before it means a longer prefix (`XItem:Length`), which is some other namespace.
            let bound = rest[..at].chars().next_back().is_none_or(|before| {
                !(before.is_alphanumeric() || before == '_' || before == '-' || before == '.')
            });
            rest = &rest[at + name.len()..];
            if !bound {
                continue;
            }
            let digits: String = rest
                .trim_start_matches(['=', '"', '\'', '>', ' '])
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(number) = digits.parse() {
                found.push(number);
            }
        }
    }
    found
}

#[cfg(test)]
#[path = "../tests/fixtures/mpf_builder.rs"]
pub(crate) mod builder;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunks::jpeg_structure;
    use std::io::Cursor;

    fn tiny_jpeg(seed: u8) -> Vec<u8> {
        let pixels: Vec<u8> = (0..16 * 16 * 3)
            .map(|i| (i as u8).wrapping_mul(seed))
            .collect();
        let mut out = Vec::new();
        jpeg_encoder::Encoder::new(&mut out, 80)
            .encode(&pixels, 16, 16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        out
    }
    fn primary_len(bytes: &[u8]) -> usize {
        jpeg_structure(&mut Cursor::new(bytes)).unwrap().primary_len as usize
    }

    #[test]
    fn a_two_image_file_is_split_and_reassembled_with_the_index_rewritten() {
        for little_endian in [true, false] {
            let (primary, gain_map) = (tiny_jpeg(3), tiny_jpeg(5));
            let original = builder::multi_picture(
                &primary,
                std::slice::from_ref(&gain_map),
                little_endian,
                None,
            );
            let layout = inspect(&original, primary_len(&original)).unwrap();
            assert_eq!(layout.secondaries.len(), 1);
            assert_eq!(
                &original[layout.secondaries[0].clone()],
                gain_map.as_slice()
            );
            // A re-encoded primary of a different length: the index inside it still has the old numbers.
            let stale = builder::with_index(&tiny_jpeg(9), &[gain_map.len()], little_endian, None);
            let rebuilt = assemble(&original, &layout, stale).unwrap();
            let rebuilt_primary = primary_len(&rebuilt);
            verify(&original, &layout, &rebuilt, rebuilt_primary).unwrap();
            let again = inspect(&rebuilt, rebuilt_primary).unwrap();
            assert_eq!(&rebuilt[again.secondaries[0].clone()], gain_map.as_slice());
            assert_eq!(again.declared_primary_len, Some(rebuilt_primary as u32));
        }
    }

    #[test]
    fn bytes_no_index_accounts_for_are_refused() {
        let (primary, extra) = (tiny_jpeg(3), tiny_jpeg(5));
        let appended = [primary.clone(), extra.clone()].concat();
        let error = inspect(&appended, primary.len()).unwrap_err();
        assert!(
            error.to_string().contains("no MPF index accounts for"),
            "{error}"
        );
        let mut file = builder::multi_picture(&primary, &[extra], true, None);
        file.extend([0, 0, 0]);
        let error = inspect(&file, primary_len(&file)).unwrap_err();
        assert!(error.to_string().contains("doesn't account for"), "{error}");
    }

    #[test]
    fn a_short_gap_before_a_secondary_is_dropped_and_a_long_one_refused() {
        let (primary, preview) = (tiny_jpeg(3), tiny_jpeg(5));
        for (gap, accepted) in [(49, true), (MAX_ALIGNMENT_GAP, false)] {
            // As a Canon camera writes it: the index places the preview past some unreferenced bytes.
            let mut original = builder::with_index(&primary, &[preview.len()], true, None);
            let primary_end = original.len();
            let index = find_index(&original).unwrap().unwrap();
            let offset_at = index.entries_at + MP_ENTRY_BYTES + MP_ENTRY_OFFSET_AT;
            index.put_u32(
                &mut original,
                offset_at,
                (primary_end + gap - index.origin) as u32,
            );
            original.extend(std::iter::repeat_n(0x5a, gap));
            original.extend_from_slice(&preview);
            let inspected = inspect(&original, primary_len(&original));
            assert_eq!(inspected.is_ok(), accepted, "gap of {gap}: {inspected:?}");
            if let Ok(layout) = inspected {
                assert_eq!(&original[layout.secondaries[0].clone()], preview.as_slice());
                let rebuilt =
                    assemble(&original, &layout, original[..primary_end].to_vec()).unwrap();
                assert_eq!(
                    rebuilt.len(),
                    primary_end + preview.len(),
                    "the gap is gone"
                );
                verify(&original, &layout, &rebuilt, primary_len(&rebuilt)).unwrap();
            }
        }
    }

    #[test]
    fn a_candidate_that_drops_or_changes_a_secondary_fails_verification() {
        let (primary, gain_map) = (tiny_jpeg(3), tiny_jpeg(5));
        let original =
            builder::multi_picture(&primary, std::slice::from_ref(&gain_map), true, None);
        let layout = inspect(&original, primary_len(&original)).unwrap();
        let candidate_primary = builder::with_index(&tiny_jpeg(9), &[gain_map.len()], true, None);
        let good = assemble(&original, &layout, candidate_primary.clone()).unwrap();
        let mut changed = good.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(verify(&original, &layout, &changed, primary_len(&changed)).is_err());
        let alone = builder::with_index(&tiny_jpeg(9), &[], true, None);
        assert!(verify(&original, &layout, &alone, alone.len()).is_err());
    }

    #[test]
    fn xmp_lengths_must_be_zero_or_a_carried_image() {
        let (primary, gain_map) = (tiny_jpeg(3), tiny_jpeg(5));
        let xmp = |length: usize| {
            format!(
                "<x:xmpmeta xmlns:Item=\"u\" xmlns:hdrgm=\"h\" hdrgm:Version=\"1.0\"><Container:Item Item:Semantic=\"Primary\" Item:Length=\"0\"/><Container:Item Item:Semantic=\"GainMap\" Item:Length=\"{length}\"/></x:xmpmeta>"
            )
        };
        let file = |length: usize| {
            builder::multi_picture(
                &primary,
                std::slice::from_ref(&gain_map),
                true,
                Some(xmp(length).as_bytes()),
            )
        };
        let good = file(gain_map.len());
        let layout = inspect(&good, primary_len(&good)).unwrap();
        check_xmp_lengths(&good[..layout.primary_len], &layout).unwrap();
        let stale = file(gain_map.len() + 1);
        let stale_layout = inspect(&stale, primary_len(&stale)).unwrap();
        let error = check_xmp_lengths(&stale[..stale_layout.primary_len], &stale_layout);
        assert!(error.is_err());
        assert_eq!(item_lengths("<a:Item:Length>12</a:Item:Length>"), [12]);
        // Found by namespace whatever the prefix, and not by a longer prefix that merely ends in Item.
        let bound =
            format!("<x xmlns:I=\"{ITEM_NAMESPACE}\"><c I:Length=\"34\" XItem:Length=\"56\"/></x>");
        assert_eq!(item_lengths(&bound), [34]);
    }
}
