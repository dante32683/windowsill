// Metadata the image search must carry independently of decoded pixels.
use crate::{chunks, images, mpf};
use anyhow::{Context, Result, ensure};
use image::ImageDecoder;
use std::{
    fs::File,
    io::{BufReader, Cursor},
    path::Path,
};

const JPEG_APP0: u8 = 0xe0;
const JPEG_APP1: u8 = 0xe1;
const JPEG_APP2: u8 = 0xe2;
const JPEG_APP11: u8 = 0xeb;
const JPEG_APP14: u8 = 0xee;
const JPEG_PREFIX: u8 = 0xff;
const XMP_KEYWORD: &[u8] = b"XML:com.adobe.xmp\0";

/// Header reads stop at SOS; entropy-coded image data is never loaded for sampling.
pub(super) fn jpeg_headers(path: &Path) -> Result<Vec<chunks::JpegSegment>> {
    chunks::jpeg_segments(&mut BufReader::new(File::open(path)?))
}

pub(super) struct Jpeg {
    carried: Vec<chunks::JpegSegment>,
    multi: Option<(Vec<u8>, mpf::Layout)>,
}
impl Jpeg {
    pub(super) fn read(path: &Path, headers: &[chunks::JpegSegment]) -> Result<Self> {
        ensure!(
            !headers.iter().any(|s| s.marker == JPEG_APP11),
            "APP11 content credentials (C2PA) cannot survive recompression"
        );
        let structure = chunks::jpeg_structure(&mut BufReader::new(File::open(path)?))?;
        let multi = if structure.has_mpf || structure.has_trailing_bytes {
            let bytes = images::read_encoded(path)?;
            let layout = mpf::inspect(&bytes, usize::try_from(structure.primary_len)?)?;
            mpf::check_xmp_lengths(&bytes[..layout.primary_len], &layout)?;
            if !layout.secondaries.is_empty() {
                let mut decoder = image::ImageReader::open(path)?
                    .with_guessed_format()?
                    .into_decoder()?;
                ensure!(
                    decoder.orientation()? == image::metadata::Orientation::NoTransforms,
                    "oriented multi-picture JPEG takes the lossless move so gain-map geometry stays intact"
                );
            }
            Some((bytes, layout))
        } else {
            None
        };
        let carried = headers
            .iter()
            .filter(|s| {
                if !chunks::jpeg_is_metadata(s) {
                    return false;
                }
                // EXIF (including normalized orientation and GPS) and ICC are written by the encoder.
                !((s.marker == JPEG_APP1 && s.payload.starts_with(b"Exif\0\0"))
                    || (s.marker == JPEG_APP2 && s.payload.starts_with(b"ICC_PROFILE\0"))
                    || (s.marker == JPEG_APP0 && s.payload.starts_with(b"JFIF\0"))
                    || (s.marker == JPEG_APP14 && s.payload.starts_with(b"Adobe")))
            })
            .cloned()
            .collect();
        Ok(Self { carried, multi })
    }
    pub(super) fn carry(&self, encoded: Vec<u8>) -> Result<Vec<u8>> {
        let mut out = encoded[..2].to_vec();
        for segment in &self.carried {
            out.extend([JPEG_PREFIX, segment.marker]);
            out.extend(u16::try_from(segment.payload.len() + 2)?.to_be_bytes());
            out.extend(&segment.payload);
        }
        out.extend(&encoded[2..]);
        if let Some((original, layout)) = &self.multi {
            out = mpf::assemble(original, layout, out)?;
            let structure = chunks::jpeg_structure(&mut Cursor::new(&out))?;
            mpf::verify(
                original,
                layout,
                &out,
                usize::try_from(structure.primary_len)?,
            )?;
        }
        let headers = chunks::jpeg_segments(&mut Cursor::new(&out))?;
        let mut remaining: Vec<_> = headers.iter().collect();
        for before in &self.carried {
            let found = remaining
                .iter()
                .position(|after| {
                    if chunks::jpeg_is_mpf_index(before) {
                        chunks::jpeg_is_mpf_index(after)
                    } else {
                        *after == before
                    }
                })
                .context("JPEG metadata changed or disappeared")?;
            remaining.remove(found);
        }
        Ok(out)
    }
}

/// Only plain, uncompressed XMP iTXt can become WebP XMP without changing its bytes.
fn xmp(chunk: &chunks::PngChunk) -> Option<&[u8]> {
    if &chunk.kind != b"iTXt" {
        return None;
    }
    let rest = chunk.data.strip_prefix(XMP_KEYWORD)?;
    let rest = rest.strip_prefix(&[0, 0])?; // compression flag and method
    let language = rest.iter().position(|b| *b == 0)?;
    let rest = &rest[language + 1..];
    let translated = rest.iter().position(|b| *b == 0)?;
    Some(&rest[translated + 1..])
}

pub(super) fn png_xmp(path: &Path) -> Result<Option<Vec<u8>>> {
    let layout = chunks::png_chunks(&mut BufReader::new(File::open(path)?))?;
    ensure!(
        chunks::png_signaling_is_srgb(&layout),
        "PNG color signaling is not plain sRGB"
    );
    let mut packet = None;
    for chunk in &layout.chunks {
        if crate::plan::PNG_CHUNKS_WEBP_KEEPS.contains(&&chunk.kind) {
            continue;
        }
        let data = xmp(chunk).context("PNG carries a chunk WebP cannot keep")?;
        ensure!(packet.is_none(), "PNG carries multiple XMP packets");
        packet = Some(data.to_vec());
    }
    Ok(packet)
}

/// Add XMP to the VP8X container images::encode_pixels already creates, preserving all other chunks.
pub(super) fn webp_xmp(mut bytes: Vec<u8>, xmp: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if bytes.get(12..16) != Some(b"VP8X") {
        let mut extended = bytes[..12].to_vec();
        extended.extend(b"VP8X");
        extended.extend(10u32.to_le_bytes());
        extended.extend([0u8; 4]);
        extended.extend(&(width - 1).to_le_bytes()[..3]);
        extended.extend(&(height - 1).to_le_bytes()[..3]);
        extended.extend(&bytes[12..]);
        bytes = extended;
    }
    bytes[20] |= 0x04; // WebP container specification: XMP flag.
    bytes.extend(b"XMP ");
    bytes.extend(u32::try_from(xmp.len())?.to_le_bytes());
    bytes.extend(xmp);
    if !xmp.len().is_multiple_of(2) {
        bytes.push(0);
    }
    let size = u32::try_from(bytes.len() - 8)?;
    bytes[4..8].copy_from_slice(&size.to_le_bytes());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn jpeg() -> Vec<u8> {
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 90)
            .encode(&[100; 32 * 32 * 3], 32, 32, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        bytes
    }
    fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xff, marker];
        bytes.extend((payload.len() as u16 + 2).to_be_bytes());
        bytes.extend(payload);
        bytes
    }
    #[test]
    fn jpeg_carries_xmp_comments_unknown_app_and_mpf_secondary_bytes() {
        let primary = jpeg();
        let secondary = jpeg();
        let mut with_metadata = primary[..2].to_vec();
        for (marker, payload) in [
            (
                0xe1,
                b"http://ns.adobe.com/xap/1.0/\0<xmp>keep</xmp>".as_slice(),
            ),
            (0xfe, b"a comment"),
            (0xed, b"unknown application bytes"),
            (0xe2, b"unrecognized APP2"),
        ] {
            with_metadata.extend(segment(marker, payload));
        }
        with_metadata.extend(&primary[2..]);
        let original =
            crate::mpf::builder::multi_picture(&with_metadata, &[secondary], false, None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.jpg");
        std::fs::write(&path, &original).unwrap();
        let headers = jpeg_headers(&path).unwrap();
        let preserve = Jpeg::read(&path, &headers).unwrap();
        let out = preserve.carry(jpeg()).unwrap();
        let layout = mpf::inspect(
            &original,
            chunks::jpeg_structure(&mut Cursor::new(&original))
                .unwrap()
                .primary_len as usize,
        )
        .unwrap();
        let candidate = chunks::jpeg_structure(&mut Cursor::new(&out)).unwrap();
        mpf::verify(&original, &layout, &out, candidate.primary_len as usize).unwrap();
        let kept = chunks::jpeg_segments(&mut Cursor::new(out)).unwrap();
        for segment in headers.iter().filter(|s| {
            matches!(s.marker, 0xe1 | 0xfe | 0xed)
                || (s.marker == 0xe2 && !chunks::jpeg_is_mpf_index(s))
        }) {
            assert!(kept.contains(segment));
        }
    }
    #[test]
    fn app11_is_refused_before_recompression() {
        let base = jpeg();
        let mut original = base[..2].to_vec();
        original.extend(segment(JPEG_APP11, b"credentials"));
        original.extend(&base[2..]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signed.jpg");
        std::fs::write(&path, original).unwrap();
        assert!(Jpeg::read(&path, &jpeg_headers(&path).unwrap()).is_err());
    }
    #[test]
    fn xmp_itxt_is_carried_as_webp_xmp() {
        let chunk = chunks::PngChunk {
            kind: *b"iTXt",
            length: 0,
            data: b"XML:com.adobe.xmp\0\0\0\0\0<xml>keep</xml>".to_vec(),
        };
        assert_eq!(xmp(&chunk), Some(b"<xml>keep</xml>".as_slice()));
        let bytes = webp::Encoder::from_rgb(&[100; 32 * 32 * 3], 32, 32)
            .encode(90.0)
            .to_vec();
        let out = webp_xmp(bytes, xmp(&chunk).unwrap(), 32, 32).unwrap();
        assert!(image::load_from_memory(&out).is_ok());
        let layout = chunks::riff_chunks(&mut Cursor::new(out), b"WEBP").unwrap();
        assert!(
            layout
                .iter()
                .any(|c| &c.kind == b"XMP " && c.data == b"<xml>keep</xml>")
        );
    }
}
