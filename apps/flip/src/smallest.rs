//! "Smallest, near-identical" for images: the most savings that still pass the SSIMULACRA2 check, with
//! GPS removed and nothing resized. One round is a full encode, a decode of the result, and a tile score
//! (`metric`); `search` picks the qualities; `learned` remembers where to start. Design:
//! apps/flip/docs/design.md, "Smallest, near-identical" and "Images: the search".
#[path = "smallest_preserve.rs"]
mod preserve;

use crate::jpeg_quality::{self, Subsampling};
use crate::{
    images::{self, EncodeOptions},
    learned, metadata, metric,
    plan::{self, Format, Plan},
    search::{self, Limits, Round, Step},
};
use anyhow::{Context, Result, ensure};
use image::GenericImageView;
use serde::Serialize;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

/// The card's and CLI's answer when the original is kept (design: "Results a preset can have").
pub const UNCHANGED: &str = "Already as small as it gets";
/// CIPA's EXIF header prefix, which `image` keeps on JPEG and WebP EXIF; the encoders add their own.
const EXIF_PREFIX: &[u8] = b"Exif\0\0";
/// Peak bytes per pixel of a "Smallest" job apart from the metric: the decoded source, the decoded
/// candidate, the encoder's RGB copy, and the candidate bytes. Measured on a laptop as the peak working
/// set of a 50.3 MP JPEG run with the metric on one thread, 782 MiB (apps/flip/docs/validation.md,
/// "Smallest, near-identical"); the format conversions' 48 bytes per pixel (`images::PEAK_BYTES_PER_PIXEL`)
/// allows for resizing and 16-bit paths this preset never takes.
const JOB_BYTES_PER_PIXEL: u64 = 16;
/// Sources deeper than this per channel take the lossless move: the lossy encoders are 8-bit, and a
/// file kept at 16 bits was kept that way on purpose (the "no loss" table keeps 16-bit PNGs as PNG).
const MAX_LOSSY_BITS_PER_CHANNEL: u16 = 8;

/// What the search did, for the JSON result and the fixture harness.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// The learned kind searched (`photo/jpg`, `photo/webp`, `photo/avif`), or None for an image that
    /// took the lossless path without a search.
    pub kind: Option<String>,
    pub graphics: bool,
    pub original_bytes: u64,
    /// Threads the metric ran on after the memory budget had its say.
    pub threads: usize,
    pub rounds: Vec<Round>,
    /// The round whose candidate was kept.
    pub chosen: Option<Round>,
}

/// The result of one "Smallest" image job.
#[derive(Debug)]
pub enum Outcome {
    /// `output` holds the candidate, encoded as `target` (which may differ from the plan's: a PNG photo
    /// becomes a WebP).
    Written { target: Format, report: Report },
    /// The original is kept untouched; `reason` says why (the CLI and card put `UNCHANGED` before it).
    Unchanged { reason: String, report: Report },
}

/// What "Smallest" does with one source format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Search a lossy encoder: the output format, its learned kind and default start, and its limits.
    Lossy(Format, &'static str, u8, Limits),
    /// The "no loss" move (graphics, a source that stays lossless, or a type change the setting forbids).
    Lossless,
    /// Nothing to do (GIF, HEIC, and formats the table gives no move).
    NoMove,
}

/// The design's table, row by row. `lossless_webp` is a WebP whose chunk is VP8L.
fn route(source: &str, graphics: bool, lossless_webp: bool, type_changes: bool) -> Route {
    use learned::*;
    match source {
        "jpg" => Route::Lossy(
            Format::Jpg,
            JPEG_KIND,
            JPEG_DEFAULT_START,
            search::JPEG_LIMITS,
        ),
        "webp" if !lossless_webp => Route::Lossy(
            Format::Webp,
            WEBP_KIND,
            WEBP_DEFAULT_START,
            search::WEBP_LIMITS,
        ),
        "avif" => Route::Lossy(
            Format::Avif,
            AVIF_KIND,
            AVIF_DEFAULT_START,
            search::AVIF_LIMITS,
        ),
        // Lossless stills: a photo becomes a lossy WebP when the type may change; graphics never go lossy.
        // BMP and TIFF are lossless stills too, so they follow PNG's row (not in the design's table).
        "png" | "webp" | "bmp" | "tiff" if graphics || !type_changes => Route::Lossless,
        "png" | "webp" | "bmp" | "tiff" => Route::Lossy(
            Format::Webp,
            WEBP_KIND,
            WEBP_DEFAULT_START,
            search::WEBP_LIMITS,
        ),
        _ => Route::NoMove,
    }
}

/// Whether the settings permit PNG and other lossless stills to become WebP.
fn type_changes_allowed() -> bool {
    crate::settings::load().settings.type_changes == crate::settings::TypeChanges::Everywhere
}

/// Runs phase 2's proven move after the search has released its pixel buffers and memory permit.
fn lossless_fallback(
    plan: &Plan,
    output: &Path,
    reason: &str,
    report: Report,
    progress: &(dyn Fn(crate::media::Progress) + Sync),
    cancellation: &crate::batch::Cancellation,
) -> Result<Outcome> {
    cancellation.check()?;
    let found = plan::choose_lossless(
        &plan.input,
        &plan.detection,
        crate::settings::load().settings.type_changes,
    );
    match crate::lossless::run(plan, found, output, progress, cancellation)? {
        crate::lossless::Candidate::Ready => Ok(Outcome::Written {
            target: found.format(plan.detection.source.parse()?),
            report,
        }),
        crate::lossless::Candidate::Unchanged(why) => Ok(Outcome::Unchanged {
            reason: format!("{reason}; {why}"),
            report,
        }),
    }
}

/// Runs the preset for `plan` into `output`. The caller treats `Outcome::Unchanged` as a result, not a
/// failure, and drops `output`.
pub fn convert(plan: &Plan, output: &Path) -> Result<Outcome> {
    convert_cancellable(
        plan,
        output,
        &|_| {},
        &crate::batch::Cancellation::default(),
    )
}

pub(crate) fn convert_cancellable(
    plan: &Plan,
    output: &Path,
    progress: &(dyn Fn(crate::media::Progress) + Sync),
    cancellation: &crate::batch::Cancellation,
) -> Result<Outcome> {
    let outcome = search_image(plan, output)?;
    match outcome {
        Outcome::Unchanged { reason, report } => {
            lossless_fallback(plan, output, &reason, report, progress, cancellation)
        }
        written => Ok(written),
    }
}

fn search_image(plan: &Plan, output: &Path) -> Result<Outcome> {
    let original_bytes = std::fs::metadata(&plan.input)?.len();
    // Refuse unsafe routes before decoding even page one or allocating the image buffers.
    let headers = if plan.detection.source == "jpg" {
        preserve::jpeg_headers(&plan.input)?
    } else {
        Vec::new()
    };
    let preservation = if plan.detection.source == "jpg" {
        Some(preserve::Jpeg::read(&plan.input, &headers))
    } else {
        None
    };
    let png_xmp = if plan.detection.source == "png" {
        preserve::png_xmp(&plan.input)
    } else {
        Ok(None)
    };
    let tiff_page = if plan.detection.source == "tiff" {
        crate::tiff::single_page(&plan.input)
    } else {
        Ok(true)
    };
    let refuse = preservation
        .as_ref()
        .and_then(|v| v.as_ref().err())
        .map(ToString::to_string)
        .or_else(|| png_xmp.as_ref().err().map(ToString::to_string))
        .or_else(|| match &tiff_page {
            Ok(true) => None,
            Ok(false) => Some(crate::tiff::MULTIPLE_PAGES.into()),
            Err(e) => Some(e.to_string()),
        });
    if let Some(reason) = refuse {
        return Ok(Outcome::Unchanged {
            reason,
            report: Report {
                kind: None,
                graphics: false,
                original_bytes,
                threads: 0,
                rounds: Vec::new(),
                chosen: None,
            },
        });
    }
    let preservation = preservation.transpose()?;
    let png_xmp = png_xmp?;
    let mut memory = None;
    let mut threads = 1;
    let mut decoded =
        images::decode_admitted(&plan.input, &plan.detection.source, |width, height| {
            let (estimate, chosen) = job_estimate(width, height);
            threads = chosen;
            memory = Some(images::ImageMemory::reserve(estimate));
            Ok(())
        })?;
    if let Some(exif) = &mut decoded.exif
        && exif.starts_with(EXIF_PREFIX)
    {
        exif.drain(..EXIF_PREFIX.len());
    }
    let source = plan.detection.source.as_str();
    let graphics = plan::is_graphics(
        if decoded.lossless {
            "webp-lossless"
        } else {
            source
        },
        &decoded.pixels,
    );
    let color = decoded.pixels.color();
    let deep =
        color.bits_per_pixel() / u16::from(color.channel_count()) > MAX_LOSSY_BITS_PER_CHANNEL;
    let mut report = Report {
        kind: None,
        graphics,
        original_bytes,
        threads,
        rounds: Vec::new(),
        chosen: None,
    };
    let (target, kind, default_start, limits) =
        match route(source, graphics, decoded.lossless, type_changes_allowed()) {
            Route::Lossy(..) if deep => {
                return Ok(Outcome::Unchanged {
                    reason: "a 16-bit image takes the lossless move".into(),
                    report,
                });
            }
            Route::Lossy(target, kind, start, limits) => (target, kind, start, limits),
            Route::Lossless => {
                let reason = if graphics {
                    "graphics take the lossless move"
                } else {
                    "the type may not change, so the file takes the lossless move"
                };
                return Ok(Outcome::Unchanged {
                    reason: reason.into(),
                    report,
                });
            }
            Route::NoMove => {
                return Ok(Outcome::Unchanged {
                    reason: format!("no move for {source}"),
                    report,
                });
            }
        };
    report.kind = Some(kind.to_owned());
    if let Some(exif) = &mut decoded.exif {
        metadata::normalize(exif, true)?;
    }
    let jpeg_subsampling = if source == "jpg" {
        jpeg_quality::subsampling(&headers)
    } else {
        Subsampling::S444
    };
    let store = learned::Store::default_location();
    let start = store
        .as_ref()
        .map_or(default_start, |store| store.start(kind, default_start));
    let width = decoded.pixels.width();
    let height = decoded.pixels.height();
    let alpha = alpha_plane(&decoded.pixels);
    // The smallest passing candidate's bytes, kept so a later, worse round can't leave it behind.
    let mut best: Option<(usize, Vec<u8>)> = None;
    let verdict = loop {
        match search::next(&report.rounds, start, limits, original_bytes) {
            Step::Encode(quality) => {
                let options = EncodeOptions {
                    jpeg_quality: quality,
                    jpeg_subsampling,
                    jpeg_progressive: true,
                    webp_quality: f32::from(quality),
                    webp_lossless: false,
                    avif_quality: quality,
                    avif_subsampling: Subsampling::S444,
                };
                let mut bytes = Vec::new();
                images::encode_pixels(&mut bytes, target, &decoded, &options)?;
                if let Some(metadata) = &preservation {
                    bytes = metadata.carry(bytes)?;
                }
                if let Some(xmp) = &png_xmp {
                    bytes = preserve::webp_xmp(bytes, xmp, width, height)?;
                }
                std::fs::write(output, &bytes)?;
                let candidate = images::decode(output, target.extension())?;
                ensure!(
                    candidate.pixels.dimensions() == decoded.pixels.dimensions(),
                    "candidate dimensions changed"
                );
                // Alpha must survive exactly; a candidate that changed it fails this round outright.
                let alpha_kept = alpha
                    .as_ref()
                    .is_none_or(|a| alpha_plane(&candidate.pixels).as_ref() == Some(a));
                let score = metric::score(&decoded.pixels, &candidate.pixels, threads)?;
                let round = Round {
                    quality,
                    mean: if alpha_kept { score.mean } else { 0.0 },
                    min: if alpha_kept { score.min } else { 0.0 },
                    bytes: bytes.len() as u64,
                };
                let index = report.rounds.len();
                report.rounds.push(round);
                if round.passes()
                    && search::clears_saving_floor(round.bytes, original_bytes)
                    && best.as_ref().is_none_or(|(_, b)| bytes.len() < b.len())
                {
                    best = Some((index, bytes));
                }
            }
            Step::Done(verdict) => break verdict,
        }
    };
    if let (Some(store), Some(value)) = (&store, verdict.learned)
        && let Err(error) = store.push(kind, value)
    {
        // Learning is a convenience; a locked or unwritable file never fails the conversion.
        eprintln!(
            "flip: couldn't update {}: {error:#}",
            store.path().display()
        );
    }
    let Some(index) = verdict.chosen else {
        let reason = match report.rounds.iter().find(|r| r.passes()) {
            Some(_) => "the smallest passing candidate saves under 10%",
            None => "no candidate passed the quality check",
        };
        return Ok(Outcome::Unchanged {
            reason: reason.into(),
            report,
        });
    };
    let (best_index, bytes) = best.context("verdict chose a round that was not kept")?;
    ensure!(best_index == index, "verdict and kept candidate disagree");
    report.chosen = Some(report.rounds[index]);
    let mut out = BufWriter::new(File::create(output)?);
    out.write_all(&bytes)?;
    out.flush()?;
    out.get_ref().sync_all()?;
    images::validate_output(output, target, &decoded, width, height)?;
    Ok(Outcome::Written { target, report })
}

/// The job's memory estimate and the metric threads it affords: the pixels at `JOB_BYTES_PER_PIXEL`,
/// then as many metric threads (one tile each) as fit the rest of the budget. A photo whose pixels alone
/// exceed the budget runs alone whatever the thread count (`images::ImageMemory` caps the charge), so it
/// keeps every thread: the metric's share is small beside the pixels, and one thread would make a 50 MP
/// photo take four times as long.
fn job_estimate(width: u32, height: u32) -> (u64, usize) {
    let pixels = u64::from(width) * u64::from(height);
    let base = pixels.saturating_mul(JOB_BYTES_PER_PIXEL);
    let tile = metric::largest_tile_pixels(width, height);
    let threads = if base >= images::IMAGE_MEMORY_BUDGET {
        metric::MAX_THREADS
    } else {
        metric::threads_within(tile, images::IMAGE_MEMORY_BUDGET - base)
    };
    (
        base.saturating_add(metric::memory_estimate(tile, threads)),
        threads,
    )
}

/// The alpha channel as bytes, or None for an image without one.
fn alpha_plane(pixels: &image::DynamicImage) -> Option<Vec<u8>> {
    if !pixels.color().has_alpha() {
        return None;
    }
    Some(pixels.to_rgba8().pixels().map(|p| p.0[3]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_table_follows_the_design() {
        assert!(matches!(
            route("jpg", false, false, true),
            Route::Lossy(Format::Jpg, ..)
        ));
        assert!(matches!(
            route("jpg", false, false, false),
            Route::Lossy(Format::Jpg, ..)
        ));
        assert!(matches!(
            route("webp", false, false, false),
            Route::Lossy(Format::Webp, ..)
        ));
        assert!(matches!(
            route("avif", false, false, true),
            Route::Lossy(Format::Avif, ..)
        ));
        assert!(matches!(
            route("png", false, false, true),
            Route::Lossy(Format::Webp, ..)
        ));
        assert_eq!(route("png", true, false, true), Route::Lossless);
        assert_eq!(route("png", false, false, false), Route::Lossless);
        assert!(matches!(
            route("webp", false, true, true),
            Route::Lossy(Format::Webp, ..)
        ));
        assert_eq!(route("webp", true, true, true), Route::Lossless);
        assert_eq!(route("gif", false, false, true), Route::NoMove);
        assert_eq!(route("heic", false, false, true), Route::NoMove);
    }

    #[test]
    fn the_memory_estimate_sets_the_metric_threads() {
        // 4 MP: 64 MB of pixels leaves room for four threads on 512 px tiles.
        let (estimate, threads) = job_estimate(2048, 2048);
        assert_eq!(threads, 4);
        assert_eq!(estimate, 2048 * 2048 * 16 + 4 * 512 * 512 * 113);
        // 44 MP: 704 MB of pixels leaves 96 MB, room for three 512 px tiles (30 MB each).
        let (_, threads) = job_estimate(8000, 5500);
        assert_eq!(threads, 3);
        // 50 MP: the pixels alone pass the budget, so the job runs alone with every thread.
        let (estimate, threads) = job_estimate(8192, 6144);
        assert_eq!(threads, 4);
        assert!(estimate > images::IMAGE_MEMORY_BUDGET);
    }
}
