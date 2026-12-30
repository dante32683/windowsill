//! Container structure readers for "Smaller, no loss": PNG chunks, JPEG segments, the RIFF chunks of
//! WAV and WebP, and FLAC metadata blocks. They read headers and skip pixel and sample data, so they
//! start no codec (`plan::lossless_move` decides from what they find) and the preservation checks
//! reuse them to compare a candidate's structure with the original's.
use anyhow::{Result, bail, ensure};
use std::io::{BufRead, Read, Seek, SeekFrom};

/// A four-character chunk type.
pub type FourCc = [u8; 4];

/// The most chunk or segment payload one structure read keeps in memory. Real metadata (an ICC profile
/// is up to a few MB, EXIF and XMP far less) is well under it; a file over it gets "keep the original"
/// from the caller instead of an allocation sized by the file's own length fields.
pub const PAYLOAD_BUDGET_BYTES: u64 = 32 << 20;

/// Adds `length` to `kept` and fails when the total passes `PAYLOAD_BUDGET_BYTES`; called before the
/// payload is allocated.
fn spend(kept: &mut u64, length: u64) -> Result<()> {
    *kept += length;
    ensure!(
        *kept <= PAYLOAD_BUDGET_BYTES,
        "the file's metadata is larger than Flip reads for this check"
    );
    Ok(())
}

/// PNG file signature, PNG specification section 5.2.
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// IHDR data: width and height (4 bytes each), then bit depth and color type (PNG section 11.2.2).
const PNG_IHDR_BYTES: usize = 13;
const PNG_IHDR_BIT_DEPTH_OFFSET: usize = 8;
/// A PNG chunk is length, type, data, CRC; length and CRC are 4 bytes each (PNG section 5.3).
const PNG_CRC_BYTES: i64 = 4;
/// `gAMA` of an sRGB image: 1/2.2 as PNG stores it, in units of 1/100000 (PNG section 11.3.3.2).
pub const PNG_SRGB_GAMMA: u32 = 45_455;
/// `cHRM` of an sRGB image: white point x y, then red, green, blue x y, in units of 1/100000
/// (PNG section 11.3.2.1, which gives these as the sRGB values).
pub const PNG_SRGB_CHROMATICITIES: [u32; 8] = [
    31_270, 32_900, 64_000, 33_000, 30_000, 60_000, 15_000, 6_000,
];

/// One PNG chunk. `data` is empty for `IDAT` (skipped, not read); `length` is always the real length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngChunk {
    pub kind: FourCc,
    pub length: u32,
    pub data: Vec<u8>,
}

/// What `png_chunks` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngLayout {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub chunks: Vec<PngChunk>,
}

impl PngLayout {
    pub fn has(&self, kind: &FourCc) -> bool {
        self.chunks.iter().any(|chunk| &chunk.kind == kind)
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four bytes"))
}
fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four bytes"))
}
fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().expect("two bytes"))
}

/// Walks a PNG's chunks to `IEND`, reading every chunk's data except `IDAT`'s (within the payload budget).
pub fn png_chunks(reader: &mut (impl Read + Seek)) -> Result<PngLayout> {
    png_chunks_where(reader, |_| true)
}

/// What the planner needs of a PNG: every chunk's type and length, with data only for the chunks that
/// settle the move (`IHDR`, `gAMA`, `cHRM`). Nothing else is read, so a hostile file can't cost memory.
pub fn png_headers(reader: &mut (impl Read + Seek)) -> Result<PngLayout> {
    png_chunks_where(reader, |kind| matches!(kind, b"gAMA" | b"cHRM"))
}

/// `png_chunks` that reads the data of `IHDR` and of the chunks `keep` accepts, and skips the rest.
fn png_chunks_where(
    reader: &mut (impl Read + Seek),
    keep: fn(&FourCc) -> bool,
) -> Result<PngLayout> {
    let mut signature = [0u8; PNG_SIGNATURE.len()];
    reader.read_exact(&mut signature)?;
    ensure!(&signature == PNG_SIGNATURE, "not a PNG");
    let file_end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(PNG_SIGNATURE.len() as u64))?;
    let mut kept = 0;
    let mut chunks = Vec::new();
    let mut header = None;
    loop {
        let mut head = [0u8; 8];
        reader.read_exact(&mut head)?;
        let length = be32(&head[..4]);
        let kind: FourCc = head[4..].try_into()?;
        let mut data = Vec::new();
        let here = reader.stream_position()?;
        ensure!(
            u64::from(length) + PNG_CRC_BYTES as u64 <= file_end.saturating_sub(here),
            "truncated PNG chunk"
        );
        if &kind != b"IDAT" && (&kind == b"IHDR" || keep(&kind)) {
            spend(&mut kept, u64::from(length))?;
            data.resize(length as usize, 0);
            reader.read_exact(&mut data)?;
            reader.seek(SeekFrom::Current(PNG_CRC_BYTES))?;
        } else {
            reader.seek(SeekFrom::Current(i64::from(length) + PNG_CRC_BYTES))?;
        }
        if &kind == b"IHDR" {
            ensure!(data.len() >= PNG_IHDR_BYTES, "short IHDR");
            header = Some((
                be32(&data[..4]),
                be32(&data[4..8]),
                data[PNG_IHDR_BIT_DEPTH_OFFSET],
            ));
        }
        let end_of_image = &kind == b"IEND";
        chunks.push(PngChunk { kind, length, data });
        if end_of_image {
            break;
        }
    }
    let (width, height, bit_depth) = header.ok_or_else(|| anyhow::anyhow!("PNG has no IHDR"))?;
    Ok(PngLayout {
        width,
        height,
        bit_depth,
        chunks,
    })
}

/// Whether every `gAMA` and `cHRM` chunk only restates sRGB (so a WebP, which assumes sRGB when it has
/// no profile, says the same thing).
pub fn png_signaling_is_srgb(layout: &PngLayout) -> bool {
    layout.chunks.iter().all(|chunk| match &chunk.kind {
        b"gAMA" => chunk.data.len() == 4 && be32(&chunk.data) == PNG_SRGB_GAMMA,
        b"cHRM" => {
            chunk.data.len() == 4 * PNG_SRGB_CHROMATICITIES.len()
                && chunk
                    .data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|word| u32::from_be_bytes(*word))
                    .eq(PNG_SRGB_CHROMATICITIES)
        }
        b"cICP" => chunk.data.as_slice() == [1, 13, 0, 1], // H.273: BT.709 primaries, sRGB transfer, RGB, full range.
        _ => true,
    })
}

/// Whether `kind` is an ancillary PNG chunk: bit 5 of the first letter is set, so the name starts
/// lowercase (PNG section 5.4).
pub fn png_is_ancillary(kind: &FourCc) -> bool {
    kind[0] & 0x20 != 0
}

/// Chunks that stay out of the "no loss" chunk compare: `tRNS` is part of the pixels (the pixel compare
/// covers it, and a palette reduction legitimately rewrites it), and `iDOT` is Apple's parallel-decode
/// hint, not image data (design, Smaller no loss).
pub fn png_chunk_may_change(kind: &FourCc) -> bool {
    matches!(kind, b"tRNS" | b"iDOT")
}

/// Each ancillary chunk of `source` that `candidate` lacks or changed, by type name; empty when all
/// survive. Repeated chunks (several `tEXt`) must each find their own match.
pub fn png_lost_chunks(source: &PngLayout, candidate: &PngLayout) -> Vec<String> {
    let mut remaining: Vec<&PngChunk> = candidate.chunks.iter().collect();
    let mut lost = Vec::new();
    for chunk in &source.chunks {
        if !png_is_ancillary(&chunk.kind) || png_chunk_may_change(&chunk.kind) {
            continue;
        }
        match remaining
            .iter()
            .position(|other| other.kind == chunk.kind && other.data == chunk.data)
        {
            Some(index) => {
                remaining.swap_remove(index);
            }
            None => lost.push(String::from_utf8_lossy(&chunk.kind).into_owned()),
        }
    }
    lost
}

/// JPEG marker codes (ITU T.81 table B.1): the segments Flip compares and the scan that ends them.
const JPEG_MARKER_PREFIX: u8 = 0xff;
const JPEG_SOI: u8 = 0xd8;
const JPEG_EOI: u8 = 0xd9;
const JPEG_SOS: u8 = 0xda;
const JPEG_TEM: u8 = 0x01;
const JPEG_RST_FIRST: u8 = 0xd0;
const JPEG_RST_LAST: u8 = 0xd7;
const JPEG_APP_FIRST: u8 = 0xe0;
const JPEG_APP_LAST: u8 = 0xef;
const JPEG_APP11: u8 = 0xeb;
const JPEG_COM: u8 = 0xfe;

/// A JPEG marker segment before the first scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JpegSegment {
    pub marker: u8,
    pub payload: Vec<u8>,
}

/// Reads the next marker's code: 0xff, any number of 0xff fill bytes, then the code.
fn jpeg_next_marker(reader: &mut impl Read) -> Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    ensure!(byte[0] == JPEG_MARKER_PREFIX, "JPEG marker expected");
    while byte[0] == JPEG_MARKER_PREFIX {
        reader.read_exact(&mut byte)?;
    }
    Ok(byte[0])
}

/// Whether a marker carries no length (`TEM` and the restart markers).
fn jpeg_is_standalone(marker: u8) -> bool {
    marker == JPEG_TEM || (JPEG_RST_FIRST..=JPEG_RST_LAST).contains(&marker)
}

/// The payload length of the segment whose marker was just read.
fn jpeg_payload_length(reader: &mut impl Read) -> Result<usize> {
    let mut length = [0u8; 2];
    reader.read_exact(&mut length)?;
    usize::from(u16::from_be_bytes(length))
        .checked_sub(length.len())
        .ok_or_else(|| anyhow::anyhow!("short JPEG segment"))
}

/// The segments before the first scan (`SOS`) or the end of the image, in file order.
pub fn jpeg_segments(reader: &mut impl Read) -> Result<Vec<JpegSegment>> {
    let mut start = [0u8; 2];
    reader.read_exact(&mut start)?;
    ensure!(start == [JPEG_MARKER_PREFIX, JPEG_SOI], "not a JPEG");
    let mut segments = Vec::new();
    let mut kept = 0;
    loop {
        let marker = jpeg_next_marker(reader)?;
        if marker == JPEG_SOS || marker == JPEG_EOI {
            return Ok(segments);
        }
        if jpeg_is_standalone(marker) {
            continue;
        }
        let payload_length = jpeg_payload_length(reader)?;
        spend(&mut kept, payload_length as u64)?;
        let mut payload = vec![0u8; payload_length];
        reader.read_exact(&mut payload)?;
        segments.push(JpegSegment { marker, payload });
    }
}

/// What the planner and the candidate check need to know about a whole JPEG file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JpegStructure {
    /// An APP11 segment (JUMBF, where a C2PA manifest lives).
    pub has_app11: bool,
    /// An APP2 `MPF` index (Multi-Picture Format, which Ultra HDR and MPO files carry); `crate::mpf`
    /// reads it.
    pub has_mpf: bool,
    /// Length of the first image: the offset just past its `EOI`.
    pub primary_len: u64,
    /// Bytes follow the first image's `EOI` (an appended image, or anything else).
    pub has_trailing_bytes: bool,
}

/// Walks the whole file, through every scan, to the first image's `EOI`, keeping no payloads.
pub fn jpeg_structure(reader: &mut (impl BufRead + Seek)) -> Result<JpegStructure> {
    let mut start = [0u8; 2];
    reader.read_exact(&mut start)?;
    ensure!(start == [JPEG_MARKER_PREFIX, JPEG_SOI], "not a JPEG");
    let mut found = JpegStructure::default();
    let mut marker = jpeg_next_marker(reader)?;
    loop {
        match marker {
            JPEG_EOI => {
                found.primary_len = reader.stream_position()?;
                found.has_trailing_bytes = !reader.fill_buf()?.is_empty();
                return Ok(found);
            }
            JPEG_SOS => {
                let length = jpeg_payload_length(reader)?;
                skip(reader, length)?;
                marker = jpeg_skip_scan(reader)?;
            }
            _ if jpeg_is_standalone(marker) => marker = jpeg_next_marker(reader)?,
            _ => {
                let length = jpeg_payload_length(reader)?;
                let mut label = [0u8; JPEG_MPF_LABEL.len()];
                let seen = length.min(label.len());
                reader.read_exact(&mut label[..seen])?;
                found.has_app11 |= marker == JPEG_APP11;
                found.has_mpf |=
                    marker == JPEG_APP2 && seen == label.len() && label == *JPEG_MPF_LABEL;
                skip(reader, length - seen)?;
                marker = jpeg_next_marker(reader)?;
            }
        }
    }
}

/// An APP2 payload that starts with this is the Multi-Picture Format index (CIPA DC-007).
const JPEG_MPF_LABEL: &[u8; 4] = b"MPF\0";
const JPEG_APP2: u8 = 0xe2;

/// Reads and drops `count` bytes, failing if the file ends first.
fn skip(reader: &mut impl Read, count: usize) -> Result<()> {
    let copied = std::io::copy(&mut reader.take(count as u64), &mut std::io::sink())?;
    ensure!(copied == count as u64, "truncated JPEG segment");
    Ok(())
}

/// Reads entropy-coded data up to the next real marker and returns its code. Inside a scan, 0xff is
/// followed by 0x00 (a stuffed byte) or a restart marker; anything else ends the scan.
fn jpeg_skip_scan(reader: &mut impl Read) -> Result<u8> {
    let mut byte = [0u8; 1];
    loop {
        reader.read_exact(&mut byte)?;
        if byte[0] != JPEG_MARKER_PREFIX {
            continue;
        }
        while byte[0] == JPEG_MARKER_PREFIX {
            reader.read_exact(&mut byte)?;
        }
        if byte[0] != 0 && !(JPEG_RST_FIRST..=JPEG_RST_LAST).contains(&byte[0]) {
            return Ok(byte[0]);
        }
    }
}

/// Whether `segment` is the MPF index, whose offsets legitimately change when the primary image does.
pub fn jpeg_is_mpf_index(segment: &JpegSegment) -> bool {
    segment.marker == JPEG_APP2 && segment.payload.starts_with(JPEG_MPF_LABEL)
}

/// Whether `segment` is a metadata segment ("no loss" compares these byte for byte).
pub fn jpeg_is_metadata(segment: &JpegSegment) -> bool {
    (JPEG_APP_FIRST..=JPEG_APP_LAST).contains(&segment.marker) || segment.marker == JPEG_COM
}

/// Whether any segment is an APP11, where JUMBF (C2PA) manifests live.
pub fn jpeg_has_app11(segments: &[JpegSegment]) -> bool {
    segments.iter().any(|segment| segment.marker == JPEG_APP11)
}

/// RIFF header: "RIFF", a size, and a form type (WAV and WebP both use it).
const RIFF_HEADER_BYTES: u64 = 12;
const RIFF_CHUNK_HEADER_BYTES: usize = 8;
/// RIFF chunks are padded to an even length.
const RIFF_ALIGNMENT: u64 = 2;
/// Chunks that hold the samples or the picture: their data is never read, only skipped.
const RIFF_BULK_CHUNKS: [&FourCc; 5] = [b"data", b"VP8L", b"VP8 ", b"ALPH", b"ANMF"];

/// One RIFF chunk. `data` is empty for a bulk chunk or one the reader was told to skip; `length` is the
/// real size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiffChunk {
    pub kind: FourCc,
    pub length: u32,
    pub data: Vec<u8>,
}

/// Walks the chunks of a RIFF file of the `form` type (b"WAVE" or b"WEBP"). A last chunk whose size runs
/// past the end of the file (a truncated or streamed WAV) ends the walk without an error.
pub fn riff_chunks(reader: &mut (impl Read + Seek), form: &FourCc) -> Result<Vec<RiffChunk>> {
    riff_chunks_where(reader, form, |_| true)
}

/// `riff_chunks` that reads (within the payload budget) only the data of chunks `keep` accepts, so the
/// planner can read a WAV's `fmt ` and a WebP's `VP8X` without holding anything else.
pub fn riff_chunks_where(
    reader: &mut (impl Read + Seek),
    form: &FourCc,
    keep: fn(&FourCc) -> bool,
) -> Result<Vec<RiffChunk>> {
    let mut kept = 0;
    let mut header = [0u8; RIFF_HEADER_BYTES as usize];
    reader.read_exact(&mut header)?;
    ensure!(
        &header[..4] == b"RIFF" && &header[8..] == form,
        "not a RIFF {} file",
        String::from_utf8_lossy(form)
    );
    let file_end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(RIFF_HEADER_BYTES))?;
    let mut chunks = Vec::new();
    let mut position = RIFF_HEADER_BYTES;
    while position + RIFF_CHUNK_HEADER_BYTES as u64 <= file_end {
        let mut head = [0u8; RIFF_CHUNK_HEADER_BYTES];
        reader.read_exact(&mut head)?;
        let kind: FourCc = head[..4].try_into()?;
        let length = le32(&head[4..]);
        let body = position + RIFF_CHUNK_HEADER_BYTES as u64;
        let mut data = Vec::new();
        if keep(&kind) && !RIFF_BULK_CHUNKS.contains(&&kind) && body + u64::from(length) <= file_end
        {
            spend(&mut kept, u64::from(length))?;
            data.resize(length as usize, 0);
            reader.read_exact(&mut data)?;
        }
        chunks.push(RiffChunk { kind, length, data });
        let padded = u64::from(length).next_multiple_of(RIFF_ALIGNMENT);
        position = body + padded;
        if position > file_end {
            break;
        }
        reader.seek(SeekFrom::Start(position))?;
    }
    Ok(chunks)
}

/// A WAV's `fmt ` chunk, from `format_tag` on (RIFF WAVE specification; `WAVE_FORMAT_EXTENSIBLE` per
/// Microsoft's WAVEFORMATEXTENSIBLE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFormat {
    /// 1 for integer PCM, 3 for float; for the extensible tag, the sub-format's own tag.
    pub tag: u16,
    pub bits_per_sample: u16,
}
pub const WAV_FORMAT_PCM: u16 = 1;
pub const WAV_FORMAT_FLOAT: u16 = 3;
const WAV_FORMAT_EXTENSIBLE: u16 = 0xfffe;
const WAV_FMT_BITS_OFFSET: usize = 14;
const WAV_FMT_BASE_BYTES: usize = 16;
/// An extensible `fmt `: cbSize (2), valid bits (2), channel mask (4), then the sub-format GUID, whose
/// first two bytes are the format tag.
const WAV_FMT_SUBFORMAT_TAG_OFFSET: usize = WAV_FMT_BASE_BYTES + 2 + 2 + 4;

pub fn wav_format(chunks: &[RiffChunk]) -> Result<WavFormat> {
    let Some(fmt) = chunks.iter().find(|chunk| &chunk.kind == b"fmt ") else {
        bail!("WAV has no fmt chunk");
    };
    ensure!(fmt.data.len() >= WAV_FMT_BASE_BYTES, "short fmt chunk");
    let mut tag = le16(&fmt.data[..2]);
    if tag == WAV_FORMAT_EXTENSIBLE {
        ensure!(
            fmt.data.len() >= WAV_FMT_SUBFORMAT_TAG_OFFSET + 2,
            "short extensible fmt chunk"
        );
        tag = le16(&fmt.data[WAV_FMT_SUBFORMAT_TAG_OFFSET..][..2]);
    }
    Ok(WavFormat {
        tag,
        bits_per_sample: le16(&fmt.data[WAV_FMT_BITS_OFFSET..][..2]),
    })
}

/// A chunk's name as a WAV "no loss" check sees it: a `LIST` chunk of type `INFO` is reported as `INFO`
/// (the tags FLAC can carry); any other `LIST` stays `LIST`.
pub fn wav_chunk_names(chunks: &[RiffChunk]) -> Vec<FourCc> {
    chunks
        .iter()
        .map(|chunk| {
            if &chunk.kind == b"LIST" && chunk.data.starts_with(b"INFO") {
                *b"INFO"
            } else {
                chunk.kind
            }
        })
        .collect()
}

/// A WebP's own facts from its RIFF chunks: whether the image data is lossless (`VP8L`) and whether
/// it is animated (`ANIM` or `ANMF`, or the animation flag of `VP8X`).
const WEBP_VP8X_ANIMATION_FLAG: u8 = 0x02;
pub fn webp_kind(chunks: &[RiffChunk]) -> (bool, bool) {
    let lossless = chunks.iter().any(|chunk| &chunk.kind == b"VP8L");
    let animated = chunks.iter().any(|chunk| {
        matches!(&chunk.kind, b"ANIM" | b"ANMF")
            || (&chunk.kind == b"VP8X"
                && chunk
                    .data
                    .first()
                    .is_some_and(|flags| flags & WEBP_VP8X_ANIMATION_FLAG != 0))
    });
    (lossless, animated)
}

/// FLAC metadata block types (FLAC format specification, "METADATA_BLOCK_HEADER").
pub const FLAC_STREAMINFO: u8 = 0;
pub const FLAC_PADDING: u8 = 1;
pub const FLAC_SEEKTABLE: u8 = 3;
pub const FLAC_VORBIS_COMMENT: u8 = 4;
pub const FLAC_PICTURE: u8 = 6;
const FLAC_BLOCK_HEADER_BYTES: usize = 4;
const FLAC_LAST_BLOCK_FLAG: u8 = 0x80;
const FLAC_BLOCK_TYPE_MASK: u8 = 0x7f;

/// The metadata block types of a FLAC file, in order.
pub fn flac_blocks(reader: &mut (impl Read + Seek)) -> Result<Vec<u8>> {
    let mut signature = [0u8; 4];
    reader.read_exact(&mut signature)?;
    ensure!(&signature == b"fLaC", "not a FLAC file");
    let mut types = Vec::new();
    loop {
        let mut head = [0u8; FLAC_BLOCK_HEADER_BYTES];
        reader.read_exact(&mut head)?;
        types.push(head[0] & FLAC_BLOCK_TYPE_MASK);
        let length = u32::from_be_bytes([0, head[1], head[2], head[3]]);
        if head[0] & FLAC_LAST_BLOCK_FLAG != 0 {
            return Ok(types);
        }
        reader.seek(SeekFrom::Current(i64::from(length)))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn png_with(chunks: &[(&FourCc, &[u8])]) -> Vec<u8> {
        let mut bytes = PNG_SIGNATURE.to_vec();
        let ihdr = [0, 0, 0, 2, 0, 0, 0, 3, 8, 6, 0, 0, 0];
        let mut all: Vec<(&FourCc, &[u8])> = vec![(b"IHDR", &ihdr)];
        all.extend_from_slice(chunks);
        all.push((b"IEND", &[]));
        for (kind, data) in all {
            bytes.extend((data.len() as u32).to_be_bytes());
            bytes.extend(kind);
            bytes.extend(data);
            bytes.extend([0; 4]); // CRC is not checked
        }
        bytes
    }

    #[test]
    fn png_layout_reads_header_and_skips_idat() {
        let bytes = png_with(&[(b"IDAT", &[1, 2, 3]), (b"pHYs", &[0; 9])]);
        let layout = png_chunks(&mut Cursor::new(bytes)).unwrap();
        assert_eq!((layout.width, layout.height, layout.bit_depth), (2, 3, 8));
        let kinds: Vec<_> = layout.chunks.iter().map(|chunk| chunk.kind).collect();
        assert_eq!(kinds, [*b"IHDR", *b"IDAT", *b"pHYs", *b"IEND"]);
        assert!(layout.chunks[1].data.is_empty());
        assert_eq!(layout.chunks[1].length, 3);
    }

    #[test]
    fn png_srgb_signaling_needs_exact_values() {
        let gamma = PNG_SRGB_GAMMA.to_be_bytes();
        let chrm: Vec<u8> = PNG_SRGB_CHROMATICITIES
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        let read = |chunks: &[(&FourCc, &[u8])]| {
            png_signaling_is_srgb(&png_chunks(&mut Cursor::new(png_with(chunks))).unwrap())
        };
        assert!(read(&[]));
        assert!(read(&[(b"gAMA", &gamma), (b"cHRM", &chrm)]));
        assert!(!read(&[(b"gAMA", &100_000u32.to_be_bytes())]));
        let mut off = chrm.clone();
        off[3] ^= 1;
        assert!(!read(&[(b"cHRM", &off)]));
    }

    #[test]
    fn lost_chunks_match_each_repeat_and_skip_exempt_ones() {
        let source = png_chunks(&mut Cursor::new(png_with(&[
            (b"tEXt", b"a\0b"),
            (b"tEXt", b"c\0d"),
            (b"tRNS", &[1]),
            (b"iDOT", &[2]),
        ])))
        .unwrap();
        let same = png_chunks(&mut Cursor::new(png_with(&[
            (b"tEXt", b"c\0d"),
            (b"tEXt", b"a\0b"),
        ])))
        .unwrap();
        assert!(png_lost_chunks(&source, &same).is_empty());
        let dropped = png_chunks(&mut Cursor::new(png_with(&[(b"tEXt", b"a\0b")]))).unwrap();
        assert_eq!(png_lost_chunks(&source, &dropped), ["tEXt"]);
        let changed = png_chunks(&mut Cursor::new(png_with(&[
            (b"tEXt", b"a\0b"),
            (b"tEXt", b"c\0X"),
        ])))
        .unwrap();
        assert_eq!(png_lost_chunks(&source, &changed), ["tEXt"]);
    }

    #[test]
    fn jpeg_segments_stop_at_the_scan() {
        let mut bytes = vec![
            0xff, 0xd8, 0xff, 0xe1, 0, 4, b'h', b'i', 0xff, 0xfe, 0, 3, b'c',
        ];
        bytes.extend([0xff, 0xda, 0, 2, 1, 2, 3]);
        let segments = jpeg_segments(&mut Cursor::new(bytes)).unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].payload, b"hi");
        assert!(segments.iter().all(jpeg_is_metadata));
        assert!(!jpeg_has_app11(&segments));
        let with_c2pa = [0xff, 0xd8, 0xff, 0xeb, 0, 2, 0xff, 0xd9];
        assert!(jpeg_has_app11(
            &jpeg_segments(&mut Cursor::new(with_c2pa)).unwrap()
        ));
    }

    /// Counts the bytes handed out, to show a structure read skipped a payload instead of reading it.
    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        bytes_read: u64,
    }
    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.bytes_read += count as u64;
            Ok(count)
        }
    }
    impl Seek for CountingReader {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn png_headers_read_no_payload_but_gamma_and_chromaticities() {
        let big = vec![7u8; 1 << 20];
        let gamma = PNG_SRGB_GAMMA.to_be_bytes();
        let bytes = png_with(&[(b"tEXt", &big), (b"gAMA", &gamma), (b"IDAT", &[1])]);
        let mut reader = CountingReader {
            inner: Cursor::new(bytes),
            bytes_read: 0,
        };
        let layout = png_headers(&mut reader).unwrap();
        assert!(
            reader.bytes_read < 1_000,
            "read {} bytes",
            reader.bytes_read
        );
        assert_eq!(layout.chunks[1].length, 1 << 20);
        assert!(layout.chunks[1].data.is_empty());
        assert!(png_signaling_is_srgb(&layout));
    }

    #[test]
    fn png_payloads_over_the_budget_are_refused_before_they_are_read() {
        let big = vec![0u8; PAYLOAD_BUDGET_BYTES as usize + 1];
        let bytes = png_with(&[(b"tEXt", &big)]);
        let error = png_chunks(&mut Cursor::new(bytes)).unwrap_err();
        assert!(
            error.to_string().contains("larger than Flip reads"),
            "{error}"
        );
    }

    #[test]
    fn riff_payloads_are_budgeted_and_skippable() {
        let mut bytes = b"RIFF\0\0\0\0WAVE".to_vec();
        bytes.extend(b"fmt \x10\0\0\0");
        bytes.extend([1, 0, 2, 0, 0x44, 0xac, 0, 0, 0x10, 0xb1, 2, 0, 4, 0, 16, 0]);
        let size = PAYLOAD_BUDGET_BYTES as u32 + 1;
        bytes.extend(b"LIST");
        bytes.extend(size.to_le_bytes());
        bytes.extend(vec![0u8; size as usize]);
        bytes.push(0); // pad byte after the odd length
        let error = riff_chunks(&mut Cursor::new(&bytes), b"WAVE").unwrap_err();
        assert!(
            error.to_string().contains("larger than Flip reads"),
            "{error}"
        );
        let only_format =
            riff_chunks_where(&mut Cursor::new(&bytes), b"WAVE", |kind| kind == b"fmt ").unwrap();
        assert_eq!(only_format.len(), 2);
        assert_eq!(only_format[0].data.len(), 16);
        assert!(only_format[1].data.is_empty());
        assert_eq!(only_format[1].length, size);
    }

    /// A JPEG skeleton: SOI, `segments`, a scan whose data has a stuffed 0xff and a restart marker, EOI.
    fn jpeg_with(segments: &[(u8, &[u8])], after_eoi: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8];
        for (marker, payload) in segments {
            bytes.extend([0xff, *marker]);
            bytes.extend((payload.len() as u16 + 2).to_be_bytes());
            bytes.extend(*payload);
        }
        bytes.extend([0xff, 0xda, 0, 4, 1, 2]);
        bytes.extend([0x12, 0xff, 0x00, 0x34, 0xff, 0xd0, 0x56]);
        bytes.extend([0xff, 0xd9]);
        bytes.extend(after_eoi);
        bytes
    }

    #[test]
    fn jpeg_structure_finds_an_mpf_index_trailing_bytes_the_length_and_app11() {
        let walk = |bytes: &[u8]| jpeg_structure(&mut Cursor::new(bytes)).unwrap();
        let plain = jpeg_with(&[(0xe1, b"Exif\0\0"), (0xe2, b"ICC_PROFILE\0")], &[]);
        let found = walk(&plain);
        assert_eq!(found.primary_len as usize, plain.len());
        assert!(!found.has_mpf && !found.has_trailing_bytes && !found.has_app11);
        assert!(walk(&jpeg_with(&[(0xe2, b"MPF\0index")], &[])).has_mpf);
        assert!(!walk(&jpeg_with(&[(0xe2, b"MP")], &[])).has_mpf);
        let trailing = jpeg_with(&[], &[0xff, 0xd8, 0xff, 0xd9]);
        let found = walk(&trailing);
        assert!(found.has_trailing_bytes);
        assert_eq!(found.primary_len as usize, trailing.len() - 4);
        assert!(walk(&jpeg_with(&[(0xeb, b"JP\0\0")], &[])).has_app11);
    }

    #[test]
    fn riff_walk_pads_odd_chunks_and_tolerates_a_truncated_last_one() {
        let mut bytes = b"RIFF\0\0\0\0WAVE".to_vec();
        bytes.extend(b"fmt \x10\0\0\0");
        bytes.extend([1, 0, 2, 0, 0x44, 0xac, 0, 0, 0x10, 0xb1, 2, 0, 4, 0, 16, 0]);
        bytes.extend(b"JUNK\x03\0\0\0abc\0"); // odd length, one pad byte
        bytes.extend(b"data\xff\xff\xff\xff1234"); // streamed: size runs past the end
        let chunks = riff_chunks(&mut Cursor::new(bytes), b"WAVE").unwrap();
        let kinds: Vec<_> = chunks.iter().map(|chunk| chunk.kind).collect();
        assert_eq!(kinds, [*b"fmt ", *b"JUNK", *b"data"]);
        let format = wav_format(&chunks).unwrap();
        assert_eq!((format.tag, format.bits_per_sample), (WAV_FORMAT_PCM, 16));
    }

    #[test]
    fn wav_list_info_is_named_info_and_other_lists_stay_lists() {
        let chunks = [
            RiffChunk {
                kind: *b"LIST",
                length: 4,
                data: b"INFO".to_vec(),
            },
            RiffChunk {
                kind: *b"LIST",
                length: 4,
                data: b"adtl".to_vec(),
            },
        ];
        assert_eq!(wav_chunk_names(&chunks), [*b"INFO", *b"LIST"]);
    }

    #[test]
    fn flac_blocks_list_types_to_the_last_flag() {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend([FLAC_STREAMINFO, 0, 0, 2, 9, 9]);
        bytes.extend([FLAC_VORBIS_COMMENT, 0, 0, 0]);
        bytes.extend([FLAC_LAST_BLOCK_FLAG | 5, 0, 0, 1, 7]); // CUESHEET, last
        assert_eq!(
            flac_blocks(&mut Cursor::new(bytes)).unwrap(),
            [FLAC_STREAMINFO, FLAC_VORBIS_COMMENT, 5]
        );
    }
}
