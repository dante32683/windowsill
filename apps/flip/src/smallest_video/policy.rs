//! Pure video search policy; quantizers run in the opposite direction to image quality.
use crate::plan::Format;
use serde::Serialize;

pub const AIM: f64 = 96.0;
pub const MEAN_FLOOR: f64 = 95.0;
pub const WINDOW_FLOOR: f64 = 93.0;
pub const MAX_ROUNDS: usize = 3;
const DEFAULT_SLOPE: f64 = -1.0;
const WINDOW_SECONDS: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Window {
    pub start: f64,
    pub seconds: f64,
}
pub fn windows(seconds: f64) -> Vec<Window> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Vec::new();
    }
    if seconds <= 4.0 {
        return vec![Window {
            start: 0.0,
            seconds,
        }];
    }
    let count = if seconds <= 30.0 {
        1
    } else if seconds <= 300.0 {
        3
    } else {
        4
    };
    let part = seconds / f64::from(count);
    (0..count)
        .map(|index| Window {
            start: part * (f64::from(index) + 0.5) - WINDOW_SECONDS / 2.0,
            seconds: WINDOW_SECONDS,
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    Vp9,
}
impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::Vp9 => "vp9",
        }
    }
    fn from_source(source: &str) -> Option<Self> {
        match source {
            "h264" => Some(Self::H264),
            "hevc" => Some(Self::Hevc),
            "av1" => Some(Self::Av1),
            "vp9" => Some(Self::Vp9),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub codec: Codec,
    pub encoder: String,
}
impl Choice {
    pub fn default_quality(&self) -> u8 {
        match self.encoder.as_str() {
            "libx264" => 22,
            "libvpx-vp9" => 30,
            _ => match self.codec {
                Codec::H264 => 23,
                Codec::Hevc => 25,
                Codec::Av1 => 28,
                Codec::Vp9 => 30,
            },
        }
    }
    pub fn max_quality(&self) -> u8 {
        if self.codec == Codec::Vp9 { 63 } else { 51 }
    }
    pub fn hardware(&self) -> bool {
        !matches!(self.encoder.as_str(), "libx264" | "libvpx-vp9")
    }
}

fn allowed(codec: Codec, target: Format) -> bool {
    match target {
        Format::Mp4 | Format::Mov => codec != Codec::Vp9,
        Format::Mkv => true,
        Format::Webm => matches!(codec, Codec::Vp9 | Codec::Av1),
        _ => false,
    }
}
fn encoder_for(codec: Codec, working: &[String]) -> Option<Choice> {
    if codec == Codec::Vp9 {
        return Some(Choice {
            codec,
            encoder: "libvpx-vp9".into(),
        });
    }
    let prefix = format!("{}_", codec.name());
    working
        .iter()
        .find(|encoder| {
            encoder.starts_with(&prefix) || (codec == Codec::H264 && encoder.as_str() == "libx264")
        })
        .map(|encoder| Choice {
            codec,
            encoder: encoder.clone(),
        })
}
/// `working` is already ordered by calibration's ranking for each codec.
pub fn choose(source: &str, target: Format, newer: bool, working: &[String]) -> Option<Choice> {
    if newer {
        for codec in [Codec::Av1, Codec::Hevc, Codec::H264] {
            if allowed(codec, target)
                && let Some(choice) = encoder_for(codec, working)
            {
                return Some(choice);
            }
        }
    } else if let Some(codec) = Codec::from_source(source)
        && allowed(codec, target)
        && let Some(choice) = encoder_for(codec, working)
    {
        return Some(choice);
    }
    if target == Format::Webm {
        encoder_for(Codec::Vp9, working)
    } else if target.is_video() {
        encoder_for(Codec::H264, working)
    } else {
        None
    }
}
pub fn software(target: Format) -> Choice {
    if target == Format::Webm {
        Choice {
            codec: Codec::Vp9,
            encoder: "libvpx-vp9".into(),
        }
    } else {
        Choice {
            codec: Codec::H264,
            encoder: "libx264".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub mean: f64,
    pub min: f64,
    pub windows: Vec<f64>,
}
impl Score {
    pub fn from_windows(windows: Vec<f64>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !windows.is_empty() && windows.iter().all(|score| score.is_finite()),
            "invalid VMAF window score"
        );
        let mean = windows.iter().sum::<f64>() / windows.len() as f64;
        let min = windows.iter().copied().fold(f64::INFINITY, f64::min);
        Ok(Self { mean, min, windows })
    }
    pub fn passes(&self) -> bool {
        !self.windows.is_empty()
            && self
                .windows
                .iter()
                .all(|score| score.is_finite() && *score >= WINDOW_FLOOR)
            && self.mean.is_finite()
            && self.min.is_finite()
            && self.mean >= MEAN_FLOOR
            && self.min >= WINDOW_FLOOR
    }
    pub fn in_band(&self) -> bool {
        self.passes() && (95.5..=97.0).contains(&self.mean)
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Round {
    pub quality: u8,
    pub score: Score,
    pub predicted_ratio: f64,
}

fn slope(rounds: &[Round]) -> f64 {
    if let [.., a, b] = rounds
        && a.quality != b.quality
    {
        let slope = (b.score.mean - a.score.mean) / (f64::from(b.quality) - f64::from(a.quality));
        if slope.is_finite() && slope < 0.0 {
            return slope;
        }
    }
    DEFAULT_SLOPE
}
pub fn estimate(rounds: &[Round], max: u8) -> Option<u8> {
    let last = rounds.last()?;
    let value = (f64::from(last.quality) + (AIM - last.score.mean) / slope(rounds)).round();
    (value.is_finite() && value >= 1.0 && value <= f64::from(max)).then_some(value as u8)
}
pub fn next(rounds: &[Round], start: u8, max: u8) -> Option<u8> {
    let Some(last) = rounds.last() else {
        return Some(start.clamp(1, max));
    };
    if rounds.len() >= MAX_ROUNDS || last.score.in_band() {
        return None;
    }
    let mut value = f64::from(last.quality) + (AIM - last.score.mean) / slope(rounds);
    if let [.., a, b] = rounds
        && (a.score.mean - AIM).signum() != (b.score.mean - AIM).signum()
    {
        value = value.clamp(
            f64::from(a.quality.min(b.quality)),
            f64::from(a.quality.max(b.quality)),
        );
    }
    // A good average cannot leave a bad window uncorrected. Tighten at least two steps in that case.
    if last.score.min < WINDOW_FLOOR {
        value = value.min(f64::from(last.quality) - 2.0);
    }
    let quality = value.round().clamp(1.0, f64::from(max)) as u8;
    (!rounds.iter().any(|round| round.quality == quality)).then_some(quality)
}
pub fn corrective_quality(quality: u8, score: &Score, rounds: &[Round]) -> u8 {
    let deficit = (AIM - score.mean).max(WINDOW_FLOOR - score.min).max(0.0);
    let correction = (deficit / -slope(rounds)).ceil().max(2.0) as u8;
    quality.saturating_sub(correction).max(1)
}
pub fn predicted_ratio(encoded_video: u64, source_video: u64, source_other: u64) -> Option<f64> {
    if source_video == 0 {
        return None;
    }
    Some((encoded_video as f64 + source_other as f64) / (source_video as f64 + source_other as f64))
}

#[cfg(test)]
mod tests;
