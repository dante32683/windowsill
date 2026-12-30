//! Experimental, checked constant-quality video compression. The caller owns publication and Undo.
mod encode;
mod measure;
mod policy;
mod search;
pub use policy::*;

use crate::{
    batch::Cancellation,
    learned, media,
    plan::{Format, Kind, Plan, Preset},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{path::Path, time::Instant};

pub const UNCHANGED: &str = "Already as small as it gets";
pub const QUALITY_FAILURE: &str = "Couldn't keep the quality on this PC's encoder";

#[derive(Debug, Clone, Serialize)]
pub struct Proof {
    pub quality: u8,
    pub bytes: u64,
    pub score: Score,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub experimental: bool,
    pub encoder: String,
    pub original_bytes: u64,
    pub windows: Vec<Window>,
    pub rounds: Vec<Round>,
    pub proofs: Vec<Proof>,
    pub full_encodes: u8,
    pub retried_in_software: bool,
    pub checking_seconds: f64,
    pub encoding_seconds: f64,
    pub scoring_max_width: u32,
    pub scoring_max_height: u32,
}

#[derive(Debug)]
pub enum Outcome {
    Written { target: Format, report: Report },
    Unchanged { reason: String, report: Report },
}

struct Job<'a> {
    plan: &'a Plan,
    before: media::Probe,
    video: media::Stream,
    seconds: f64,
    start_time: f64,
    progress: &'a dyn Fn(media::Progress),
    cancellation: &'a Cancellation,
}

fn checking() -> media::Progress {
    media::Progress {
        fraction: None,
        seconds: 0.0,
        frame: None,
        speed: None,
    }
}

/// Encodes into the caller's disposable file. No source, journal, or published name is changed here.
pub fn convert_cancellable(
    plan: &Plan,
    output: &Path,
    progress: &dyn Fn(media::Progress),
    cancellation: &Cancellation,
) -> Result<Outcome> {
    cancellation.check()?;
    ensure!(
        plan.preset == Preset::Smallest && !plan.more && plan.detection.kind == Kind::Video,
        "expected a Smallest video plan"
    );
    ensure!(
        plan.detection.source == plan.target.extension(),
        "Smallest keeps the video container"
    );
    let job = prepare(plan, progress, cancellation)?;
    // Charge the shared budget before creating codecs. This is admission accounting, not a native
    // allocator limit; peak child private commit still needs the phase-6 hardware measurement.
    let _memory = crate::images::ImageMemory::reserve(crate::images::IMAGE_MEMORY_BUDGET);
    cancellation.check()?;
    progress(checking());
    let calibration = crate::calibration::calibrate(
        &crate::calibration::Options::default(),
        cancellation,
        &|_| {},
    )?
    .calibration;
    let mut working = Vec::new();
    for codec in [
        crate::calibration::Codec::Av1,
        crate::calibration::Codec::Hevc,
        crate::calibration::Codec::H264,
    ] {
        working.extend(
            calibration
                .ranked(codec)
                .into_iter()
                .map(|encoder| encoder.name.clone()),
        );
    }
    let newer = crate::settings::load().settings.newer_video_codecs;
    let choice = choose(&job.video.codec_name, plan.target, newer, &working)
        .context("no working encoder for this video container")?;
    execute(&job, output, choice, &search::Hooks::default())
}

fn prepare<'a>(
    plan: &'a Plan,
    progress: &'a dyn Fn(media::Progress),
    cancellation: &'a Cancellation,
) -> Result<Job<'a>> {
    let before = media::probe_cancellable(&plan.input, cancellation)?;
    let videos: Vec<_> = before
        .streams
        .iter()
        .filter(|stream| crate::sharing::is_video(stream))
        .collect();
    ensure!(
        videos.len() == 1,
        "Smallest requires exactly one video track; original left intact"
    );
    let video = videos[0].clone();
    ensure!(
        !crate::sharing::hdr_or_deep(&video),
        "HDR and 10-bit video are not supported by Smallest; original left intact"
    );
    // The output is 8-bit 4:2:0. Refuse chroma, alpha, or an unknown pixel format it cannot keep.
    ensure!(
        matches!(video.pix_fmt.as_str(), "yuv420p" | "yuvj420p" | "nv12"),
        "Smallest cannot preserve this video's pixel format; original left intact"
    );
    ensure!(
        video.width > 0 && video.height > 0 && video.width % 2 == 0 && video.height % 2 == 0,
        "Smallest requires nonzero, even video dimensions"
    );
    ensure!(
        video
            .side_data_list
            .iter()
            .all(|data| data.get("rotation").is_some()),
        "Smallest cannot prove preservation of this video's side data; original left intact"
    );
    for stream in &before.streams {
        ensure!(
            stream.index == video.index || media::fits(stream, plan.target),
            "cannot preserve stream {} in {}; original left intact",
            stream.index,
            plan.target.extension()
        );
    }
    let seconds = before.duration().context("video has no finite duration")?;
    let start_time = measure::start_time(&plan.input, cancellation)?;
    Ok(Job {
        plan,
        before,
        video,
        seconds,
        start_time,
        progress,
        cancellation,
    })
}

fn execute(job: &Job<'_>, output: &Path, choice: Choice, hooks: &search::Hooks) -> Result<Outcome> {
    let started = Instant::now();
    let report = search::report(job, &choice)?;
    let result = search::run(job, output, &choice, report, hooks);
    match result {
        Err(error) if error.is::<encode::HardwareFailure>() => {
            search::record(job, &choice.encoder, Some(&error.to_string()), hooks);
            job.cancellation.check()?;
            let fallback = software(job.plan.target);
            let mut report = search::report(job, &fallback)?;
            report.retried_in_software = true;
            report.checking_seconds = started.elapsed().as_secs_f64();
            // Exactly one device-attributed retry; software errors propagate unchanged.
            search::run(job, output, &fallback, report, hooks)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests;
