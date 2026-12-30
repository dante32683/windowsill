use super::*;
use anyhow::Context;

/// First video/audio only. Sharing intentionally drops extra tracks and chapters; originals stay intact.
pub(super) fn arguments(before: &media::Probe, plan: &VideoPlan, encoder: &str) -> Vec<String> {
    let mut args = vec!["-map".into(), format!("0:{}", plan.video_index)];
    if let Some(audio) = plan.audio_index {
        args.extend(["-map".into(), format!("0:{audio}")]);
    }
    args.extend(["-map_metadata", "-1", "-map_chapters", "-1"].map(str::to_owned));
    // Reattach non-location metadata explicitly at each scope. This avoids muxer-specific implicit
    // propagation of a source's GPS tags, including when the streams themselves are copied.
    for (key, value) in &before.format.tags {
        if !location_key(key) {
            args.extend(["-metadata".into(), format!("{key}={value}")]);
        }
    }
    for (scope, index) in [("v:0", Some(plan.video_index)), ("a:0", plan.audio_index)] {
        if let Some(stream) =
            index.and_then(|index| before.streams.iter().find(|stream| stream.index == index))
        {
            args.extend([format!("-map_metadata:s:{scope}"), "-1".into()]);
            for (key, value) in &stream.tags {
                if !location_key(key) {
                    args.extend([format!("-metadata:s:{scope}"), format!("{key}={value}")]);
                }
            }
        }
    }
    if plan.copy_video {
        args.extend(["-c:v".into(), "copy".into()]);
    } else {
        let (long, short) = plan.rung.dimensions();
        // Fit landscape and portrait into the same long/short-side bounds, keeping square pixels,
        // aspect ratio, and even 4:2:0 dimensions. ffmpeg applies rotation before this filter.
        let filter = format!(
            "scale=w='if(gte(iw,ih),min(iw,{long}),min(iw,{short}))':h='if(gte(iw,ih),min(ih,{short}),min(ih,{long}))':force_original_aspect_ratio=decrease:force_divisible_by=2:reset_sar=1,fps={}",
            plan.fps
        );
        args.extend([
            "-vf".into(),
            filter,
            "-c:v".into(),
            encoder.into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
            "-profile:v".into(),
            "high".into(),
        ]);
        match encoder {
            "h264_nvenc" => args.extend(
                [
                    "-rc",
                    "vbr",
                    "-multipass",
                    "fullres",
                    "-surfaces",
                    "8",
                    "-rc-lookahead",
                    "0",
                ]
                .map(str::to_owned),
            ),
            "h264_amf" => args.extend(["-rc", "vbr_peak", "-async_depth", "2"].map(str::to_owned)),
            "h264_qsv" => args.extend(["-async_depth", "2"].map(str::to_owned)), // -b:v selects QSV VBR.
            _ => args.extend(["-preset", "fast", "-rc-lookahead", "8"].map(str::to_owned)),
        }
        args.extend(["-threads:v", "2"].map(str::to_owned));
        for (option, multiplier) in [("-b:v", 1.0), ("-maxrate", 1.5), ("-bufsize", 3.0)] {
            args.extend([
                option.into(),
                format!("{:.0}", plan.video_kbps * multiplier * 1000.0),
            ]);
        }
    }
    if plan.audio_index.is_some() {
        if plan.copy_audio {
            args.extend(["-c:a", "copy"].map(str::to_owned));
        } else {
            args.extend([
                "-c:a".into(),
                "aac".into(),
                "-ac".into(),
                "2".into(),
                "-b:a".into(),
                format!("{:.0}", plan.audio_kbps * 1000.0),
            ]);
        }
    }
    args.extend(["-movflags", "+faststart", "-f", "mp4"].map(str::to_owned));
    args
}

pub(super) fn convert(
    plan: &Plan,
    output: &Path,
    limit_bytes: u64,
    callback: &dyn Fn(media::Progress),
    cancellation: &Cancellation,
) -> Result<Outcome> {
    ensure!(plan.target == Format::Mp4, "sharing video writes MP4");
    let before = media::probe_cancellable(&plan.input, cancellation)?;
    if plan.detection.source == "mp4"
        && already_shareable(&before, std::fs::metadata(&plan.input)?.len(), limit_bytes)
    {
        return Ok(Outcome::Unchanged {
            reason: "Already small enough to share".into(),
        });
    }
    let mut selected = video_plan(&before, limit_bytes)?;
    if plan.detection.source == "mp4"
        && already_small(
            &before,
            std::fs::metadata(&plan.input)?.len(),
            limit_bytes,
            &selected,
        )
    {
        return Ok(Outcome::Unchanged {
            reason: "Already small enough to share".into(),
        });
    }
    let mut encoder = if selected.copy_video {
        "libx264"
    } else {
        calibrate(cancellation, callback)?;
        media::hardware(cancellation)?.unwrap_or("libx264")
    };
    let _memory = images::ImageMemory::reserve(images::IMAGE_MEMORY_BUDGET);
    let mut encodes = 0;
    loop {
        cancellation.check()?;
        let args = arguments(&before, &selected, encoder);
        let (status, message) = media::run_ffmpeg_budgeted(
            &[&plan.input],
            &args,
            output,
            Some(selected.seconds),
            callback,
            cancellation,
        )?;
        if !status.success() && encoder != "libx264" && media::hardware_failure(&message, encoder) {
            #[cfg(feature = "presets")]
            let _ = crate::calibration::record_default(encoder, Some(&message), cancellation);
            encoder = "libx264";
            continue;
        }
        ensure!(status.success(), "ffmpeg: {}", message.trim());
        if !selected.copy_video || (selected.audio_index.is_some() && !selected.copy_audio) {
            encodes += 1;
        }
        let actual = std::fs::metadata(output)?.len();
        if actual <= limit_bytes {
            let after = media::probe_cancellable(output, cancellation)?;
            validate(&after, &selected)?;
            #[cfg(feature = "presets")]
            if !selected.copy_video {
                let _ = crate::calibration::record_default(encoder, None, cancellation);
            }
            return Ok(Outcome::Written {
                report: Report {
                    limit_bytes,
                    output_bytes: actual,
                    rung: Some(selected.rung),
                    encodes,
                    copied_video: selected.copy_video,
                    copied_audio: selected.copy_audio,
                },
            });
        }
        ensure!(
            encodes < 2,
            "couldn't fit this under {} MB",
            limit_bytes as f64 / 1_000_000.0
        );
        selected.video_kbps = retry_rate(selected.video_kbps, limit_bytes, actual);
        selected.copy_video = false;
        // A remux that missed the budget can still use hardware for its first encode.
        calibrate(cancellation, callback)?;
        encoder = media::hardware(cancellation)?.unwrap_or("libx264");
    }
}

fn calibrate(cancellation: &Cancellation, callback: &dyn Fn(media::Progress)) -> Result<()> {
    #[cfg(feature = "presets")]
    {
        crate::calibration::calibrate(
            &crate::calibration::Options::default(),
            cancellation,
            &|p| {
                callback(media::Progress {
                    fraction: Some(p.completed as f64 / p.total as f64),
                    seconds: 0.0,
                    frame: None,
                    speed: None,
                })
            },
        )?;
    }
    let _ = callback;
    cancellation.check()
}

fn validate(after: &media::Probe, selected: &VideoPlan) -> Result<()> {
    ensure!(
        !has_location(after),
        "sharing output still carries location metadata"
    );
    ensure!(
        after.streams.len() == 1 + usize::from(selected.audio_index.is_some()),
        "unexpected sharing stream count"
    );
    let video = after
        .streams
        .iter()
        .find(|stream| is_video(stream))
        .context("sharing output has no video")?;
    let (long, short) = selected.rung.dimensions();
    ensure!(
        video.codec_name == "h264" && matches!(video.pix_fmt.as_str(), "yuv420p" | "yuvj420p"),
        "sharing output isn't 8-bit H.264 4:2:0"
    );
    ensure!(
        video.width > 0
            && video.height > 0
            && video.width.max(video.height) <= long
            && video.width.min(video.height) <= short,
        "sharing output exceeds its resolution rung"
    );
    ensure!(
        frame_rate(video).is_some_and(|fps| fps <= MAX_FPS + 0.001),
        "sharing output exceeds 30 fps"
    );
    if selected.audio_index.is_some() {
        let audio = after
            .streams
            .iter()
            .find(|stream| stream.codec_type == "audio")
            .context("sharing output has no audio")?;
        ensure!(
            audio.codec_name == "aac" && (1..=2).contains(&audio.channels),
            "sharing output isn't AAC mono or stereo"
        );
    }
    let duration = after.duration().context("sharing output has no duration")?;
    ensure!(
        (duration - selected.seconds).abs() <= 1.0f64.max(selected.seconds * 0.01),
        "sharing output duration changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_map_first_tracks_and_strip_location_at_both_scopes() {
        let mut probe = media::Probe::default();
        probe
            .format
            .tags
            .insert("location".into(), "private".into());
        probe.format.tags.insert("title".into(), "Trip".into());
        probe.streams.push(media::Stream {
            index: 3,
            tags: [("location-eng".into(), "private".into())].into(),
            ..Default::default()
        });
        let plan = VideoPlan {
            rung: Rung::Sd480,
            seconds: 400.0,
            fps: 30.0,
            video_kbps: 300.0,
            audio_kbps: 48.0,
            video_index: 3,
            audio_index: None,
            copy_video: false,
            copy_audio: false,
        };
        let args = arguments(&probe, &plan, "h264_nvenc");
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:3"]));
        assert!(!args.iter().any(|arg| arg.contains("private")));
        assert!(args.contains(&"title=Trip".into()));
        assert!(args.contains(&"450000".into()));
        assert!(args.contains(&"900000".into()));
        assert!(args.contains(&"fullres".into()));
        assert!(
            args.iter()
                .any(|arg| arg.contains("854") && arg.contains("480"))
        );
    }
}
