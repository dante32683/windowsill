use super::*;
use crate::media::{self, Probe, Stream};
use std::process::Command;

// Admission is 800 MB for the whole child job. The 4K Pixel sample measured 743 MB with
// one decoder thread, four NVENC surfaces, no B frames, and no delayed output (p6).
// Defaults of two decoder threads/eight surfaces exceeded the budget before scoring.
const CODEC_THREADS: &str = "1";
const NVENC_SURFACES: &str = "4";

#[derive(Debug)]
pub(super) struct HardwareFailure(pub String);
impl std::fmt::Display for HardwareFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for HardwareFailure {}

/// All quality options address one output stream, so copied audio and thumbnails are untouched.
pub(super) fn quality_args(choice: &Choice, quality: u8, output_index: usize) -> Vec<String> {
    let indexed = |name: &str| format!("-{name}:{output_index}");
    let mut args = vec![
        indexed("c"),
        choice.encoder.clone(),
        indexed("pix_fmt"),
        "yuv420p".into(),
        indexed("threads"),
        CODEC_THREADS.into(),
    ];
    let q = quality.to_string();
    if choice.encoder.ends_with("_nvenc") {
        args.extend([
            indexed("preset"),
            "p6".into(),
            indexed("rc"),
            "vbr".into(),
            indexed("cq"),
            q,
            indexed("b"),
            "0".into(),
            indexed("rc-lookahead"),
            "0".into(),
            indexed("surfaces"),
            NVENC_SURFACES.into(),
            indexed("bf"),
            "0".into(),
            indexed("delay"),
            "0".into(),
        ]);
    } else if choice.encoder.ends_with("_qsv") {
        args.extend([
            indexed("preset"),
            "slow".into(),
            indexed("global_quality"),
            q,
            indexed("async_depth"),
            "2".into(),
            // A Pixel Motion clip declaring 29.75 fps but timed at 15 fps came out of hevc_qsv with
            // duplicate, out-of-order B-frame PTS (0, 538, 269, 202, 202) and failed muxing; without B
            // frames they follow the source (laptop Arc 140V, 2026-11-15).
            indexed("bf"),
            "0".into(),
        ]);
    } else if choice.encoder.ends_with("_amf") {
        args.extend([
            indexed("quality"),
            "quality".into(),
            indexed("rc"),
            "cqp".into(),
            indexed("qp_i"),
            q.clone(),
            indexed("qp_p"),
            q.clone(),
            indexed("async_depth"),
            "2".into(),
        ]);
        // HEVC AMF exposes I/P quantizers only; H.264 and AV1 also expose B.
        if choice.codec != Codec::Hevc {
            args.extend([indexed("qp_b"), q]);
        }
    } else if choice.encoder == "libvpx-vp9" {
        args.extend([
            indexed("crf"),
            q,
            indexed("b"),
            "0".into(),
            indexed("deadline"),
            "good".into(),
            indexed("cpu-used"),
            "2".into(),
            indexed("lag-in-frames"),
            "8".into(),
        ]);
    } else {
        args.extend([
            indexed("preset"),
            "slow".into(),
            indexed("crf"),
            q,
            indexed("rc-lookahead"),
            "8".into(),
        ]);
    }
    args
}

fn input_command(input: &Path, window: Option<Window>) -> Result<Command> {
    let mut command = media::command("ffmpeg")?;
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-filter_threads",
        "1",
        "-filter_complex_threads",
        "1",
        "-err_detect",
        "explode",
        "-threads",
        CODEC_THREADS,
    ]);
    if window.is_none() {
        command.arg("-copyts");
    }
    if let Some(window) = window {
        command.args(["-ss", &window.start.to_string()]);
    }
    command
        .arg("-noautorotate")
        .arg("-i")
        .arg(input)
        .arg("-xerror");
    if let Some(window) = window {
        command.args(["-t", &window.seconds.to_string()]);
    }
    Ok(command)
}

fn run(
    mut command: Command,
    output: &Path,
    choice: &Choice,
    seconds: f64,
    progress: &dyn Fn(media::Progress),
    cancellation: &Cancellation,
) -> Result<()> {
    command
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(output);
    let mut parser = media::ProgressParser::default();
    let mut pending = Vec::new();
    let (status, message) = media::child::run_with_memory_budget(
        &mut command,
        cancellation,
        |bytes| {
            pending.extend_from_slice(bytes);
            while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                if let Some(value) =
                    parser.line(&String::from_utf8_lossy(&pending[..end]), Some(seconds))
                {
                    progress(value);
                }
                pending.drain(..=end);
            }
        },
        crate::images::IMAGE_MEMORY_BUDGET,
    )?;
    if !status.success() && choice.hardware() && media::hardware_failure(&message, &choice.encoder)
    {
        return Err(HardwareFailure(message).into());
    }
    ensure!(
        status.success() && message.trim().is_empty(),
        "ffmpeg: {}",
        message.trim()
    );
    Ok(())
}

pub(super) fn sample(
    job: &Job<'_>,
    output: &Path,
    window: Window,
    choice: &Choice,
    quality: u8,
) -> Result<()> {
    let mut command = input_command(&job.plan.input, Some(window))?;
    command.args([
        "-map",
        &format!("0:{}", job.video.index),
        "-an",
        "-sn",
        "-dn",
    ]);
    command.args(quality_args(choice, quality, 0));
    command.args([
        "-fps_mode:v:0",
        "passthrough",
        "-enc_time_base:v:0",
        "demux",
        "-map_metadata",
        "-1",
        "-f",
        "matroska",
    ]);
    run(
        command,
        output,
        choice,
        window.seconds,
        &|_| {},
        job.cancellation,
    )
}

pub(super) fn full(job: &Job<'_>, output: &Path, choice: &Choice, quality: u8) -> Result<()> {
    let mut command = input_command(&job.plan.input, None)?;
    let mut args = media::encoding_args(&job.before, job.plan.target, Preset::Normal, None)?;
    let output_index = job
        .before
        .streams
        .iter()
        .position(|stream| stream.index == job.video.index)
        .context("video stream disappeared")?;
    args.extend(quality_args(choice, quality, output_index));
    args.extend([format!("-fps_mode:{output_index}"), "passthrough".into()]);
    // passthrough prevents duplicating/dropping frames, but the encoder otherwise still rounds
    // their PTS to 1/framerate. Pixel VFR footage needs its demuxer time base (including A/V offset).
    args.extend([format!("-enc_time_base:{output_index}"), "demux".into()]);
    args.extend(["-avoid_negative_ts".into(), "disabled".into()]);
    strip_location_args(&job.before, &mut args);
    command.args(args);
    run(
        command,
        output,
        choice,
        job.seconds,
        job.progress,
        job.cancellation,
    )
}

fn strip_location_args(probe: &Probe, args: &mut Vec<String>) {
    for key in probe
        .format
        .tags
        .keys()
        .filter(|key| crate::sharing::location_key(key))
    {
        args.extend(["-metadata".into(), format!("{key}=")]);
    }
    for (index, stream) in probe.streams.iter().enumerate() {
        for key in stream
            .tags
            .keys()
            .filter(|key| crate::sharing::location_key(key))
        {
            args.extend([format!("-metadata:s:{index}"), format!("{key}=")]);
        }
    }
    for (index, chapter) in probe.chapters.iter().enumerate() {
        if let Some(tags) = chapter.get("tags").and_then(serde_json::Value::as_object) {
            for key in tags.keys().filter(|key| crate::sharing::location_key(key)) {
                args.extend([format!("-metadata:c:{index}"), format!("{key}=")]);
            }
        }
    }
}

fn without_location(probe: &Probe) -> Probe {
    let mut probe = probe.clone();
    probe
        .format
        .tags
        .retain(|key, _| !crate::sharing::location_key(key));
    for stream in &mut probe.streams {
        stream
            .tags
            .retain(|key, _| !crate::sharing::location_key(key));
    }
    for chapter in &mut probe.chapters {
        if let Some(tags) = chapter
            .get_mut("tags")
            .and_then(serde_json::Value::as_object_mut)
        {
            tags.retain(|key, _| !crate::sharing::location_key(key));
        }
    }
    probe
}

pub(super) fn validate(job: &Job<'_>, output: &Path, choice: &Choice) -> Result<()> {
    let after = media::probe_cancellable(output, job.cancellation)?;
    ensure!(
        !crate::sharing::has_location(&after),
        "the candidate kept location tags"
    );
    for chapter in &after.chapters {
        if let Some(tags) = chapter.get("tags").and_then(serde_json::Value::as_object) {
            ensure!(
                !tags.keys().any(|key| crate::sharing::location_key(key)),
                "the candidate kept chapter location tags"
            );
        }
    }
    media::validate(&without_location(&job.before), &after, job.plan.target)?;
    // The preset's tag promise is stricter than the normal conversion validator's historical
    // exemptions for creation time, vendor strings, and titles on some muxers.
    preserve_tags(&job.before.format.tags, &after.format.tags)?;
    for (source, result) in job.before.streams.iter().zip(&after.streams) {
        preserve_tags(&source.tags, &result.tags)?;
        if source.index == job.video.index {
            ensure!(
                result.codec_name == choice.codec.name()
                    && result.width == source.width
                    && result.height == source.height,
                "the candidate changed video dimensions or used the wrong codec"
            );
        } else {
            ensure!(
                source.codec_name == result.codec_name,
                "a copied stream changed codec"
            );
            for (name, a, b) in [
                (
                    "sample rate",
                    source.sample_rate.as_str(),
                    result.sample_rate.as_str(),
                ),
                (
                    "channel layout",
                    source.channel_layout.as_str(),
                    result.channel_layout.as_str(),
                ),
            ] {
                ensure!(
                    a.is_empty() || a == "unknown" || a == b,
                    "a copied stream changed its {name}"
                );
            }
            ensure!(
                source.channels == result.channels,
                "a copied stream changed channel count"
            );
        }
    }
    Ok(())
}

fn preserve_tags(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    for (key, value) in before {
        let name = key.to_ascii_lowercase();
        // These describe the new bitstream/container, rather than retained user metadata.
        if crate::sharing::location_key(key)
            || matches!(
                name.as_str(),
                "encoder"
                    | "duration"
                    | "bps"
                    | "major_brand"
                    | "minor_version"
                    | "compatible_brands"
            )
            || name.starts_with("number_of_")
            || name.starts_with("_statistics_")
            || (name == "language" && value == "und")
        {
            continue;
        }
        ensure!(
            after
                .iter()
                .any(|(other, actual)| key.eq_ignore_ascii_case(other) && actual == value),
            "{key} metadata changed during conversion"
        );
    }
    Ok(())
}

/// Packet payload hashes of copied streams. Timestamp fields are kept in the fingerprint so an A/V
/// shift cannot pass merely because the audio packets themselves survived.
pub(super) fn copied_fingerprint(
    input: &Path,
    probe: &Probe,
    video_index: u32,
    cancellation: &Cancellation,
) -> Result<Option<(u64, u64, u64)>> {
    let streams: Vec<&Stream> = probe
        .streams
        .iter()
        .filter(|stream| stream.index != video_index)
        .collect();
    if streams.is_empty() {
        return Ok(None);
    }
    let mut command = media::command("ffmpeg")?;
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-copyts",
            "-err_detect",
            "explode",
            "-i",
        ])
        .arg(input)
        .arg("-xerror");
    for stream in streams {
        command.args(["-map", &format!("0:{}", stream.index)]);
    }
    command.args(["-c", "copy", "-f", "framehash", "-hash", "sha256", "-"]);
    let mut fingerprint = media::lossless::Fingerprint::new();
    let (status, error) = media::child::run(&mut command, cancellation, |bytes| {
        fingerprint.add(bytes);
    })?;
    ensure!(
        status.success() && error.trim().is_empty(),
        "couldn't verify copied streams: {}",
        error.trim()
    );
    Ok(Some(fingerprint.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn constant_quality_modes_use_the_encoder_scale_and_target_only_one_stream() {
        for (encoder, codec, option) in [
            ("hevc_nvenc", Codec::Hevc, "-cq:2"),
            ("av1_qsv", Codec::Av1, "-global_quality:2"),
            ("h264_amf", Codec::H264, "-qp_p:2"),
            ("libx264", Codec::H264, "-crf:2"),
            ("libvpx-vp9", Codec::Vp9, "-crf:2"),
        ] {
            let args = quality_args(
                &Choice {
                    codec,
                    encoder: encoder.into(),
                },
                25,
                2,
            );
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == option && pair[1] == "25")
            );
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.starts_with("-s:") || arg.starts_with("-filter"))
            );
            // Hardware B frames mistimed VFR Pixel footage (NVENC memory, QSV timestamps).
            if encoder.ends_with("_nvenc") || encoder.ends_with("_qsv") {
                assert!(
                    args.windows(2)
                        .any(|pair| pair[0] == "-bf:2" && pair[1] == "0")
                );
            }
        }
    }
}
