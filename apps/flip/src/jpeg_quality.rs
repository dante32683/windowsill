//! What a JPEG's headers say about how it was encoded: its chroma subsampling (from the start-of-frame
//! segment) and its quality as the IJG (libjpeg) scale would name it (from the quantization tables). A
//! plain conversion from a JPEG matches both instead of encoding above what the source carries
//! (apps/flip/docs/design.md, "Matching a JPEG source"); "Smallest" keeps the subsampling. Reads only the
//! segments `chunks::jpeg_segments` returns, so it costs nothing beyond the header read.
//!
//! The estimate inverts libjpeg's `jpeg_quality_scaling` and `jpeg_add_quant_table` (jcparam.c): at
//! quality q, each entry of the ITU T.81 Annex K example table is scaled by `5000 / q` below 50 and
//! `200 - 2q` from 50 up, rounded, and clamped to 1..=255. A file whose tables are exactly that for some q
//! (libjpeg, libjpeg-turbo, the `jpeg-encoder` crate Flip writes with, and most cameras and phones that
//! build on them) gets that q. Any other tables (Photoshop's, mozjpeg's default, some cameras') get the
//! lowest IJG quality whose tables, summed over every entry, are no coarser than the file's: the same sum
//! test ImageMagick's `JPEGSetImageQuality` (coders/jpeg.c) uses, without its two-entry hash. Rounding
//! toward the finer side means an odd table never gets a lower quality than it carries.
use crate::chunks::JpegSegment;

/// How a JPEG's color (Cb and Cr) planes are sampled relative to its brightness (Y) plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Subsampling {
    /// Full color resolution (also every grayscale, CMYK, or unreadable frame: never coarser than the source).
    S444,
    /// Half horizontally.
    S422,
    /// Half in both directions: what most phones, cameras, and web JPEGs carry.
    S420,
    /// Half vertically.
    S440,
}

/// What a plain conversion matches from a JPEG source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct JpegSource {
    /// 1 to 100 on libjpeg's scale.
    pub quality: u8,
    /// The tables are exactly libjpeg's at `quality`; false for the sum-based estimate.
    pub exact: bool,
    pub subsampling: Subsampling,
}

/// Start-of-frame markers (SOF0 to SOF15) are `0xC0` to `0xCF`, except DHT (`C4`), JPG (`C8`), and DAC
/// (`CC`) (ITU T.81 table B.1).
const SOF_RANGE: std::ops::RangeInclusive<u8> = 0xC0..=0xCF;
const NOT_SOF: [u8; 3] = [0xC4, 0xC8, 0xCC];
/// The Huffman-coded DCT frames whose quantization tables mean what the IJG scale says: baseline (SOF0),
/// extended sequential (SOF1), and progressive (SOF2). Lossless and arithmetic-coded frames get no estimate.
const DCT_HUFFMAN_SOF: [u8; 3] = [0xC0, 0xC1, 0xC2];
const DQT: u8 = 0xDB;
/// Inside SOF: precision (1), height (2), width (2), component count (1), then per component its id (1),
/// sampling factors (1: horizontal in the high nibble), and quantization table number (1).
const SOF_PRECISION_OFFSET: usize = 0;
const SOF_COMPONENT_COUNT_OFFSET: usize = 5;
const SOF_COMPONENTS_OFFSET: usize = 6;
const COMPONENT_BYTES: usize = 3;
const COMPONENT_SAMPLING_OFFSET: usize = 1;
const COMPONENT_TABLE_OFFSET: usize = 2;
/// The IJG scale describes 8-bit samples.
const BASELINE_PRECISION: u8 = 8;
const GRAYSCALE_COMPONENTS: u8 = 1;
const YCBCR_COMPONENTS: u8 = 3;
/// DQT: one byte of precision (high nibble: 0 for 8-bit entries, 1 for 16-bit) and table number (low
/// nibble), then 64 entries in zigzag order.
const TABLE_ENTRIES: usize = 64;
const TABLE_SLOTS: usize = 4;
const IJG_QUALITY_MIN: u8 = 1;
const IJG_QUALITY_MAX: u8 = 100;
/// libjpeg's `jpeg_quality_scaling`: the quality where the two halves of its formula meet.
const IJG_LINEAR_FROM: u32 = 50;
/// libjpeg clamps scaled entries to 1..=255 when `force_baseline` is set, as `jpeg_set_quality` sets it.
const IJG_ENTRY_MAX: u32 = 255;

/// ITU T.81 Annex K tables K.1 (luminance) and K.2 (chrominance), in natural (row-major) order, as
/// libjpeg's jcparam.c `std_luminance_quant_tbl` and `std_chrominance_quant_tbl` hold them.
const ANNEX_K_LUMA: [u16; TABLE_ENTRIES] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const ANNEX_K_CHROMA: [u16; TABLE_ENTRIES] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];
/// The natural-order index of each zigzag position (ITU T.81 figure A.6; libjpeg's `jpeg_natural_order`).
const ZIGZAG_TO_NATURAL: [usize; TABLE_ENTRIES] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

type Table = [u16; TABLE_ENTRIES];

/// The source's subsampling and quality, or None when the headers carry no estimate (a grayscale or
/// YCbCr frame that isn't 8-bit Huffman DCT, CMYK, or a table the frame names but never defines): the
/// conversion then uses the fixed values a non-JPEG source gets.
pub fn read(headers: &[JpegSegment]) -> Option<JpegSource> {
    let (quality, exact) = estimate(headers)?;
    Some(JpegSource {
        quality,
        exact,
        subsampling: subsampling(headers),
    })
}

/// The chroma subsampling, as the ratio of the first (Y) component's sampling factors to the second's.
/// Anything unreadable, grayscale, or unusual reads as 4:4:4, which is never coarser than the source.
pub fn subsampling(headers: &[JpegSegment]) -> Subsampling {
    let Some(sof) = frame(headers).map(|s| s.payload.as_slice()) else {
        return Subsampling::S444;
    };
    let (Some(y), Some(c)) = (component(sof, 0), component(sof, 1)) else {
        return Subsampling::S444;
    };
    let (yh, yv) = (y.0 >> 4, y.0 & 0x0F);
    let (ch, cv) = (c.0 >> 4, c.0 & 0x0F);
    if sof[SOF_COMPONENT_COUNT_OFFSET] < YCBCR_COMPONENTS || ch == 0 || cv == 0 {
        return Subsampling::S444;
    }
    match (yh / ch, yv / cv) {
        (2, 2) => Subsampling::S420,
        (2, 1) => Subsampling::S422,
        (1, 2) => Subsampling::S440,
        _ => Subsampling::S444,
    }
}

/// The first start-of-frame segment.
fn frame(headers: &[JpegSegment]) -> Option<&JpegSegment> {
    headers
        .iter()
        .find(|s| SOF_RANGE.contains(&s.marker) && !NOT_SOF.contains(&s.marker))
}

/// A frame component's sampling byte and quantization table number.
fn component(sof: &[u8], index: usize) -> Option<(u8, u8)> {
    let start = SOF_COMPONENTS_OFFSET + index * COMPONENT_BYTES;
    if index >= usize::from(*sof.get(SOF_COMPONENT_COUNT_OFFSET)?) {
        return None;
    }
    Some((
        *sof.get(start + COMPONENT_SAMPLING_OFFSET)?,
        *sof.get(start + COMPONENT_TABLE_OFFSET)?,
    ))
}

/// The estimated quality and whether the tables matched libjpeg's exactly.
fn estimate(headers: &[JpegSegment]) -> Option<(u8, bool)> {
    let frame_segment = frame(headers)?;
    if !DCT_HUFFMAN_SOF.contains(&frame_segment.marker)
        || *frame_segment.payload.get(SOF_PRECISION_OFFSET)? != BASELINE_PRECISION
    {
        return None;
    }
    let sof = frame_segment.payload.as_slice();
    let count = *sof.get(SOF_COMPONENT_COUNT_OFFSET)?;
    let tables = tables(headers)?;
    let luma = tables.get(usize::from(component(sof, 0)?.1))?.as_ref()?;
    let chroma = match count {
        GRAYSCALE_COMPONENTS => None,
        YCBCR_COMPONENTS => Some(tables.get(usize::from(component(sof, 1)?.1))?.as_ref()?),
        _ => return None,
    };
    let files: Vec<&Table> = std::iter::once(luma).chain(chroma).collect();
    let ijg = |q: u8| -> Vec<Table> {
        let mut tables = vec![scaled(&ANNEX_K_LUMA, q)];
        if chroma.is_some() {
            tables.push(scaled(&ANNEX_K_CHROMA, q));
        }
        tables
    };
    // Exact first, from the top, so the highest of any qualities with identical tables wins.
    if let Some(q) = (IJG_QUALITY_MIN..=IJG_QUALITY_MAX)
        .rev()
        .find(|&q| ijg(q).iter().zip(&files).all(|(a, b)| a == *b))
    {
        return Some((q, true));
    }
    let sum = |tables: &[&Table]| -> u32 {
        tables
            .iter()
            .flat_map(|t| t.iter())
            .map(|&v| u32::from(v))
            .sum()
    };
    let file_sum = sum(&files);
    let quality = (IJG_QUALITY_MIN..=IJG_QUALITY_MAX)
        .find(|&q| sum(&ijg(q).iter().collect::<Vec<_>>()) <= file_sum)
        .unwrap_or(IJG_QUALITY_MAX);
    Some((quality, false))
}

/// Every table the DQT segments define, by slot, in natural order. None for a malformed segment.
fn tables(headers: &[JpegSegment]) -> Option<[Option<Table>; TABLE_SLOTS]> {
    let mut slots = [None; TABLE_SLOTS];
    for segment in headers.iter().filter(|s| s.marker == DQT) {
        let mut bytes = segment.payload.as_slice();
        while let Some((&info, rest)) = bytes.split_first() {
            let sixteen_bit = info >> 4 == 1;
            let width = if sixteen_bit { 2 } else { 1 };
            let entries = rest.get(..TABLE_ENTRIES * width)?;
            let mut table = [0u16; TABLE_ENTRIES];
            for (zigzag, value) in entries.chunks_exact(width).enumerate() {
                table[ZIGZAG_TO_NATURAL[zigzag]] = if sixteen_bit {
                    u16::from_be_bytes([value[0], value[1]])
                } else {
                    u16::from(value[0])
                };
            }
            *slots.get_mut(usize::from(info & 0x0F))? = Some(table);
            bytes = &rest[TABLE_ENTRIES * width..];
        }
    }
    Some(slots)
}

/// libjpeg's table for `quality` from an Annex K base table (jcparam.c).
fn scaled(base: &Table, quality: u8) -> Table {
    let quality = u32::from(quality.clamp(IJG_QUALITY_MIN, IJG_QUALITY_MAX));
    let scale = if quality < IJG_LINEAR_FROM {
        5000 / quality
    } else {
        200 - quality * 2
    };
    base.map(|v| ((u32::from(v) * scale + 50) / 100).clamp(1, IJG_ENTRY_MAX) as u16)
}

#[cfg(all(test, feature = "engine"))]
mod tests {
    use super::*;
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

    fn headers(bytes: &[u8]) -> Vec<JpegSegment> {
        crate::chunks::jpeg_segments(&mut std::io::Cursor::new(bytes)).unwrap_or_default()
    }
    fn encode(quality: u8, sampling: SamplingFactor, color: ColorType) -> Vec<u8> {
        let channels = if color == ColorType::Luma { 1 } else { 3 };
        let mut bytes = Vec::new();
        let mut encoder = Encoder::new(&mut bytes, quality);
        encoder.set_sampling_factor(sampling);
        encoder
            .encode(&vec![120; 16 * 16 * channels], 16, 16, color)
            .unwrap();
        bytes
    }

    #[test]
    fn libjpeg_tables_give_back_their_quality() {
        for quality in IJG_QUALITY_MIN..=IJG_QUALITY_MAX {
            for color in [ColorType::Rgb, ColorType::Luma] {
                let source =
                    read(&headers(&encode(quality, SamplingFactor::R_4_2_0, color))).unwrap();
                assert_eq!(
                    (source.quality, source.exact),
                    (quality, true),
                    "q{quality} {color:?}"
                );
            }
        }
    }

    #[test]
    fn subsampling_is_read_from_the_frame_header() {
        for (sampling, expected) in [
            (SamplingFactor::R_4_4_4, Subsampling::S444),
            (SamplingFactor::R_4_2_0, Subsampling::S420),
            (SamplingFactor::R_4_2_2, Subsampling::S422),
            (SamplingFactor::R_4_4_0, Subsampling::S440),
        ] {
            let bytes = encode(80, sampling, ColorType::Rgb);
            assert_eq!(subsampling(&headers(&bytes)), expected, "{sampling:?}");
            assert_eq!(read(&headers(&bytes)).unwrap().subsampling, expected);
        }
        assert_eq!(subsampling(&headers(b"\xff\xd8\xff")), Subsampling::S444);
        assert_eq!(subsampling(&headers(&[])), Subsampling::S444);
        let gray = encode(80, SamplingFactor::R_4_2_0, ColorType::Luma);
        assert_eq!(subsampling(&headers(&gray)), Subsampling::S444);
    }

    /// Replaces the file's two tables with `luma` and `chroma` (natural order), keeping everything else.
    fn with_tables(bytes: &[u8], luma: &Table, chroma: &Table) -> Vec<JpegSegment> {
        let mut segments = headers(bytes);
        let mut payload = Vec::new();
        for (slot, table) in [luma, chroma].into_iter().enumerate() {
            payload.push(slot as u8);
            payload.extend(ZIGZAG_TO_NATURAL.iter().map(|&n| table[n] as u8));
        }
        segments.retain(|s| s.marker != DQT);
        segments.insert(
            0,
            JpegSegment {
                marker: DQT,
                payload,
            },
        );
        segments
    }

    #[test]
    fn other_tables_get_the_nearest_libjpeg_quality_rounded_finer() {
        let bytes = encode(80, SamplingFactor::R_4_2_0, ColorType::Rgb);
        // Flat 3s: the lowest libjpeg quality whose tables, summed, are no coarser.
        let flat = [3u16; TABLE_ENTRIES];
        let source = read(&with_tables(&bytes, &flat, &flat)).unwrap();
        assert!(!source.exact);
        let total = |q| -> u32 {
            scaled(&ANNEX_K_LUMA, q)
                .iter()
                .chain(&scaled(&ANNEX_K_CHROMA, q))
                .map(|&v| u32::from(v))
                .sum()
        };
        assert!(total(source.quality) <= 2 * 64 * 3);
        assert!(total(source.quality - 1) > 2 * 64 * 3);
        // A libjpeg q85 table nudged by one step in a single entry stays within one of 85.
        let mut nudged = scaled(&ANNEX_K_LUMA, 85);
        nudged[63] += 1;
        let source = read(&with_tables(&bytes, &nudged, &scaled(&ANNEX_K_CHROMA, 85))).unwrap();
        assert!(!source.exact);
        assert!(source.quality.abs_diff(85) <= 1, "{}", source.quality);
    }

    #[test]
    fn frames_without_an_estimate() {
        let mut segments = headers(&encode(80, SamplingFactor::R_4_2_0, ColorType::Rgb));
        // A frame naming a table no DQT defines.
        let unread: Vec<_> = segments
            .iter()
            .filter(|s| s.marker != DQT)
            .cloned()
            .collect();
        assert_eq!(read(&unread), None);
        // A 12-bit frame.
        let sof = segments.iter_mut().find(|s| s.marker == 0xC0).unwrap();
        sof.payload[SOF_PRECISION_OFFSET] = 12;
        assert_eq!(read(&segments), None);
        // An arithmetic-coded frame (SOF9).
        let sof = segments.iter_mut().find(|s| s.marker == 0xC0).unwrap();
        sof.payload[SOF_PRECISION_OFFSET] = BASELINE_PRECISION;
        sof.marker = 0xC9;
        assert_eq!(read(&segments), None);
        assert_eq!(read(&[]), None);
    }
}
