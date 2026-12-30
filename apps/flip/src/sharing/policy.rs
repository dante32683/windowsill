//! Pure sharing policy: the size budget, the resolution ladder, and stream copy decisions.
use crate::media::{Probe, Stream};
use anyhow::{Context, Result, ensure};
use serde::Serialize;

// Design, For sharing: 3% rate-control margin, MP4 boxes, and per-second sample tables.
const RATE_CONTROL_MARGIN: f64 = 0.97;
const FIXED_BOX_BYTES: f64 = 4096.0;
const SAMPLE_TABLE_BYTES_PER_SECOND: f64 = 600.0;
pub const MAX_FPS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Rung {
    Hd1080,
    Hd720,
    Hd720Low,
    Sd480,
}
impl Rung {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hd1080 => "1080p",
            Self::Hd720 => "720p",
            Self::Hd720Low => "720p, lower quality to fit",
            Self::Sd480 => "480p",
        }
    }
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::Hd1080 => (1920, 1080),
            Self::Hd720 | Self::Hd720Low => (1280, 720),
            Self::Sd480 => (854, 480),
        }
    }
    pub fn audio_kbps(self) -> f64 {
        match self {
            Self::Hd1080 => 128.0,
            Self::Hd720 => 96.0,
            Self::Hd720Low => 64.0,
            Self::Sd480 => 48.0,
        }
    }
    pub fn floor_kbps(self) -> f64 {
        match self {
            Self::Hd1080 => 2500.0,
            Self::Hd720 => 1000.0,
            Self::Hd720Low => 600.0,
            Self::Sd480 => 280.0,
        }
    }
    fn cap_kbps(self) -> f64 {
        match self {
            Self::Hd1080 => 8000.0,
            Self::Hd720 | Self::Hd720Low => 5000.0,
            Self::Sd480 => 2500.0,
        }
    }
}

pub fn budget_video_kbps(seconds: f64, limit: u64, audio_kbps: f64) -> f64 {
    8.0 * (RATE_CONTROL_MARGIN * limit as f64
        - FIXED_BOX_BYTES
        - SAMPLE_TABLE_BYTES_PER_SECOND * seconds)
        / seconds
        / 1000.0
        - audio_kbps
}

/// Longest duration with the final rung's audio and video floors; frame rates above 30 are capped.
pub fn longest_seconds(limit: u64, fps: f64, has_audio: bool) -> f64 {
    let video = Rung::Sd480.floor_kbps() * fps.min(MAX_FPS) / MAX_FPS;
    let audio = if has_audio {
        Rung::Sd480.audio_kbps()
    } else {
        0.0
    };
    ((RATE_CONTROL_MARGIN * limit as f64 - FIXED_BOX_BYTES) * 8.0
        / ((video + audio) * 1000.0 + SAMPLE_TABLE_BYTES_PER_SECOND * 8.0))
        .max(0.0)
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct VideoPlan {
    pub rung: Rung,
    pub seconds: f64,
    pub fps: f64,
    pub video_kbps: f64,
    pub audio_kbps: f64,
    pub video_index: u32,
    pub audio_index: Option<u32>,
    pub copy_video: bool,
    pub copy_audio: bool,
}

pub fn frame_rate(stream: &Stream) -> Option<f64> {
    let (n, d) = stream.avg_frame_rate.split_once('/')?;
    let value = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}
pub fn bitrate_kbps(stream: &Stream) -> Option<f64> {
    let rate = stream.bit_rate.as_ref()?.parse::<f64>().ok()? / 1000.0;
    (rate.is_finite() && rate > 0.0).then_some(rate)
}
pub fn is_video(stream: &Stream) -> bool {
    stream.codec_type == "video" && stream.disposition.get("attached_pic") != Some(&1)
}
pub fn hdr_or_deep(stream: &Stream) -> bool {
    matches!(stream.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
        || stream
            .bits_per_raw_sample
            .parse::<u16>()
            .is_ok_and(|bits| bits > 8)
        || [
            "p010",
            "p012",
            "p016",
            "yuv420p10",
            "yuv422p10",
            "yuv444p10",
            "yuv420p12",
            "yuv422p12",
            "yuv444p12",
            "yuv420p16",
            "yuv422p16",
            "yuv444p16",
            "gbrp10",
            "gbrp12",
            "gbrp16",
        ]
        .iter()
        .any(|prefix| stream.pix_fmt.starts_with(prefix))
}
pub fn location_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("location")
        || key.contains("gps")
        || key.contains("iso6709")
        || matches!(key.as_str(), "latitude" | "longitude" | "altitude")
}
pub fn has_location(probe: &Probe) -> bool {
    probe.format.tags.keys().any(|key| location_key(key))
        || probe
            .streams
            .iter()
            .any(|stream| stream.tags.keys().any(|key| location_key(key)))
}

pub fn video_copyable(stream: &Stream, plan: &VideoPlan) -> bool {
    let (long, short) = plan.rung.dimensions();
    stream.codec_name == "h264"
        && matches!(stream.pix_fmt.as_str(), "yuv420p" | "yuvj420p")
        && !hdr_or_deep(stream)
        && stream.width > 0
        && stream.height > 0
        && stream.width.max(stream.height) <= long
        && stream.width.min(stream.height) <= short
        && frame_rate(stream).is_some_and(|fps| fps <= MAX_FPS)
        && bitrate_kbps(stream).is_some_and(|rate| rate <= plan.video_kbps)
}
pub fn audio_copyable(stream: &Stream, plan: &VideoPlan) -> bool {
    stream.codec_name == "aac"
        && (1..=2).contains(&stream.channels)
        && bitrate_kbps(stream).is_some_and(|rate| rate <= plan.audio_kbps)
}

/// Chooses the first rung whose floor fits. Unknown rates require encoding; unknown duration or fps refuses.
pub fn video_plan(probe: &Probe, limit: u64) -> Result<VideoPlan> {
    ensure!(limit > 0, "the sharing size must be positive");
    let video = probe
        .streams
        .iter()
        .find(|stream| is_video(stream))
        .context("video has no video track")?;
    ensure!(
        !hdr_or_deep(video),
        "HDR or 10-bit video isn't supported for sharing"
    );
    let seconds = probe
        .duration()
        .context("sharing needs a known video duration")?;
    let source_fps = frame_rate(video).context("sharing needs a known video frame rate")?;
    let fps = source_fps.min(MAX_FPS);
    let audio = probe
        .streams
        .iter()
        .find(|stream| stream.codec_type == "audio");
    for rung in [Rung::Hd1080, Rung::Hd720, Rung::Hd720Low, Rung::Sd480] {
        let audio_kbps = if audio.is_some() {
            rung.audio_kbps()
        } else {
            0.0
        };
        let available = budget_video_kbps(seconds, limit, audio_kbps);
        if available + f64::EPSILON < rung.floor_kbps() * fps / MAX_FPS {
            continue;
        }
        let video_kbps = available
            .min(rung.cap_kbps())
            .min(bitrate_kbps(video).unwrap_or(f64::INFINITY));
        let mut plan = VideoPlan {
            rung,
            seconds,
            fps,
            video_kbps,
            audio_kbps,
            video_index: video.index,
            audio_index: audio.map(|s| s.index),
            copy_video: false,
            copy_audio: false,
        };
        plan.copy_video = video_copyable(video, &plan);
        plan.copy_audio = audio.is_some_and(|stream| audio_copyable(stream, &plan));
        return Ok(plan);
    }
    let longest = longest_seconds(limit, fps, audio.is_some()).floor() as u64;
    anyhow::bail!(
        "couldn't fit this under {} MB: about {} min {} s is the longest that fits",
        limit as f64 / 1_000_000.0,
        longest / 60,
        longest % 60
    )
}

pub fn already_small(probe: &Probe, bytes: u64, limit: u64, plan: &VideoPlan) -> bool {
    probe
        .format
        .format_name
        .split(',')
        .any(|name| name == "mp4")
        // ffprobe names QuickTime and MP4 with the same format_name family. Its ftyp brand
        // distinguishes a real MOV, which still needs a sharing MP4 beside it.
        && !probe.format.tags.get("major_brand").is_some_and(|brand| brand.trim() == "qt")
        && bytes < limit
        && !has_location(probe)
        && probe.streams.len() == 1 + usize::from(plan.audio_index.is_some())
        && plan.copy_video
        && (plan.audio_index.is_none() || plan.copy_audio)
}

pub fn retry_rate(rate: f64, limit: u64, actual: u64) -> f64 {
    // Design's single correction, with the second file measured again before publication.
    rate * 0.95 * limit as f64 / actual as f64
}

#[cfg(test)]
mod tests;

/// A compliant MP4 already under the byte limit needs no ladder or re-encode, even when it is long.
/// The ladder's quality floors govern new encodes, not a user's already-small original.
pub fn already_shareable(probe: &Probe, bytes: u64, limit: u64) -> bool {
    if bytes > limit || has_location(probe) {
        return false;
    }
    let videos: Vec<_> = probe.streams.iter().filter(|s| is_video(s)).collect();
    let audio: Vec<_> = probe
        .streams
        .iter()
        .filter(|s| s.codec_type == "audio")
        .collect();
    if videos.len() != 1 || audio.len() > 1 || probe.streams.len() != 1 + audio.len() {
        return false;
    }
    let video = videos[0];
    video.codec_name == "h264"
        && matches!(video.pix_fmt.as_str(), "yuv420p" | "yuvj420p")
        && !hdr_or_deep(video)
        && video.width > 0
        && video.height > 0
        && video.width.max(video.height) <= 1920
        && video.width.min(video.height) <= 1080
        && frame_rate(video).is_some_and(|fps| fps <= MAX_FPS)
        && bitrate_kbps(video).is_some_and(|rate| rate <= 8000.0)
        && audio.iter().all(|s| {
            s.codec_name == "aac"
                && (1..=2).contains(&s.channels)
                && bitrate_kbps(s).is_some_and(|rate| rate <= 128.0)
        })
}
