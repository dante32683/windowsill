//! The ffmpeg encoder arguments that match a source stream, so a re-encoded piece joins the copied ones with the
//! concat demuxer. Software encoders only: hardware encoders (NVENC, QSV, AMF) are out of scope here, since a piece
//! is a second or two and a software encode is the one that exists on every ffmpeg build.

use crate::error::Error;
use crate::probe::Stream;

/// x264's and x265's speed preset: a piece is a group of pictures, so speed matters more than size.
const X26X_PRESET: &str = "veryfast";
/// SVT-AV1's speed preset (0 slowest to 13 fastest; 8 is its realtime-class default range).
const SVTAV1_PRESET: &str = "8";
/// libaom's `-cpu-used` (0 slowest to 8 fastest, per its docs); 8 keeps a piece quick.
const LIBAOM_CPU_USED: &str = "8";

/// ffprobe's H.264 profile names to x264's `-profile:v` names (x264 `--profile` list).
const H264_PROFILES: [(&str, &str); 7] = [
    ("Baseline", "baseline"),
    ("Constrained Baseline", "baseline"),
    ("Main", "main"),
    ("High", "high"),
    ("High 10", "high10"),
    ("High 4:2:2", "high422"),
    ("High 4:4:4 Predictive", "high444"),
];
/// ffprobe's HEVC profile names to x265's names; other HEVC profiles follow from the pixel format.
const HEVC_PROFILES: [(&str, &str); 3] = [
    ("Main", "main"),
    ("Main 10", "main10"),
    ("Main 12", "main12"),
];

/// The video encoder for a source codec, by name. `has` says whether this ffmpeg build lists an encoder.
pub fn video_encoder(codec: &str, has: &dyn Fn(&str) -> bool) -> Result<&'static str, Error> {
    let candidates: &[&'static str] = match codec {
        "h264" => &["libx264"],
        "hevc" => &["libx265"],
        "av1" => &["libsvtav1", "libaom-av1"],
        other => {
            return Err(Error::Unmatched(format!(
                "no software encoder for video codec {other}"
            )));
        }
    };
    candidates
        .iter()
        .copied()
        .find(|name| has(name))
        .ok_or_else(|| {
            Error::Unmatched(format!(
                "this ffmpeg has no {} encoder",
                candidates.join(" or ")
            ))
        })
}

/// The arguments that encode `stream` like itself with `encoder`.
pub fn video_args(stream: &Stream, encoder: &str) -> Result<Vec<String>, Error> {
    let mut args = vec!["-c:v".to_owned(), encoder.to_owned()];
    let mut push = |flag: &str, value: String| {
        args.push(flag.to_owned());
        args.push(value);
    };
    match encoder {
        "libx264" => {
            push("-preset", X26X_PRESET.into());
            push("-profile:v", mapped_profile(stream, &H264_PROFILES, true)?);
        }
        "libx265" => {
            push("-preset", X26X_PRESET.into());
            push("-x265-params", "log-level=error".into());
            let profile = mapped_profile(stream, &HEVC_PROFILES, false)?;
            if !profile.is_empty() {
                push("-profile:v", profile);
            }
        }
        "libsvtav1" => push("-preset", SVTAV1_PRESET.into()),
        _ => push("-cpu-used", LIBAOM_CPU_USED.into()),
    }
    if let Some(pix_fmt) = &stream.pix_fmt {
        push("-pix_fmt", pix_fmt.clone());
    }
    if stream.width > 0 && stream.height > 0 {
        push("-s", format!("{}x{}", stream.width, stream.height));
    }
    if let Some(rate) = &stream.frame_rate {
        push("-r", rate.clone());
    }
    let bit_rate = stream
        .bit_rate
        .ok_or_else(|| Error::Unmatched("the video stream reports no bitrate".into()))?;
    push("-b:v", bit_rate.to_string());
    Ok(args)
}

/// The profile name for the encoder; an unknown one is an error when `required`, else empty (encoder's choice).
fn mapped_profile(
    stream: &Stream,
    table: &[(&str, &str)],
    required: bool,
) -> Result<String, Error> {
    let Some(profile) = stream.profile.as_deref() else {
        return if required {
            Err(Error::Unmatched(
                "the video stream reports no profile".into(),
            ))
        } else {
            Ok(String::new())
        };
    };
    match table.iter().find(|(name, _)| *name == profile) {
        Some((_, mapped)) => Ok((*mapped).to_owned()),
        None if required => Err(Error::Unmatched(format!("unknown video profile {profile}"))),
        None => Ok(String::new()),
    }
}

/// The arguments that re-encode `stream`, the output's audio stream number `n`, in its own codec at its own rate.
pub fn audio_args(stream: &Stream, n: usize) -> Result<Vec<String>, Error> {
    let encoder = match stream.codec.as_str() {
        "aac" => "aac",
        "mp3" => "libmp3lame",
        "opus" => "libopus",
        other => {
            return Err(Error::Unmatched(format!(
                "no software encoder for audio codec {other}"
            )));
        }
    };
    let mut args = Vec::new();
    let mut push = |flag: &str, value: String| {
        args.push(format!("{flag}:a:{n}"));
        args.push(value);
    };
    push("-c", encoder.to_owned());
    if let Some(rate) = stream.sample_rate {
        push("-ar", rate.to_string());
    }
    if let Some(channels) = stream.channels {
        push("-ac", channels.to_string());
    }
    if let Some(bit_rate) = stream.bit_rate {
        push("-b", bit_rate.to_string());
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h264() -> Stream {
        Stream {
            codec: "h264".into(),
            profile: Some("High".into()),
            pix_fmt: Some("yuv420p".into()),
            width: 640,
            height: 360,
            frame_rate: Some("30/1".into()),
            bit_rate: Some(800_000),
            ..Stream::default()
        }
    }

    #[test]
    fn h264_matches_profile_format_size_rate_and_bitrate() {
        let args = video_args(&h264(), "libx264").unwrap().join(" ");
        assert!(args.contains("-profile:v high"));
        assert!(args.contains("-pix_fmt yuv420p -s 640x360 -r 30/1 -b:v 800000"));
    }

    #[test]
    fn an_unknown_h264_profile_or_codec_is_unmatched() {
        let mut stream = h264();
        stream.profile = Some("Weird".into());
        assert!(matches!(
            video_args(&stream, "libx264"),
            Err(Error::Unmatched(_))
        ));
        assert!(matches!(
            video_encoder("vp9", &|_| true),
            Err(Error::Unmatched(_))
        ));
    }

    #[test]
    fn each_audio_stream_gets_its_own_encoder_arguments() {
        let opus = Stream {
            codec: "opus".into(),
            sample_rate: Some(48_000),
            channels: Some(2),
            ..Stream::default()
        };
        assert_eq!(
            audio_args(&opus, 1).unwrap().join(" "),
            "-c:a:1 libopus -ar:a:1 48000 -ac:a:1 2"
        );
    }

    #[test]
    fn av1_prefers_svt_and_falls_back_to_aom() {
        assert_eq!(video_encoder("av1", &|_| true).unwrap(), "libsvtav1");
        assert_eq!(
            video_encoder("av1", &|n| n == "libaom-av1").unwrap(),
            "libaom-av1"
        );
        assert!(video_encoder("av1", &|_| false).is_err());
    }
}
