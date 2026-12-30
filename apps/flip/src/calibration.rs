//! Machine-local encoder discovery and ranking. Normal conversions read this
//! store; only an explicit calibration or a size-preset job may create it.
pub mod key;
pub mod store;

use crate::{
    batch::{Canceled, Cancellation},
    media,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const SCHEMA: u32 = 1;
/// The design's hard bound for the one-frame driver check and timed encode.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Measured against three Pixel clips on 2026-11-15: this grain level keeps
/// generated and real-clip speeds within 0.8–1.2x; a plain pattern favored x264.
pub const CALIBRATION_GRAIN: u32 = 14;
pub const CALIBRATION_SOURCE: &str = "testsrc2=size=1920x1080:rate=30:duration=3";
pub const CALIBRATION_NOISE: &str = "noise=alls=14:allf=t+u";
pub const CALIBRATION_FRAMES: u32 = 90;
const PROBE_SOURCE: &str = "color=s=320x240:d=0.04";
const MAX_CAPTURE_BYTES: usize = 64 * 1024;
const STRIKES_TO_DISABLE: u8 = 2;

#[derive(Debug)]
struct EncoderRejected(String);

impl std::fmt::Display for EncoderRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for EncoderRejected {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Candidate {
    pub name: &'static str,
    pub codec: Codec,
    pub vendor: &'static str,
}

pub const CANDIDATES: [Candidate; 10] = [
    Candidate {
        name: "h264_nvenc",
        codec: Codec::H264,
        vendor: "NVIDIA",
    },
    Candidate {
        name: "h264_qsv",
        codec: Codec::H264,
        vendor: "Intel",
    },
    Candidate {
        name: "h264_amf",
        codec: Codec::H264,
        vendor: "AMD",
    },
    Candidate {
        name: "hevc_nvenc",
        codec: Codec::Hevc,
        vendor: "NVIDIA",
    },
    Candidate {
        name: "hevc_qsv",
        codec: Codec::Hevc,
        vendor: "Intel",
    },
    Candidate {
        name: "hevc_amf",
        codec: Codec::Hevc,
        vendor: "AMD",
    },
    Candidate {
        name: "av1_nvenc",
        codec: Codec::Av1,
        vendor: "NVIDIA",
    },
    Candidate {
        name: "av1_qsv",
        codec: Codec::Av1,
        vendor: "Intel",
    },
    Candidate {
        name: "av1_amf",
        codec: Codec::Av1,
        vendor: "AMD",
    },
    Candidate {
        name: "libx264",
        codec: Codec::H264,
        vendor: "Software",
    },
];

pub fn candidate(name: &str) -> Option<&'static Candidate> {
    CANDIDATES.iter().find(|candidate| candidate.name == name)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Adapter {
    pub name: String,
    pub driver: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Key {
    pub ffmpeg: String,
    pub gpus: Vec<Adapter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Encoder {
    pub name: String,
    pub codec: Codec,
    pub works: bool,
    #[serde(default)]
    pub strikes: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Calibration {
    pub schema: u32,
    pub key: Key,
    /// Seconds since the Unix epoch (UTC); avoids local time-zone ambiguity.
    pub checked: u64,
    pub encoders: Vec<Encoder>,
}

impl Calibration {
    pub fn is_valid(&self, key: &Key) -> bool {
        self.schema == SCHEMA
            && self.key == *key
            && self.encoders.len() == CANDIDATES.len()
            && CANDIDATES.iter().all(|candidate| {
                let matching: Vec<_> = self
                    .encoders
                    .iter()
                    .filter(|e| e.name == candidate.name)
                    .collect();
                matching.len() == 1
                    && matching[0].codec == candidate.codec
                    && (!matching[0].works
                        || (matching[0].strikes < STRIKES_TO_DISABLE
                            && matching[0]
                                .fps
                                .is_some_and(|fps| fps.is_finite() && fps > 0.0)))
            })
    }

    /// Vendor order is policy; measured speed only demotes hardware H.264
    /// encoders that are slower than working libx264, preserving vendor order.
    pub fn ranked(&self, codec: Codec) -> Vec<&Encoder> {
        let software_fps = self
            .encoders
            .iter()
            .find(|e| e.name == "libx264" && e.works)
            .and_then(|e| e.fps);
        let mut working: Vec<_> = self
            .encoders
            .iter()
            .filter(|e| e.codec == codec && e.works)
            .collect();
        working.sort_by_key(|encoder| {
            let order = CANDIDATES
                .iter()
                .position(|c| c.name == encoder.name)
                .unwrap_or(usize::MAX);
            let group = if encoder.name == "libx264" {
                1
            } else if codec == Codec::H264
                && software_fps
                    .zip(encoder.fps)
                    .is_some_and(|(software, hardware)| hardware < software)
            {
                2
            } else {
                0
            };
            (group, order)
        });
        working
    }

    /// One successful job clears consecutive failures. Only hardware/device
    /// failures and a second quality-proof failure should call this with a reason.
    pub fn record(&mut self, name: &str, failure: Option<&str>) {
        if let Some(encoder) = self.encoders.iter_mut().find(|e| e.name == name && e.works) {
            if let Some(reason) = failure {
                encoder.strikes = encoder.strikes.saturating_add(1);
                encoder.reason = Some(reason.to_owned());
                if encoder.strikes >= STRIKES_TO_DISABLE {
                    encoder.works = false;
                }
            } else {
                encoder.strikes = 0;
                encoder.reason = None;
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct Options {
    pub force: bool,
    pub out: Option<PathBuf>,
    /// A real clip is normalized to 1080p30 and timed for the same 90 frames.
    pub clip: Option<PathBuf>,
    pub temp: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Progress {
    pub completed: usize,
    pub total: usize,
    pub encoder: &'static str,
}

#[derive(Debug)]
pub struct Report {
    pub calibration: Calibration,
    pub reused: bool,
    pub elapsed: Duration,
    pub path: PathBuf,
}

/// Reuses a matching file unless forced. The exclusive store lock serializes
/// simultaneous callers, and every child, lock wait, and publish is cancellable.
pub fn calibrate(
    options: &Options,
    cancellation: &Cancellation,
    progress: &dyn Fn(Progress),
) -> Result<Report> {
    let started = Instant::now();
    cancellation.check()?;
    let path = options
        .out
        .clone()
        .or_else(store::default_path)
        .context("LOCALAPPDATA is not set; pass --out")?;
    if let Some(temp) = &options.temp {
        std::fs::create_dir_all(temp)?;
    }
    let key = key::current(cancellation, options.temp.as_deref())?;
    let _lock = store::lock(&path, cancellation)?;
    if !options.force
        && let Some(calibration) = store::read_valid(&path, &key)
    {
        return Ok(Report {
            calibration,
            reused: true,
            elapsed: started.elapsed(),
            path,
        });
    }
    if let Some(clip) = &options.clip {
        check_clip(clip, options.temp.as_deref(), cancellation)?;
    }
    let mut encoders = Vec::with_capacity(CANDIDATES.len());
    for (index, candidate) in CANDIDATES.iter().enumerate() {
        cancellation.check()?;
        progress(Progress {
            completed: index,
            total: CANDIDATES.len(),
            encoder: candidate.name,
        });
        encoders.push(measure(candidate, options, cancellation)?);
        progress(Progress {
            completed: index + 1,
            total: CANDIDATES.len(),
            encoder: candidate.name,
        });
    }
    let calibration = Calibration {
        schema: SCHEMA,
        key,
        checked: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        encoders,
    };
    store::write(&path, &calibration, cancellation)?;
    Ok(Report {
        calibration,
        reused: false,
        elapsed: started.elapsed(),
        path,
    })
}

fn capture(
    command: &mut Command,
    temp: Option<&Path>,
    cancellation: &Cancellation,
) -> Result<(bool, String, String)> {
    let mut output = Vec::new();
    let (status, error) = media::child::run_limited(
        command,
        cancellation,
        |bytes| {
            let remaining = MAX_CAPTURE_BYTES.saturating_sub(output.len());
            output.extend_from_slice(&bytes[..remaining.min(bytes.len())]);
        },
        Some(PROBE_TIMEOUT),
        temp,
    )?;
    Ok((
        status.success(),
        String::from_utf8_lossy(&output).into_owned(),
        error,
    ))
}

fn check_clip(path: &Path, temp: Option<&Path>, cancellation: &Cancellation) -> Result<()> {
    let mut command = media::command("ffprobe")?;
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "json",
        ])
        .arg(path);
    let (success, output, error) = capture(&mut command, temp, cancellation)?;
    ensure!(success, "calibration clip: {}", first_error_line(&error));
    let value: serde_json::Value = serde_json::from_str(&output)?;
    ensure!(
        value["streams"]
            .as_array()
            .is_some_and(|streams| !streams.is_empty()),
        "calibration clip has no video stream"
    );
    let duration: f64 = value["format"]["duration"]
        .as_str()
        .context("clip duration is unknown")?
        .parse()?;
    ensure!(
        duration.is_finite() && (3.0..=20.0).contains(&duration),
        "calibration clip must be between 3 and 20 seconds"
    );
    Ok(())
}

fn measure(
    candidate: &Candidate,
    options: &Options,
    cancellation: &Cancellation,
) -> Result<Encoder> {
    let attempt = || -> Result<f64> {
        let mut probe = media::command("ffmpeg")?;
        probe.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            PROBE_SOURCE,
            "-frames:v",
            "1",
            "-c:v",
            candidate.name,
            "-f",
            "null",
            "-",
        ]);
        let (success, _, error) = capture(&mut probe, options.temp.as_deref(), cancellation)?;
        if !success {
            return Err(measurement_error(&error));
        }
        let mut command = media::command("ffmpeg")?;
        command.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        if let Some(clip) = &options.clip {
            command.arg("-i").arg(clip).args(["-vf",
                "scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,fps=30,format=yuv420p"]);
        } else {
            let source = format!("{CALIBRATION_SOURCE},{CALIBRATION_NOISE}");
            command.args(["-f", "lavfi", "-i", &source]);
        }
        command.args([
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            &CALIBRATION_FRAMES.to_string(),
            "-c:v",
            candidate.name,
        ]);
        command.args(quality_args(candidate));
        command.args(["-progress", "pipe:1", "-nostats", "-f", "null", "-"]);
        let started = Instant::now();
        let (success, output, error) =
            capture(&mut command, options.temp.as_deref(), cancellation)?;
        let seconds = started.elapsed().as_secs_f64();
        if !success {
            return Err(measurement_error(&error));
        }
        let frames = output
            .lines()
            .filter_map(|line| line.strip_prefix("frame=")?.trim().parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        if frames != CALIBRATION_FRAMES {
            return Err(EncoderRejected(format!(
                "calibration encoded {frames} frames; expected {CALIBRATION_FRAMES}"
            ))
            .into());
        }
        Ok(f64::from(frames) / seconds)
    };
    measurement_result(candidate, attempt(), cancellation)
}

/// Source failures describe a broken calibration setup, not this candidate's
/// ability to encode. Propagate them so a forced run preserves the good cache
/// instead of replacing it with ten falsely rejected encoders. Inspect the full
/// diagnostic because ffmpeg can print a generic graph error before the cause.
fn measurement_error(message: &str) -> anyhow::Error {
    if let Some(line) = message
        .lines()
        .map(str::trim)
        .find(|line| line.contains("No such filter:"))
    {
        return anyhow::anyhow!("calibration is missing a required ffmpeg filter: {line}");
    }
    let source_failure = message.lines().map(str::trim).find(|line| {
        [
            "Error opening input",
            "Error opening decoder",
            "Error while opening decoder",
            "Error initializing filter",
            "Error reinitializing filters",
            "Failed to configure output pad",
            "Unable to parse graph description",
        ]
        .iter()
        .any(|diagnostic| line.contains(diagnostic))
    });
    if let Some(line) = source_failure {
        return anyhow::anyhow!("cannot construct calibration source: {line}");
    }
    EncoderRejected(first_error_line(message)).into()
}

fn measurement_result(
    candidate: &Candidate,
    result: Result<f64>,
    cancellation: &Cancellation,
) -> Result<Encoder> {
    match result {
        Ok(fps) => Ok(Encoder {
            name: candidate.name.into(),
            codec: candidate.codec,
            works: true,
            strikes: 0,
            fps: Some(fps),
            reason: None,
        }),
        Err(error) if error.is::<Canceled>() => Err(error),
        Err(error) if error.is::<media::child::TimedOut>() || error.is::<EncoderRejected>() => {
            cancellation.check()?;
            let reason = if error.is::<media::child::TimedOut>() {
                "timed out".into()
            } else {
                format!("{error:#}")
            };
            Ok(Encoder {
                name: candidate.name.into(),
                codec: candidate.codec,
                works: false,
                strikes: 0,
                fps: None,
                reason: Some(reason),
            })
        }
        Err(error) => Err(error),
    }
}

/// Updates the current machine's matching store after a hardware failure or a
/// validated success. Missing, stale, or unreadable cache facts are left alone.
/// `failure` is the device/init diagnostic (or second quality-proof failure);
/// None means the selected encoder completed and validated successfully.
pub fn record_default(
    name: &str,
    failure: Option<&str>,
    cancellation: &Cancellation,
) -> Result<()> {
    if let Some(path) = store::default_path().filter(|path| path.is_file()) {
        let key = key::current(cancellation, None)?;
        if store::read_valid(&path, &key).is_some() {
            store::record(&path, &key, name, failure, cancellation)?;
        }
    }
    Ok(())
}

/// Fixed mid-range points in each encoder's own quality scale (design, Learned
/// starting points). They measure throughput rather than promise equal quality.
pub fn quality_args(candidate: &Candidate) -> Vec<String> {
    let quality = match candidate.codec {
        Codec::H264 => "23",
        Codec::Hevc => "25",
        Codec::Av1 => "28",
    };
    let args = if candidate.name == "libx264" {
        vec!["-preset", "medium", "-crf", "22"]
    } else if candidate.name.ends_with("_nvenc") {
        vec!["-preset", "p4", "-rc", "constqp", "-qp", quality]
    } else if candidate.name.ends_with("_qsv") {
        vec!["-preset", "medium", "-global_quality", quality]
    } else {
        vec![
            "-usage",
            "transcoding",
            "-quality",
            "balanced",
            "-rc",
            "cqp",
            "-qp_i",
            quality,
            "-qp_p",
            quality,
        ]
    };
    args.into_iter().map(str::to_owned).collect()
}

/// FFmpeg already runs at loglevel error, so retain the first nonblank line,
/// including vendor diagnostics such as the NVENC API-version mismatch.
pub fn first_error_line(message: &str) -> String {
    message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("encoder failed without a diagnostic")
        .to_owned()
}

#[cfg(test)]
mod tests;
