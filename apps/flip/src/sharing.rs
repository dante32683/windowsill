//! Derived sharing copies. The engine owns source identity, the temporary path, publication, and Undo.
mod policy;
mod video;
pub use policy::*;

use crate::{
    batch::Cancellation,
    images, media, metadata,
    plan::{self, Format, Kind, Plan, Preset},
};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
};

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub limit_bytes: u64,
    pub output_bytes: u64,
    pub rung: Option<Rung>,
    /// Successful encode attempts; a metadata-only remux has zero.
    pub encodes: u8,
    pub copied_video: bool,
    pub copied_audio: bool,
}
pub enum Outcome {
    Written { report: Report },
    Unchanged { reason: String },
}

/// Writes only `output`, which must be the engine's disposable temporary file. Never publishes a file.
pub fn convert(
    plan: &Plan,
    output: &Path,
    limit_bytes: u64,
    callback: &dyn Fn(media::Progress),
    cancellation: &Cancellation,
) -> Result<Outcome> {
    ensure!(
        plan.preset == Preset::Sharing && !plan.more,
        "expected a sharing plan"
    );
    cancellation.check()?;
    match plan.detection.kind {
        Kind::Image | Kind::Heic => image(plan, output, limit_bytes, cancellation),
        Kind::Video => video::convert(plan, output, limit_bytes, callback, cancellation),
        _ => anyhow::bail!("the sharing preset supports images and videos"),
    }
}

fn image(
    plan: &Plan,
    output: &Path,
    limit_bytes: u64,
    cancellation: &Cancellation,
) -> Result<Outcome> {
    ensure!(plan.target == Format::Jpg, "sharing images writes JPEG");
    let encoded = std::fs::metadata(&plan.input)?.len();
    let mut memory = None;
    let mut decoded =
        images::decode_admitted(&plan.input, &plan.detection.source, |width, height| {
            cancellation.check()?;
            memory = Some(images::ImageMemory::reserve(images::estimated_peak(
                width, height, encoded,
            )));
            Ok(())
        })?;
    cancellation.check()?;
    // Compare two orientation-normalized EXIF copies so orientation alone never counts as GPS.
    let mut has_gps = false;
    if let Some(exif) = &mut decoded.exif {
        if exif.starts_with(b"Exif\0\0") {
            exif.drain(..b"Exif\0\0".len());
        }
        let mut retained = exif.clone();
        metadata::normalize(&mut retained, false)?;
        metadata::normalize(exif, true)?;
        has_gps = retained != *exif;
    }
    let max = plan::SHARING_IMAGE_MAX_SIDE;
    if plan.detection.source == "jpg"
        && encoded <= limit_bytes
        && decoded.pixels.width().max(decoded.pixels.height()) <= max
        && !has_gps
    {
        return Ok(Outcome::Unchanged {
            reason: "Already small enough to share".into(),
        });
    }
    let source = if decoded.lossless {
        "webp-lossless"
    } else {
        &plan.detection.source
    };
    let preset = plan::image_preset(
        plan::is_graphics(source, &decoded.pixels),
        Preset::Sharing,
        None,
    );
    if decoded.pixels.width().max(decoded.pixels.height()) > max {
        decoded.pixels = decoded
            .pixels
            .resize(max, max, image::imageops::FilterType::Lanczos3);
    }
    let width = decoded.pixels.width();
    let height = decoded.pixels.height();
    cancellation.check()?;
    let mut out = BufWriter::new(File::create(output)?);
    images::encode_pixels(
        &mut out,
        Format::Jpg,
        &decoded,
        &images::EncodeOptions::plain(&preset),
    )?;
    out.flush()?;
    out.get_ref().sync_all()?;
    images::validate_output(output, Format::Jpg, &decoded, width, height)?;
    cancellation.check()?;
    let output_bytes = std::fs::metadata(output)?.len();
    ensure!(
        output_bytes <= limit_bytes,
        "couldn't fit this under {} MB at the sharing image settings",
        limit_bytes as f64 / 1_000_000.0
    );
    Ok(Outcome::Written {
        report: Report {
            limit_bytes,
            output_bytes,
            rung: None,
            encodes: 1,
            copied_video: false,
            copied_audio: false,
        },
    })
}

#[cfg(test)]
mod tests;
