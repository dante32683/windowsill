//! "Smaller, no loss": what a file is, read from its headers (`Facts`), and the move the preset makes with it
//! (`lossless_move`, the design's move table). The moves themselves are in `crate::lossless` and `media::lossless`.
use super::*;

/// What "Smaller, no loss" can do with a file (design, Smaller no loss, the move table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Move {
    /// Lossless WebP (`exact`), for an 8-bit PNG that carries only chunks WebP can keep.
    PngToWebp,
    /// oxipng level 2. `reductions` is off for a PNG whose `bKGD`, `sBIT`, or `hIST` chunk oxipng would drop
    /// when it changes the color type or bit depth.
    PngOptimize {
        reductions: bool,
    },
    /// Optimized Huffman tables and progressive scans on the same coefficients.
    JpegTranscode,
    WebpRecompress,
    WavToFlac,
    FlacRecompress,
    /// Every stream copied into the same container.
    Remux,
    /// No safe move; the reason is for the JSON result and the log.
    NoMove(&'static str),
}
impl Move {
    /// The format the result is written as, given the source's own format.
    pub fn format(self, source: Format) -> Format {
        match self {
            Self::PngToWebp => Format::Webp,
            Self::WavToFlac => Format::Flac,
            _ => source,
        }
    }
}

/// What a file is, read without decoding it (`read_facts`): everything `lossless_move` decides from.
/// A field means nothing for a type that doesn't have it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    pub width: u32,
    pub height: u32,
    /// PNG bits per channel, or a WAV's bits per sample.
    pub bit_depth: u8,
    /// An APNG or animated WebP.
    pub animated: bool,
    /// A PNG's chunk types, or a WAV's RIFF chunk types (`LIST` of type `INFO` as `INFO`).
    pub chunks: Vec<[u8; 4]>,
    /// A PNG's `gAMA` and `cHRM` chunks, if any, only restate sRGB.
    pub srgb_signaling_only: bool,
    pub sample_format: SampleFormat,
    /// A FLAC's metadata block types, in order.
    pub flac_blocks: Vec<u8>,
    /// A JPEG has an APP11 segment (JUMBF, where a C2PA manifest lives).
    pub jpeg_app11: bool,
    pub lossless_webp: bool,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SampleFormat {
    #[default]
    Unknown,
    Integer,
    Float,
}

/// WebP stores each side minus one in 14 bits, so 16,383 px is the longest (WebP container specification).
pub(super) const WEBP_MAX_SIDE_PIXELS: u32 = 16_383;
/// PNG chunks a lossless WebP can keep, or can do without: the critical ones, `tRNS` (it becomes alpha),
/// `iCCP` and `eXIf` (written as ICCP and EXIF), color signaling that only says sRGB (checked separately),
/// and `iDOT` (Apple's parallel-decode hint, not image data).
pub const PNG_CHUNKS_WEBP_KEEPS: [&[u8; 4]; 11] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"iCCP", b"eXIf", b"sRGB", b"gAMA", b"cHRM",
    b"iDOT",
];
/// Chunks oxipng's reductions drop when a reduction changes the color type or bit depth (its help text).
const PNG_CHUNKS_REDUCTIONS_DROP: [&[u8; 4]; 3] = [b"bKGD", b"sBIT", b"hIST"];
/// The C2PA content-credentials manifest chunk, which any recompression invalidates.
const PNG_C2PA_CHUNK: &[u8; 4] = b"caBX";
/// The RIFF chunks of a WAV that FLAC can carry or that carry nothing: format, fact, samples, INFO tags,
/// and `JUNK` padding.
const WAV_CHUNKS_FLAC_KEEPS: [&[u8; 4]; 5] = [b"fmt ", b"fact", b"data", b"INFO", b"JUNK"];
/// FLAC's encoder in ffmpeg writes 16-bit and 24-bit; 32-bit integer needs its experimental mode.
const WAV_FLAC_MAX_BITS: u8 = 24;

/// The move table of "Smaller, no loss" as a pure function of what the file is. `type_changes` is the
/// `typeChanges` setting: when it is `Never`, PNG stays PNG and a WAV gets no move.
pub fn lossless_move(
    detection: &Detection,
    facts: &Facts,
    type_changes: crate::settings::TypeChanges,
) -> Move {
    use crate::chunks::{
        FLAC_PADDING, FLAC_PICTURE, FLAC_SEEKTABLE, FLAC_STREAMINFO, FLAC_VORBIS_COMMENT,
    };
    let may_change_type = type_changes == crate::settings::TypeChanges::Everywhere;
    match detection.source.as_str() {
        "png" => {
            if facts.animated {
                return Move::NoMove("animated PNG");
            }
            let has = |kind: &[u8; 4]| facts.chunks.contains(kind);
            if has(PNG_C2PA_CHUNK) {
                return Move::NoMove(
                    "the PNG carries a C2PA manifest, which recompression invalidates",
                );
            }
            let webp_ok = may_change_type
                && facts.bit_depth <= 8
                && facts.width <= WEBP_MAX_SIDE_PIXELS
                && facts.height <= WEBP_MAX_SIDE_PIXELS
                && facts.srgb_signaling_only
                && facts
                    .chunks
                    .iter()
                    .all(|kind| PNG_CHUNKS_WEBP_KEEPS.contains(&kind));
            if webp_ok {
                Move::PngToWebp
            } else {
                Move::PngOptimize {
                    reductions: !PNG_CHUNKS_REDUCTIONS_DROP.iter().any(|kind| has(kind)),
                }
            }
        }
        "jpg" if facts.jpeg_app11 => Move::NoMove(
            "the JPEG carries an APP11 (JUMBF) segment, which recompression invalidates",
        ),
        "jpg" => Move::JpegTranscode,
        "webp" if facts.animated => Move::NoMove("animated WebP"),
        "webp" if !facts.lossless_webp => Move::NoMove("lossy WebP"),
        "webp" => Move::WebpRecompress,
        "wav" => {
            if facts.sample_format != SampleFormat::Integer {
                Move::NoMove("float or unknown WAV samples")
            } else if facts.bit_depth > WAV_FLAC_MAX_BITS {
                Move::NoMove("WAV samples wider than 24 bits")
            } else if facts
                .chunks
                .iter()
                .any(|kind| !WAV_CHUNKS_FLAC_KEEPS.contains(&kind))
            {
                Move::NoMove("the WAV has a chunk FLAC has no place for")
            } else if !may_change_type {
                Move::NoMove("type changes are off")
            } else {
                Move::WavToFlac
            }
        }
        "flac" => {
            let plain = [
                FLAC_STREAMINFO,
                FLAC_PADDING,
                FLAC_SEEKTABLE,
                FLAC_VORBIS_COMMENT,
                FLAC_PICTURE,
            ];
            if facts.flac_blocks.iter().all(|block| plain.contains(block)) {
                Move::FlacRecompress
            } else {
                Move::NoMove("the FLAC has a CUESHEET or APPLICATION block ffmpeg doesn't carry")
            }
        }
        "mp4" | "mov" | "mkv" | "webm" => Move::Remux,
        _ => Move::NoMove("no lossless move for this type"),
    }
}

/// A lossless candidate must save at least this share of the original (design, Results a preset can have).
const LOSSLESS_MIN_SAVING_PERCENT: u64 = 1;
/// ... and this many bytes, one NTFS cluster: below it the space on disk doesn't change.
const LOSSLESS_MIN_SAVING_BYTES: u64 = 4096;

/// Whether a lossless candidate of `candidate` bytes saves enough over an original of `original` bytes.
pub fn lossless_saving_enough(original: u64, candidate: u64) -> bool {
    let saving = original.saturating_sub(candidate);
    saving >= LOSSLESS_MIN_SAVING_BYTES && saving * 100 >= original * LOSSLESS_MIN_SAVING_PERCENT
}

/// Reads `Facts` from `path` for a file `detect` classified. Reads headers only and skips pixel and sample
/// data, so it starts no codec. The facts of a type with no lossless move are empty.
pub fn read_facts(path: &Path, detection: &Detection) -> Result<Facts> {
    use crate::chunks;
    let mut file = BufReader::new(File::open(path)?);
    let mut facts = Facts::default();
    match detection.source.as_str() {
        "png" => {
            let layout = chunks::png_headers(&mut file)?;
            facts.width = layout.width;
            facts.height = layout.height;
            facts.bit_depth = layout.bit_depth;
            facts.animated = layout.has(b"acTL");
            facts.srgb_signaling_only = chunks::png_signaling_is_srgb(&layout);
            facts.chunks = layout.chunks.iter().map(|chunk| chunk.kind).collect();
        }
        "jpg" => {
            let found = chunks::jpeg_structure(&mut file)?;
            facts.jpeg_app11 = found.has_app11;
        }
        "webp" => {
            let found = chunks::riff_chunks_where(&mut file, b"WEBP", |kind| kind == b"VP8X")?;
            (facts.lossless_webp, facts.animated) = chunks::webp_kind(&found);
        }
        "wav" => {
            let found = chunks::riff_chunks_where(&mut file, b"WAVE", |kind| {
                matches!(kind, b"fmt " | b"LIST")
            })?;
            let format = chunks::wav_format(&found)?;
            facts.sample_format = match format.tag {
                chunks::WAV_FORMAT_PCM => SampleFormat::Integer,
                chunks::WAV_FORMAT_FLOAT => SampleFormat::Float,
                _ => SampleFormat::Unknown,
            };
            facts.bit_depth = u8::try_from(format.bits_per_sample).unwrap_or(u8::MAX);
            facts.chunks = chunks::wav_chunk_names(&found);
        }
        "flac" => facts.flac_blocks = chunks::flac_blocks(&mut file)?,
        _ => {}
    }
    Ok(facts)
}

/// The move for `path`; a file whose structure can't be read has none.
pub fn choose_lossless(
    path: &Path,
    detection: &Detection,
    type_changes: crate::settings::TypeChanges,
) -> Move {
    match read_facts(path, detection) {
        Ok(facts) => lossless_move(detection, &facts, type_changes),
        Err(_) => Move::NoMove("couldn't read the file's structure"),
    }
}

/// The move and the format its result is written as, for `path`. The batch preflight uses the format as the
/// plan's target, so a PNG that becomes a WebP plans as `png -> webp`.
pub fn plan_lossless(
    path: &Path,
    type_changes: crate::settings::TypeChanges,
) -> Result<(Move, Format)> {
    let detection = detect(path)?;
    let source: Format = detection.source.parse()?;
    let found = choose_lossless(path, &detection, type_changes);
    Ok((found, found.format(source)))
}
