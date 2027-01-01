use crate::jpeg_quality::{JpegSource, Subsampling};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    str::FromStr,
};

// Read-only detection bound documented in apps/flip/docs/design.md.
const SIGNATURE_READ_LIMIT_BYTES: usize = 4096;
// ISO/IEC 14496-12: a box header is size + FourCC; ftyp adds major brand and
// minor version before its compatible-brand list. Brands are FourCC values.
const BMFF_BOX_SIZE_OFFSET: usize = 0;
const BMFF_BOX_TYPE_OFFSET: usize = 4;
const BMFF_MAJOR_BRAND_OFFSET: usize = 8;
const BMFF_BRAND_BYTES: usize = 4;
const BMFF_FTYP_HEADER_BYTES: usize = 16;
// RIFF stores a four-byte size before its form-type FourCC.
const RIFF_FORM_TYPE_OFFSET: usize = 8;

// Existing graphics classifier policy, summarized in apps/flip/docs/design.md.
// The summed-RGB delta cutoffs define what counts as a sharp edge and flat neighbor.
#[cfg(feature = "engine")]
const GRAPHICS_SAMPLE_PIXEL_LIMIT: u64 = 16_384;
#[cfg(feature = "engine")]
const GRAPHICS_MAX_DISTINCT_COLORS: usize = 256;
#[cfg(feature = "engine")]
const GRAPHICS_SHARP_EDGE_DELTA_MIN: u16 = 180;
#[cfg(feature = "engine")]
const GRAPHICS_FLAT_NEIGHBOR_DELTA_MAX: u16 = 12;
#[cfg(feature = "engine")]
const GRAPHICS_PERCENT_SCALE: usize = 100;
#[cfg(feature = "engine")]
const GRAPHICS_PER_MILLE_SCALE: usize = 1_000;
#[cfg(feature = "engine")]
const GRAPHICS_MIN_EDGE_PERCENT: usize = 12;
#[cfg(feature = "engine")]
const GRAPHICS_MIN_FLAT_PERCENT: usize = 60;
#[cfg(feature = "engine")]
const GRAPHICS_MIN_SPARSE_EDGE_PER_MILLE: usize = 5;

// GIF89a spec: the logical screen descriptor is 7 bytes after the 6-byte header,
// and its packed byte (offset 4 within it) holds the global color table flag (0x80)
// and size (0x07). An image descriptor is 9 bytes after its separator; its last
// byte is the packed byte with the same local color table fields.
const GIF_HEADER_BYTES: i64 = 6;
const GIF_SCREEN_PACKED_OFFSET: i64 = 4;
const GIF_SCREEN_DESCRIPTOR_BYTES: i64 = 7;
const GIF_IMAGE_PACKED_OFFSET: i64 = 8;
const GIF_COLOR_TABLE_FLAG: u8 = 0x80;
const GIF_COLOR_TABLE_SIZE_MASK: u8 = 0x07;
const GIF_EXTENSION_INTRODUCER: u8 = 0x21;
const GIF_IMAGE_SEPARATOR: u8 = 0x2c;

// Preset values mirror the table in apps/flip/docs/design.md. The owner’s
// JPEG and WebP choices come from a blind side-by-side test in November 2026.
const PHOTO_JPEG_NORMAL_QUALITY: u8 = 90;
const PHOTO_JPEG_SMALLER_QUALITY: u8 = 80;
const GRAPHICS_JPEG_QUALITY: u8 = 95;
const PHOTO_WEBP_NORMAL_QUALITY: f32 = 95.0;
const PHOTO_WEBP_SMALLER_QUALITY: f32 = 90.0;
// Each is the lowest 4:4:4 AOM quality (speed 6) whose RGB PSNR is within 0.5 dB of the old
// zenavif preset on both synthetic sizes: docs/validation.md, "AVIF quality calibration".
// Normal matches old q90 (q93 misses the bound); Smaller matches old q80 (q86 misses it).
const AVIF_NORMAL_QUALITY: u8 = 94;
const AVIF_SMALLER_QUALITY: u8 = 87;
const SMALLER_MAX_SIDE_PIXELS: u32 = 2560;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "engine", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Webp,
    Jpg,
    Png,
    Avif,
    Gif,
    Mp4,
    Mov,
    Webm,
    Mkv,
    Mp3,
    M4a,
    Wav,
    Flac,
    Opus,
    Txt,
    Html,
    Md,
}
impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Webp => "webp",
            Self::Jpg => "jpg",
            Self::Png => "png",
            Self::Avif => "avif",
            Self::Gif => "gif",
            Self::Mp4 => "mp4",
            Self::Mov => "mov",
            Self::Webm => "webm",
            Self::Mkv => "mkv",
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Wav => "wav",
            Self::Flac => "flac",
            Self::Opus => "opus",
            Self::Txt => "txt",
            Self::Html => "html",
            Self::Md => "md",
        }
    }
    pub fn is_image(self) -> bool {
        matches!(
            self,
            Self::Webp | Self::Jpg | Self::Png | Self::Avif | Self::Gif
        )
    }
    pub fn is_video(self) -> bool {
        matches!(self, Self::Mp4 | Self::Mov | Self::Webm | Self::Mkv)
    }
    pub fn is_audio(self) -> bool {
        matches!(
            self,
            Self::Mp3 | Self::M4a | Self::Wav | Self::Flac | Self::Opus
        )
    }
}
impl FromStr for Format {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let candidate = if s.eq_ignore_ascii_case("jpeg") {
            "jpg".to_owned()
        } else {
            s.to_ascii_lowercase()
        };
        SUPPORTED_FORMATS
            .iter()
            .copied()
            .find(|format| format.extension() == candidate)
            .ok_or_else(|| anyhow::anyhow!("unsupported format: {candidate}"))
    }
}

const SUPPORTED_FORMATS: &[Format] = &[
    Format::Webp,
    Format::Jpg,
    Format::Png,
    Format::Avif,
    Format::Gif,
    Format::Mp4,
    Format::Mov,
    Format::Webm,
    Format::Mkv,
    Format::Mp3,
    Format::M4a,
    Format::Wav,
    Format::Flac,
    Format::Opus,
    Format::Txt,
    Format::Html,
    Format::Md,
];
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "engine", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    #[default]
    Normal,
    Smaller,
    /// "Smaller, no loss": decoded pixels or samples stay identical and nothing the file carried is
    /// dropped. The move is chosen per file by `lossless_move`; a file with no safe move is `Unchanged`.
    Lossless,
    /// "Smallest, near-identical": the most savings that pass the perceptual check, GPS removed, nothing
    /// resized (apps/flip/docs/design.md, Smart presets). Images only until the video phase; needs the
    /// `presets` feature, and stays out of the Explorer menu until the flip test is recorded.
    Smallest,
    /// A 2048 px JPEG or a size-budgeted H.264 MP4, saved beside the original.
    Sharing,
    /// "Remove location and camera info": the file rewritten in place with that metadata gone and the
    /// picture bytes untouched (`strip`). Not a size preset, but it runs through the same replacement path.
    Strip,
    /// "Remove audio": a video's own container with every audio track gone and the picture copied unchanged,
    /// saved beside the original (`media::lossless::without_audio`).
    Mute,
}
impl Preset {
    /// The new file beside `input` that a preset saves when it leaves the original as it is, before numbering.
    pub fn output_beside(self, input: &Path, target: Format) -> Option<PathBuf> {
        match self {
            Self::Sharing => Some(sharing_name(input, target)),
            Self::Mute => Some(sharing::beside_name(input, "no audio", target)),
            _ => None,
        }
    }
    /// Whether the result is a new file beside the original, which stays as it is.
    pub fn saves_beside(self) -> bool {
        matches!(self, Self::Sharing | Self::Mute)
    }
}
/// A size preset's standing for one file, as `flip targets` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PresetInfo {
    pub preset: Preset,
    /// The by-eye check the design asks for isn't recorded yet, so the Explorer
    /// menu doesn't list it; the engine and CLI run it.
    pub experimental: bool,
}
/// The size presets that act on a detected file. "Smallest" acts on still images (HEIC has no row in
/// the design's table) and videos. Images left experimental with the flip test of the 85 threshold
/// (2026-11-23); video stays experimental until its by-eye check of the VMAF threshold.
pub fn presets(d: &Detection) -> Vec<PresetInfo> {
    let mut list = Vec::new();
    if matches!(d.kind, Kind::Image | Kind::Video) && !d.animated {
        list.push(PresetInfo {
            preset: Preset::Smallest,
            experimental: d.kind == Kind::Video,
        });
    }
    if matches!(d.kind, Kind::Image | Kind::Heic | Kind::Video) && !d.animated {
        list.push(PresetInfo {
            preset: Preset::Sharing,
            experimental: true,
        });
    }
    list
}
mod lossless;
pub use lossless::*;
mod jpeg_match;
mod sharing;
pub use sharing::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Image,
    Heic,
    Video,
    Audio,
    Markdown,
    Text,
}
#[derive(Debug, Clone, Serialize)]
pub struct Detection {
    pub kind: Kind,
    pub source: String,
    /// A GIF with more than one frame. Always false for other sources.
    pub animated: bool,
}

/// Walks GIF blocks, skipping data by length, and stops at the second image
/// descriptor. No pixel data is decoded. Malformed or truncated files count as
/// static, so they only lose the "More formats" entries.
fn gif_is_animated(path: &Path) -> bool {
    fn skip_sub_blocks(file: &mut BufReader<File>) -> std::io::Result<()> {
        loop {
            let mut len = [0u8; 1];
            file.read_exact(&mut len)?;
            if len[0] == 0 {
                return Ok(());
            }
            file.seek_relative(i64::from(len[0]))?;
        }
    }
    fn color_table_bytes(packed: u8) -> i64 {
        // A table holds 2^(size+1) RGB entries of 3 bytes.
        3 << ((packed & GIF_COLOR_TABLE_SIZE_MASK) + 1)
    }
    fn scan(path: &Path) -> std::io::Result<bool> {
        let mut file = BufReader::new(File::open(path)?);
        file.seek_relative(GIF_HEADER_BYTES + GIF_SCREEN_PACKED_OFFSET)?;
        let mut packed = [0u8; 1];
        file.read_exact(&mut packed)?;
        file.seek_relative(GIF_SCREEN_DESCRIPTOR_BYTES - GIF_SCREEN_PACKED_OFFSET - 1)?;
        if packed[0] & GIF_COLOR_TABLE_FLAG != 0 {
            file.seek_relative(color_table_bytes(packed[0]))?;
        }
        let mut images = 0;
        loop {
            let mut block = [0u8; 1];
            file.read_exact(&mut block)?;
            match block[0] {
                GIF_EXTENSION_INTRODUCER => {
                    file.seek_relative(1)?; // extension label
                    skip_sub_blocks(&mut file)?;
                }
                GIF_IMAGE_SEPARATOR => {
                    images += 1;
                    if images == 2 {
                        return Ok(true);
                    }
                    file.seek_relative(GIF_IMAGE_PACKED_OFFSET)?;
                    file.read_exact(&mut packed)?;
                    if packed[0] & GIF_COLOR_TABLE_FLAG != 0 {
                        file.seek_relative(color_table_bytes(packed[0]))?;
                    }
                    file.seek_relative(1)?; // LZW minimum code size
                    skip_sub_blocks(&mut file)?;
                }
                _ => return Ok(false), // trailer (0x3b) or garbage
            }
        }
    }
    scan(path).unwrap_or(false)
}

// ISO BMFF ftyp: size, type, major brand, minor version, then aligned compatible
// brands. Do not scan overlapping bytes or treat the minor version as a brand.
fn image_brand(header: &[u8]) -> Result<Option<&'static str>> {
    ensure!(
        header.len() >= BMFF_FTYP_HEADER_BYTES,
        "truncated ftyp header"
    );
    let size = u32::from_be_bytes(
        header[BMFF_BOX_SIZE_OFFSET..BMFF_BOX_TYPE_OFFSET]
            .try_into()
            .unwrap(),
    ) as usize;
    ensure!(
        size >= BMFF_FTYP_HEADER_BYTES
            && size <= header.len()
            && (size - BMFF_FTYP_HEADER_BYTES).is_multiple_of(BMFF_BRAND_BYTES),
        "unsupported or truncated ftyp box"
    );
    let major_brand_end = BMFF_MAJOR_BRAND_OFFSET + BMFF_BRAND_BYTES;
    let brands: Vec<_> = std::iter::once(&header[BMFF_MAJOR_BRAND_OFFSET..major_brand_end])
        .chain(
            header[BMFF_FTYP_HEADER_BYTES..size]
                .as_chunks::<BMFF_BRAND_BYTES>()
                .0
                .iter()
                .map(|brand| brand.as_slice()),
        )
        .collect();
    ensure!(
        !brands
            .iter()
            .any(|brand| matches!(*brand, b"avis" | b"msf1" | b"hevc" | b"hevx")),
        "image sequences need animation-preserving conversion"
    );
    if brands.contains(&b"avif".as_slice()) {
        Ok(Some("avif"))
    } else if brands
        .iter()
        .any(|brand| matches!(*brand, b"heic" | b"heix"))
    {
        Ok(Some("heic"))
    } else {
        ensure!(
            !brands.contains(&b"mif1".as_slice()),
            "unsupported HEIF image codec"
        );
        Ok(None)
    }
}

/// Reads at most `SIGNATURE_READ_LIMIT_BYTES`. This path never starts a codec or ffprobe.
pub fn detect(path: &Path) -> Result<Detection> {
    let mut head = [0u8; SIGNATURE_READ_LIMIT_BYTES];
    let n = File::open(path)?.read(&mut head)?;
    let h = &head[..n];
    let ext = path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let source = if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if h.starts_with(b"\xff\xd8\xff") {
        "jpg"
    } else if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        "gif"
    } else if h.starts_with(b"BM") {
        "bmp"
    } else if h.starts_with(b"II*\0") || h.starts_with(b"MM\0*") {
        "tiff"
    } else if h.starts_with(b"RIFF")
        && h.get(RIFF_FORM_TYPE_OFFSET..RIFF_FORM_TYPE_OFFSET + BMFF_BRAND_BYTES) == Some(b"WEBP")
    {
        "webp"
    } else if h.starts_with(b"RIFF")
        && h.get(RIFF_FORM_TYPE_OFFSET..RIFF_FORM_TYPE_OFFSET + BMFF_BRAND_BYTES) == Some(b"WAVE")
    {
        "wav"
    } else if h.get(BMFF_BOX_TYPE_OFFSET..BMFF_BOX_TYPE_OFFSET + BMFF_BRAND_BYTES) == Some(b"ftyp")
    {
        if let Some(image) = image_brand(h)? {
            image
        } else if ext == "m4a" {
            "m4a"
        } else if ext == "mov" {
            "mov"
        } else {
            "mp4"
        }
    } else if h.starts_with(b"\x1aE\xdf\xa3") {
        if ext == "webm" { "webm" } else { "mkv" }
    } else if h.starts_with(b"fLaC") {
        "flac"
    } else if h.starts_with(b"OggS") {
        if h.windows(b"OpusHead".len()).any(|x| x == b"OpusHead") {
            "opus"
        } else {
            "ogg"
        }
    } else if h.starts_with(b"ID3") || (h.len() > 1 && h[0] == 255 && h[1] & 0xe0 == 0xe0) {
        "mp3"
    } else if matches!(ext.as_str(), "md" | "markdown" | "txt") {
        // The prefix may end inside a UTF-8 codepoint. Full validation happens at conversion.
        if h.contains(&0) {
            bail!("text contains NUL bytes");
        }
        if ext == "txt" { "txt" } else { "md" }
    } else {
        bail!("unrecognized file type: {}", path.display());
    };
    let kind = match source {
        "heic" => Kind::Heic,
        "png" | "jpg" | "gif" | "bmp" | "tiff" | "webp" | "avif" => Kind::Image,
        "mp4" | "mov" | "webm" | "mkv" => Kind::Video,
        "md" => Kind::Markdown,
        "txt" => Kind::Text,
        _ => Kind::Audio,
    };
    Ok(Detection {
        kind,
        source: source.into(),
        animated: source == "gif" && gif_is_animated(path),
    })
}
pub fn targets(d: &Detection) -> Vec<Format> {
    use Format::*;
    match d.kind {
        Kind::Image | Kind::Heic => vec![Webp, Jpg, Png, Avif, Gif],
        Kind::Video => vec![Mp4, Mov, Webm, Mkv],
        Kind::Audio => vec![Mp3, M4a, Wav, Flac, Opus],
        Kind::Markdown => vec![Txt, Html],
        Kind::Text => vec![Md],
    }
}
/// Possible but lossy conversions (the "More formats" menu). They are always
/// saved beside the original and never replace it (apps/flip/docs/design.md).
/// Reads only the detection, so the Explorer DLL can call it.
pub fn more_targets(d: &Detection) -> Vec<Format> {
    use Format::*;
    match d.kind {
        // M4A and Opus stay audio-to-audio targets but aren't offered from video, to keep its menu short
        // (chosen 2026-11-15): MP3, WAV, and FLAC cover nearly everyone, and Opus doesn't open everywhere.
        Kind::Video => vec![Mp3, Wav, Flac, Gif],
        Kind::Image if d.animated => vec![Mp4, Webm],
        _ => Vec::new(),
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub input: std::path::PathBuf,
    pub output: std::path::PathBuf,
    pub detection: Detection,
    pub target: Format,
    pub preset: Preset,
    /// A "More formats" conversion: `output` is a new file beside `input`.
    pub more: bool,
}
/// Detects `input` and checks that `target` is one of its targets or "More formats" targets.
/// Returns the canonical input path, its detection, and whether the target is a "More formats" one.
fn resolve(input: &Path, target: Format) -> Result<(PathBuf, Detection, bool)> {
    let input = std::fs::canonicalize(input)?;
    let detection = detect(&input)?;
    let more = more_targets(&detection).contains(&target);
    if !more && !targets(&detection).contains(&target) {
        bail!(
            "{} cannot convert to {}",
            detection.source,
            target.extension()
        );
    }
    Ok((input, detection, more))
}
/// Plans a conversion in place: `output` is the name the result would like, beside `input`. A name that
/// is taken is not an error and is not checked here: `undo::commit` and `undo::commit_added` give the file
/// the first free `name (2).ext`, `name (3).ext`, ... when they publish it, so the choice cannot race
/// (see `numbered_name`). `output` equals `input` only for a recompression, which replaces the input.
pub fn plan(input: &Path, target: Format, preset: Preset) -> Result<Plan> {
    if preset == Preset::Sharing {
        let plan = plan_sharing(input)?;
        ensure!(
            plan.target == target,
            "the sharing preset writes {} for this file",
            plan.target.extension()
        );
        return Ok(plan);
    }
    let (input, detection, more) = resolve(input, target)?;
    // Recompression keeps the exact source name, including an uppercase suffix.
    // Otherwise Windows would mistake photo.JPG itself for a colliding photo.jpg.
    let recompress = input
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(target.extension()));
    if preset == Preset::Strip {
        ensure!(
            can_remove_info(&detection) && !more && detection.source == target.extension(),
            "location and camera info can be removed from a JPEG, PNG, or WebP file only"
        );
    }
    if preset == Preset::Mute
        && let Some(output) = preset.output_beside(&input, target)
    {
        ensure!(
            can_remove_audio(&detection) && !more && detection.source == target.extension(),
            "audio can be removed from an MP4, MOV, MKV, or WebM video only"
        );
        return Ok(Plan {
            output,
            input,
            detection,
            target,
            preset,
            more,
        });
    }
    // A "more" output is always a new file, so even the input's own name counts as taken.
    let output = if (recompress || preset == Preset::Strip) && !more {
        input.clone()
    } else {
        input.with_extension(target.extension())
    };
    Ok(Plan {
        input,
        output,
        detection,
        target,
        preset,
        more,
    })
}
/// The highest number a clashing output name may take, as in `photo (999).jpg`. Past it the conversion
/// fails instead of scanning on: 999 files with one stem in one folder means something is wrong.
pub const MAX_NAME_NUMBER: u32 = 999;
/// `path` with Explorer's numbering for a new item whose name is taken: a space and the number in
/// parentheses before the extension (`photo.jpg` becomes `photo (2).jpg`). Number 1 is `path` itself.
pub fn numbered_name(path: &Path, number: u32) -> PathBuf {
    if number <= 1 {
        return path.to_path_buf();
    }
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(" ({number})"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}
/// Plans a conversion that writes a new copy named `<input stem>.<ext>` in `out_dir` and
/// never touches the input (`Engine::convert_copy`). Unlike `plan`, a taken name in `out_dir` is an
/// error, not numbered: the copy folder is the caller's own, per job. The input's folder is never used.
/// `Plan::more` still says whether the target is a "More formats" one.
pub fn plan_copy(input: &Path, target: Format, preset: Preset, out_dir: &Path) -> Result<Plan> {
    ensure!(
        !preset.saves_beside() && preset != Preset::Strip,
        "this preset works on the file itself or saves beside it; use convert"
    );
    let (input, detection, more) = resolve(input, target)?;
    // Append the extension to the whole stem: `with_extension` would eat the end of "v1.2".
    let mut name = input
        .file_stem()
        .context("input has no file name")?
        .to_os_string();
    name.push(".");
    name.push(target.extension());
    let output = out_dir.join(name);
    if output.exists() {
        bail!("destination already exists: {}", output.display());
    }
    Ok(Plan {
        input,
        output,
        detection,
        target,
        preset,
        more,
    })
}

/// What a selection of files can be converted to, decided from `Detection`s alone.
/// Explorer's menu and Stash's "Paste as" menu share it.
#[derive(Clone, Debug, Default)]
pub struct Availability {
    pub targets: Vec<Format>,
    pub more: Vec<Format>,
    /// "Smaller": recompress in the file's own format at the Smaller preset.
    pub smaller: bool,
    /// "Remove location and camera info": a JPEG, PNG, or WebP.
    pub strip: bool,
    /// "Remove audio": a video. The menu can't open files, so a silent one is offered it too.
    pub mute: bool,
    pub undo: bool,
}

/// At most this many files of a selection are inspected for the shared targets.
pub const SAMPLE_LIMIT: usize = 32;

/// The formats every set has in common, in the engine's order. `undo` is true if any set has it.
pub fn intersect(sets: impl IntoIterator<Item = Availability>) -> Availability {
    let mut sets = sets.into_iter();
    let Some(mut common) = sets.next() else {
        return Availability::default();
    };
    for next in sets {
        common.targets.retain(|f| next.targets.contains(f));
        common.more.retain(|f| next.more.contains(f));
        common.smaller &= next.smaller;
        common.strip &= next.strip;
        common.mute &= next.mute;
        common.undo |= next.undo;
    }
    common
}

/// What one detected file can become.
pub fn availability(d: Detection) -> Availability {
    let targets = targets(&d);
    let smaller = d
        .source
        .parse::<Format>()
        .is_ok_and(|f| targets.contains(&f));
    Availability {
        targets,
        more: more_targets(&d),
        smaller,
        strip: can_remove_info(&d),
        mute: can_remove_audio(&d),
        undo: false,
    }
}

/// Whether "Remove location and camera info" works on this file's format (`strip` writes these three).
pub fn can_remove_info(d: &Detection) -> bool {
    matches!(d.source.as_str(), "jpg" | "png" | "webp")
}

/// Whether "Remove audio" works on this file: a video in a container Flip writes.
pub fn can_remove_audio(d: &Detection) -> bool {
    d.kind == Kind::Video && matches!(d.source.as_str(), "mp4" | "mov" | "mkv" | "webm")
}

/// A detection from the extension alone, without opening the file. Animation needs the
/// contents, so a guess is never animated. None for an extension Flip doesn't handle.
pub fn guess_detection(path: &Path) -> Option<Detection> {
    let source = path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = match source.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "avif" => Kind::Image,
        "heic" | "heif" => Kind::Heic,
        "mp4" | "mov" | "webm" | "mkv" => Kind::Video,
        "mp3" | "m4a" | "wav" | "flac" | "opus" | "ogg" => Kind::Audio,
        "md" | "markdown" => Kind::Markdown,
        "txt" => Kind::Text,
        _ => return None,
    };
    Some(Detection {
        kind,
        source,
        animated: false,
    })
}

/// Guesses, from extensions alone, what a selection can become: the formats common to the
/// first `SAMPLE_LIMIT` files. Opens no file, so it is safe while a bounded probe is pending.
pub fn guess(paths: &[PathBuf]) -> Availability {
    intersect(
        paths
            .iter()
            .take(SAMPLE_LIMIT)
            .map(|path| guess_detection(path).map(availability).unwrap_or_default()),
    )
}
/// The encoder settings an image conversion uses, from the input-class table in
/// apps/flip/docs/design.md.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ImagePreset {
    pub jpeg_quality: u8,
    pub jpeg_subsampling: Subsampling,
    pub webp_quality: f32,
    pub webp_lossless: bool,
    /// On libheif's 0 to 100 scale (aom's quantizer underneath).
    pub avif_quality: u8,
    /// 4:2:0 or 4:4:4 (`heif::encode_avif`).
    pub avif_subsampling: Subsampling,
    pub max_side: Option<u32>,
    pub drop_gps: bool,
}
/// The settings for one image. `jpeg` is what a JPEG source's headers say (`jpeg_quality::read`; None
/// for any other source or a JPEG without an estimate): a plain conversion, normal or smaller, matches
/// it, with the fixed values as the ceiling (`jpeg_match`). The sharing preset keeps its fixed values.
pub fn image_preset(graphics: bool, preset: Preset, jpeg: Option<&JpegSource>) -> ImagePreset {
    let small = matches!(preset, Preset::Smaller | Preset::Sharing);
    let mut settings = ImagePreset {
        jpeg_quality: if graphics {
            GRAPHICS_JPEG_QUALITY
        } else if small {
            PHOTO_JPEG_SMALLER_QUALITY
        } else {
            PHOTO_JPEG_NORMAL_QUALITY
        },
        jpeg_subsampling: Subsampling::S444,
        webp_quality: if small {
            PHOTO_WEBP_SMALLER_QUALITY
        } else {
            PHOTO_WEBP_NORMAL_QUALITY
        },
        webp_lossless: graphics,
        avif_quality: if small {
            AVIF_SMALLER_QUALITY
        } else {
            AVIF_NORMAL_QUALITY
        },
        avif_subsampling: Subsampling::S444,
        max_side: if preset == Preset::Sharing {
            Some(SHARING_IMAGE_MAX_SIDE)
        } else {
            small.then_some(SMALLER_MAX_SIDE_PIXELS)
        },
        drop_gps: small,
    };
    // A JPEG decodes as a photo, never graphics; the check keeps graphics' lossless WebP regardless.
    if let Some(source) =
        jpeg.filter(|_| !graphics && matches!(preset, Preset::Normal | Preset::Smaller))
    {
        let matched = jpeg_match::matched(source);
        settings.jpeg_quality = settings.jpeg_quality.min(matched.jpeg);
        settings.jpeg_subsampling = source.subsampling;
        settings.webp_quality = settings.webp_quality.min(f32::from(matched.webp));
        settings.avif_quality = settings.avif_quality.min(matched.avif);
        if source.subsampling == Subsampling::S420 {
            settings.avif_subsampling = Subsampling::S420;
        }
    }
    settings
}
/// Lossless source only: sample <= 16K pixels. Few colors, dense sharp edges,
/// or sparse text edges over a mostly solid background indicate graphics.
#[cfg(feature = "engine")]
pub fn is_graphics<I>(source: &str, image: &I) -> bool
where
    I: image::GenericImageView,
    I::Pixel: image::Pixel<Subpixel = u8>,
{
    use image::Pixel;
    if !matches!(source, "png" | "bmp" | "tiff" | "gif" | "webp-lossless") {
        return false;
    }
    let stride = (image.width() as u64 * image.height() as u64)
        .div_ceil(GRAPHICS_SAMPLE_PIXEL_LIMIT)
        .max(1) as usize;
    let mut colors = std::collections::HashSet::new();
    let mut edges = 0;
    let mut flat = 0;
    let mut count = 0;
    for index in (0..u64::from(image.width()) * u64::from(image.height())).step_by(stride) {
        let x = (index % u64::from(image.width())) as u32;
        let y = (index / u64::from(image.width())) as u32;
        let p = image.get_pixel(x, y).to_rgb();
        if colors.len() <= GRAPHICS_MAX_DISTINCT_COLORS {
            colors.insert(p.0);
        }
        if x > 0 && x + 1 < image.width() {
            let l = image.get_pixel(x - 1, y).to_rgb();
            let r = image.get_pixel(x + 1, y).to_rgb();
            let delta = |a: &image::Rgb<u8>, b: &image::Rgb<u8>| -> u16 {
                a.0.iter().zip(b.0).map(|(a, b)| a.abs_diff(b) as u16).sum()
            };
            if delta(&p, &l) > GRAPHICS_SHARP_EDGE_DELTA_MIN
                && delta(&p, &r) < GRAPHICS_FLAT_NEIGHBOR_DELTA_MAX
            {
                edges += 1;
            }
            if p == l && p == r {
                flat += 1;
            }
            count += 1;
        }
    }
    colors.len() <= GRAPHICS_MAX_DISTINCT_COLORS
        || (count > 0
            && (edges * GRAPHICS_PERCENT_SCALE >= count * GRAPHICS_MIN_EDGE_PERCENT
                || (flat * GRAPHICS_PERCENT_SCALE >= count * GRAPHICS_MIN_FLAT_PERCENT
                    && edges * GRAPHICS_PER_MILLE_SCALE
                        >= count * GRAPHICS_MIN_SPARSE_EDGE_PER_MILLE)))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod lossless_tests;
