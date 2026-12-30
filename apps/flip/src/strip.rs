//! "Remove location and camera info": a JPEG, PNG, or WebP rewritten in place with the location and camera
//! metadata gone and everything else copied byte for byte, so no pixel is decoded or encoded again.
//!
//! What goes: the EXIF GPS directory, camera make and model, owner, serial, lens, and MakerNote tags
//! (`metadata::remove_camera_and_location`), and the whole XMP packet, which can hold both. What stays:
//! Orientation and every other EXIF tag, the color profile, and the picture data. An Ultra HDR photo's XMP
//! describes its gain map, so a packet that does and names no location or camera stays too. The save goes
//! through the undo journal like Rotate's (`Engine::strip_info`), so Undo takes it back.
use crate::{chunks, metadata, mpf};
use anyhow::{Context, Result, bail, ensure};
use std::{io::Cursor, path::Path};

/// Why a file is left alone when it carries none of it.
pub const NOTHING_TO_REMOVE: &str = "no location or camera info";

/// The largest file read whole into memory: this edit copies the file once.
const MAX_FILE_BYTES: u64 = 512 << 20;

/// What `write` did.
pub enum Outcome {
    Written,
    /// The file has nothing to remove; nothing was written.
    Unchanged(&'static str),
}

const JPEG_SOI: [u8; 2] = [0xff, 0xd8];
const JPEG_PREFIX: u8 = 0xff;
const JPEG_SOS: u8 = 0xda;
const JPEG_EOI: u8 = 0xd9;
const JPEG_TEM: u8 = 0x01;
const JPEG_RST: std::ops::RangeInclusive<u8> = 0xd0..=0xd7;
const JPEG_APP1: u8 = 0xe1;
const JPEG_LENGTH_BYTES: usize = 2;
/// An APP1 payload that starts with this is an XMP packet; the second is a continuation of one too big for a
/// segment (Adobe XMP specification part 3, section 1.1).
const XMP_LABELS: [&[u8]; 2] = [
    b"http://ns.adobe.com/xap/1.0/\0",
    b"http://ns.adobe.com/xmp/extension/\0",
];
/// The XMP of an Ultra HDR photo describes its gain map in this namespace (Android's Ultra HDR format, Adobe's
/// gain map specification). `GAIN_MAP_PREFIX` is the prefix writers use; a packet that binds the namespace to
/// another prefix is recognized by the URI.
const GAIN_MAP_NAMESPACE: &str = "http://ns.adobe.com/hdr-gain-map/1.0/";
const GAIN_MAP_PREFIX: &str = "hdrgm:";
/// Why a gain map's own XMP can't go: it holds the HDR parameters, so without it the photo shows as a plain one.
const GAIN_MAP_REFUSAL: &str = "the HDR gain map's own XMP also names camera or location info, and removing it would turn off HDR";
/// Text that means a packet names a location, the camera, or the lens; such a packet goes even with a gain map.
const PRIVATE_XMP_WORDS: [&str; 5] = ["GPS", "Make", "Model", "Serial", "Lens"];

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const PNG_EXIF: &[u8; 4] = b"eXIf";
const PNG_ITXT: &[u8; 4] = b"iTXt";
/// The keyword of the iTXt chunk that holds XMP (the XMP specification, "Embedding in PNG").
const PNG_XMP_KEYWORD: &[u8] = b"XML:com.adobe.xmp\0";
const PNG_LENGTH_BYTES: usize = 4;
const PNG_TYPE_BYTES: usize = 4;
const PNG_CRC_BYTES: usize = 4;
const PNG_CHUNK_OVERHEAD: usize = PNG_LENGTH_BYTES + PNG_TYPE_BYTES + PNG_CRC_BYTES;
/// The CRC-32 polynomial, reflected (PNG specification, annex D).
const CRC32_POLYNOMIAL: u32 = 0xedb8_8320;

const RIFF_HEADER_BYTES: usize = 12;
const RIFF_SIZE_AT: usize = 4;
const RIFF_CHUNK_HEADER_BYTES: usize = 8;
const WEBP_VP8X: &[u8; 4] = b"VP8X";
const WEBP_EXIF: &[u8; 4] = b"EXIF";
const WEBP_XMP: &[u8; 4] = b"XMP ";
/// VP8X's flags byte comes first in its data; bit 2 says an XMP chunk follows (WebP container specification).
const WEBP_XMP_FLAG: u8 = 0x04;

#[cfg(test)]
mod tests;

/// Writes `input` with the location and camera info removed to `temp`, or says it has none.
pub(crate) fn write(input: &Path, temp: &Path) -> Result<Outcome> {
    let length = std::fs::metadata(input)?.len();
    ensure!(
        length <= MAX_FILE_BYTES,
        "file is too large to rewrite safely"
    );
    let bytes = std::fs::read(input)?;
    let Some(stripped) = strip_bytes(&bytes)? else {
        return Ok(Outcome::Unchanged(NOTHING_TO_REMOVE));
    };
    ensure!(
        strip_bytes(&stripped)?.is_none(),
        "location or camera info is still in the rewritten file"
    );
    std::fs::write(temp, &stripped)?;
    ensure!(
        image::image_dimensions(input)? == image::image_dimensions(temp)?,
        "the rewritten file has a different size"
    );
    Ok(Outcome::Written)
}

/// `bytes` with the location and camera info removed, or None when there is none. An error (malformed
/// metadata, a layout this edit doesn't understand) means nothing should be written.
pub fn strip_bytes(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    if bytes.starts_with(&JPEG_SOI) {
        strip_jpeg(bytes)
    } else if bytes.starts_with(PNG_SIGNATURE) {
        strip_png(bytes)
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        strip_webp(bytes)
    } else {
        bail!("only JPEG, PNG, and WebP files carry info Flip removes")
    }
}

// JPEG

fn strip_jpeg(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let structure = chunks::jpeg_structure(&mut Cursor::new(bytes))?;
    if !structure.has_trailing_bytes {
        return strip_jpeg_image(bytes, Image::Primary);
    }
    // An Ultra HDR photo or an MPO: each image is cleaned on its own (an MPO's second frame can carry its own
    // GPS and camera tags; a gain map's XMP stays as the primary's does), and the first image's MPF index is
    // rewritten for the new lengths.
    let primary_len = structure.primary_len as usize;
    let layout = mpf::inspect(bytes, primary_len)?;
    mpf::check_xmp_lengths(&bytes[..primary_len], &layout)?;
    let stripped_primary = strip_jpeg_image(&bytes[..primary_len], Image::Primary)?;
    let mut secondaries = Vec::with_capacity(layout.secondaries.len());
    for image in layout.images(bytes) {
        secondaries.push(strip_jpeg_image(image, Image::Secondary)?);
    }
    if stripped_primary.is_none() && secondaries.iter().all(Option::is_none) {
        return Ok(None);
    }
    let primary = stripped_primary.unwrap_or_else(|| bytes[..primary_len].to_vec());
    let images: Vec<&[u8]> = secondaries
        .iter()
        .zip(layout.images(bytes))
        .map(|(cleaned, original)| cleaned.as_deref().unwrap_or(original))
        .collect();
    let new_primary_len = primary.len();
    let whole = mpf::assemble_with(&layout, primary, &images)?;
    mpf::verify_with(&layout, &images, &whole, new_primary_len)?;
    // The primary's XMP can state each image's length (Ultra HDR's Item:Length); one that named a secondary
    // this edit shortened would now be wrong.
    let rebuilt = mpf::inspect(&whole, new_primary_len)?;
    mpf::check_xmp_lengths(&whole[..new_primary_len], &rebuilt)?;
    Ok(Some(whole))
}

/// One JPEG image (no secondary images): every segment before the scan is copied unless it is XMP, and the
/// EXIF segments are cleaned in place; the scan and all after it are copied untouched.
///
/// A secondary image's gain-map XMP is never dropped: one that would go (it names camera or location info too)
/// fails the edit instead, since the gain map's parameters live only there. The primary keeps its documented rule
/// (`keeps_gain_map`).
fn strip_jpeg_image(image: &[u8], role: Image) -> Result<Option<Vec<u8>>> {
    let mut out = JPEG_SOI.to_vec();
    let mut at = JPEG_SOI.len();
    let mut changed = false;
    loop {
        let start = at;
        ensure!(image.get(at) == Some(&JPEG_PREFIX), "JPEG marker expected");
        while image.get(at) == Some(&JPEG_PREFIX) {
            at += 1;
        }
        let marker = *image.get(at).context("truncated JPEG")?;
        at += 1;
        if marker == JPEG_SOS || marker == JPEG_EOI {
            out.extend_from_slice(&image[start..]);
            return Ok(changed.then_some(out));
        }
        if marker == JPEG_TEM || JPEG_RST.contains(&marker) {
            out.extend_from_slice(&image[start..at]);
            continue;
        }
        let length = usize::from(u16::from_be_bytes(
            image
                .get(at..at + JPEG_LENGTH_BYTES)
                .context("truncated JPEG")?
                .try_into()?,
        ));
        let end = at + length;
        ensure!(
            length >= JPEG_LENGTH_BYTES && end <= image.len(),
            "short JPEG segment"
        );
        let payload = &image[at + JPEG_LENGTH_BYTES..end];
        at = end;
        if marker == JPEG_APP1 && payload.starts_with(metadata::EXIF_PREFIX) {
            let mut exif = payload.to_vec();
            changed |= metadata::remove_camera_and_location(&mut exif)?;
            out.extend_from_slice(&image[start..end - payload.len()]);
            out.extend_from_slice(&exif);
        } else if marker == JPEG_APP1 && removable_xmp(payload) {
            ensure!(
                role == Image::Primary || !describes_gain_map(payload),
                GAIN_MAP_REFUSAL
            );
            changed = true;
        } else {
            out.extend_from_slice(&image[start..end]);
        }
    }
}

/// Which image of a file `strip_jpeg_image` cleans.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Image {
    Primary,
    /// An image after the primary that the MPF index lists: an MPO frame or an Ultra HDR gain map.
    Secondary,
}

/// Whether an APP1 XMP payload uses the gain map namespace.
fn describes_gain_map(payload: &[u8]) -> bool {
    let text = String::from_utf8_lossy(payload);
    text.contains(GAIN_MAP_PREFIX) || text.contains(GAIN_MAP_NAMESPACE)
}

/// Whether an APP1 payload is XMP that goes.
fn removable_xmp(payload: &[u8]) -> bool {
    let Some(label) = XMP_LABELS.iter().find(|label| payload.starts_with(label)) else {
        return false;
    };
    !keeps_gain_map(&String::from_utf8_lossy(&payload[label.len()..]))
}

/// An XMP packet that describes a gain map and names no location or camera stays: dropping it would turn an
/// Ultra HDR photo into a plain one.
fn keeps_gain_map(xmp: &str) -> bool {
    (xmp.contains(GAIN_MAP_PREFIX) || xmp.contains(GAIN_MAP_NAMESPACE))
        && !PRIVATE_XMP_WORDS.iter().any(|word| xmp.contains(word))
}

// PNG

fn strip_png(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut out = PNG_SIGNATURE.to_vec();
    let mut at = PNG_SIGNATURE.len();
    let mut changed = false;
    while at < bytes.len() {
        let header = bytes
            .get(at..at + PNG_LENGTH_BYTES + PNG_TYPE_BYTES)
            .context("truncated PNG chunk")?;
        let length = u32::from_be_bytes(header[..PNG_LENGTH_BYTES].try_into()?) as usize;
        let kind = &header[PNG_LENGTH_BYTES..];
        let end = at
            .checked_add(PNG_CHUNK_OVERHEAD)
            .and_then(|overhead| overhead.checked_add(length))
            .filter(|end| *end <= bytes.len())
            .context("truncated PNG chunk")?;
        let data = &bytes[at + PNG_LENGTH_BYTES + PNG_TYPE_BYTES..end - PNG_CRC_BYTES];
        if kind == PNG_EXIF {
            let mut exif = data.to_vec();
            if metadata::remove_camera_and_location(&mut exif)? {
                changed = true;
                out.extend_from_slice(&bytes[at..at + PNG_LENGTH_BYTES + PNG_TYPE_BYTES]);
                out.extend_from_slice(&exif);
                let crc = crc32(&[PNG_EXIF, &exif[..]]);
                out.extend_from_slice(&crc.to_be_bytes());
            } else {
                out.extend_from_slice(&bytes[at..end]);
            }
        } else if kind == PNG_ITXT && data.starts_with(PNG_XMP_KEYWORD) {
            changed = true;
        } else {
            out.extend_from_slice(&bytes[at..end]);
        }
        at = end;
    }
    Ok(changed.then_some(out))
}

/// CRC-32 of the parts joined (PNG specification, annex D), bit by bit: chunks this edit checksums are small.
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = u32::MAX;
    for byte in parts.iter().flat_map(|part| part.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..u8::BITS {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ CRC32_POLYNOMIAL
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

// WebP

fn strip_webp(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let riff_size = u32::from_le_bytes(bytes[RIFF_SIZE_AT..RIFF_SIZE_AT + 4].try_into()?) as usize;
    let end = riff_size
        .checked_add(RIFF_CHUNK_HEADER_BYTES)
        .filter(|end| *end <= bytes.len() && *end >= RIFF_HEADER_BYTES)
        .context("the WebP's size doesn't match the file")?;
    let mut out = bytes[..RIFF_HEADER_BYTES].to_vec();
    let mut at = RIFF_HEADER_BYTES;
    let mut changed = false;
    let mut dropped_xmp = false;
    let mut flags_at = None;
    while at < end {
        let header = bytes
            .get(at..at + RIFF_CHUNK_HEADER_BYTES)
            .context("truncated WebP chunk")?;
        let kind = &header[..4];
        let length = u32::from_le_bytes(header[4..].try_into()?) as usize;
        // A chunk's data is padded to an even length.
        let chunk_end = (at + RIFF_CHUNK_HEADER_BYTES)
            .checked_add(length + length % 2)
            .filter(|chunk_end| *chunk_end <= end)
            .context("truncated WebP chunk")?;
        let data = &bytes[at + RIFF_CHUNK_HEADER_BYTES..at + RIFF_CHUNK_HEADER_BYTES + length];
        if kind == WEBP_XMP {
            changed = true;
            dropped_xmp = true;
        } else if kind == WEBP_EXIF {
            let mut exif = data.to_vec();
            changed |= metadata::remove_camera_and_location(&mut exif)?;
            out.extend_from_slice(&header[..RIFF_CHUNK_HEADER_BYTES]);
            out.extend_from_slice(&exif);
            out.extend_from_slice(&bytes[at + RIFF_CHUNK_HEADER_BYTES + length..chunk_end]);
        } else {
            if kind == WEBP_VP8X && length > 0 {
                flags_at = Some(out.len() + RIFF_CHUNK_HEADER_BYTES);
            }
            out.extend_from_slice(&bytes[at..chunk_end]);
        }
        at = chunk_end;
    }
    if !changed {
        return Ok(None);
    }
    if dropped_xmp && let Some(flags_at) = flags_at {
        out[flags_at] &= !WEBP_XMP_FLAG;
    }
    let size = u32::try_from(out.len() - RIFF_CHUNK_HEADER_BYTES)?;
    out[RIFF_SIZE_AT..RIFF_SIZE_AT + 4].copy_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&bytes[end..]);
    Ok(Some(out))
}
