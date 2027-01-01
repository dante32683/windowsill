//! "More formats" conversions from a video: audio extraction and animated GIF.
//! These drop streams on purpose, so they have their own arguments and a
//! validation that checks only what the output should contain. The output is
//! always a new file beside the video (apps/flip/docs/design.md, More formats).
//! Animated GIF to MP4/WebM needs no special handling: it runs the normal video
//! encoding path, which already pads to even dimensions for yuv420p.
use super::*;

// Flip policy (docs/design.md, More formats): GIFs are capped at 15 fps and 640 px
// wide to keep GIFs small enough to share.
const GIF_MAX_FPS: f64 = 15.0;
const GIF_MAX_WIDTH_PX: u32 = 640;

pub(super) fn convert(
    plan: &Plan,
    before: &Probe,
    output: &Path,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
) -> Result<Probe> {
    let (kept, expected_codec) = if plan.target == Format::Gif {
        let video = before
            .streams
            .iter()
            .find(|s| s.codec_type == "video" && !attached(s))
            .context(NO_VIDEO_TRACK)?;
        convert_gif(plan, before, video, output, callback, cancellation)?;
        // GIF stores no tags, rotation is applied by the filter, and it has no flags.
        let mut video = video.clone();
        video.tags.clear();
        video.side_data_list.clear();
        video.disposition.clear();
        let kept = Probe {
            streams: vec![video],
            format: ProbeFormat {
                duration: before.format.duration.clone(),
                tags: Default::default(),
                ..Default::default()
            },
            chapters: Vec::new(),
        };
        (kept, "gif".to_owned())
    } else {
        let (audio, copy) = audio_source(before, plan.target)?;
        let args = audio_args(audio, plan.target, copy);
        let (status, message) = run_ffmpeg(
            &[&plan.input],
            &args,
            output,
            before.duration(),
            callback,
            cancellation,
        )?;
        ensure!(status.success(), "ffmpeg: {}", message.trim());
        let expected = if copy {
            audio.codec_name.clone()
        } else {
            probed_codec_name(audio_encoder(plan.target)).to_owned()
        };
        let kept = Probe {
            streams: vec![audio.clone()],
            format: before.format.clone(),
            chapters: Vec::new(),
        };
        (kept, expected)
    };
    let after = probe_cancellable(output, cancellation)?;
    validate(&kept, &after, plan.target)?;
    ensure!(
        after.streams[0].codec_name == expected_codec,
        "unexpected codec in stream 0"
    );
    Ok(after)
}

/// The one audio stream to extract, and whether it can be copied unchanged.
/// M4A copies AAC (and ALAC, which M4A also holds); every other audio target encodes.
fn audio_source(before: &Probe, target: Format) -> Result<(&Stream, bool)> {
    let mut audio = before.streams.iter().filter(|s| s.codec_type == "audio");
    let first = audio.next().context(NO_AUDIO_TRACK)?;
    ensure!(audio.next().is_none(), MULTIPLE_AUDIO_TRACKS);
    Ok((first, target == Format::M4a && fits(first, Format::M4a)))
}

/// Maps only the audio stream. Chapters are dropped; title and other tags carry over.
fn audio_args(audio: &Stream, target: Format, copy: bool) -> Vec<String> {
    let mut args: Vec<String> = [
        "-map",
        &format!("0:{}", audio.index),
        "-map_metadata",
        "0",
        "-map_chapters",
        "-1",
    ]
    .map(Into::into)
    .to_vec();
    args.extend(disposition_args(0, audio));
    if copy {
        args.extend(["-c:0".into(), "copy".into()]);
    } else {
        args.extend(audio_encoder_args(target, 0));
    }
    if target == Format::M4a {
        args.extend(["-movflags".into(), "+faststart+use_metadata_tags".into()]);
    }
    args
}

/// Two passes keep memory flat on long videos: the first writes a palette image,
/// the second dithers with it.
fn convert_gif(
    plan: &Plan,
    before: &Probe,
    video: &Stream,
    output: &Path,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
) -> Result<()> {
    let palette = crate::encoding_temp::Output::new(
        output.parent().context("output has no parent")?,
        "png",
        None,
    )?;
    let filter = gif_filter(video);
    let duration = before.duration();
    // Each pass reports half of the total progress.
    let first_half = |p: Progress| callback(scaled_progress(p, 0.0));
    let second_half = |p: Progress| callback(scaled_progress(p, 0.5));
    let first = [
        "-map".to_owned(),
        format!("0:{}", video.index),
        "-vf".into(),
        format!("{filter},palettegen"),
        "-update".into(),
        "1".into(),
    ];
    let (status, message) = run_ffmpeg(
        &[&plan.input],
        &first,
        &palette,
        duration,
        &first_half,
        cancellation,
    )?;
    ensure!(status.success(), "ffmpeg: {}", message.trim());
    let second = [
        "-filter_complex".to_owned(),
        format!(
            "[0:{}]{filter}[frames];[frames][1:v]paletteuse[out]",
            video.index
        ),
        "-map".into(),
        "[out]".into(),
        "-map_metadata".into(),
        "-1".into(),
        "-map_chapters".into(),
        "-1".into(),
        "-loop".into(),
        "0".into(),
    ];
    let (status, message) = run_ffmpeg(
        &[&plan.input, &palette],
        &second,
        output,
        duration,
        &second_half,
        cancellation,
    )?;
    ensure!(status.success(), "ffmpeg: {}", message.trim());
    Ok(())
}

fn scaled_progress(p: Progress, offset: f64) -> Progress {
    Progress {
        fraction: p.fraction.map(|f| offset + f / 2.0),
        ..p
    }
}

/// Caps the rate only when the source is faster (or unknown), so slow clips are
/// not padded with duplicate frames, and never upscales.
fn gif_filter(video: &Stream) -> String {
    let scale = format!("scale=w='min({GIF_MAX_WIDTH_PX},iw)':h=-1:flags=lanczos");
    match frame_rate(&video.avg_frame_rate) {
        Some(rate) if rate <= GIF_MAX_FPS => scale,
        _ => format!("fps={GIF_MAX_FPS},{scale}"),
    }
}

fn frame_rate(rational: &str) -> Option<f64> {
    let (numerator, denominator) = rational.split_once('/')?;
    let (numerator, denominator) = (
        numerator.parse::<f64>().ok()?,
        denominator.parse::<f64>().ok()?,
    );
    (denominator > 0.0 && numerator > 0.0).then_some(numerator / denominator)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_with(streams: &[(&str, &str)]) -> Probe {
        Probe {
            streams: streams
                .iter()
                .enumerate()
                .map(|(index, (kind, codec))| Stream {
                    index: index as u32,
                    codec_type: (*kind).into(),
                    codec_name: (*codec).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn audio_extraction_needs_exactly_one_audio_stream() {
        let none = video_with(&[("video", "h264")]);
        let error = audio_source(&none, Format::Mp3).unwrap_err();
        assert_eq!(error.to_string(), NO_AUDIO_TRACK);
        let two = video_with(&[("video", "h264"), ("audio", "aac"), ("audio", "aac")]);
        let error = audio_source(&two, Format::Mp3).unwrap_err();
        assert_eq!(error.to_string(), MULTIPLE_AUDIO_TRACKS);
    }

    #[test]
    fn only_m4a_copies_aac_and_everything_else_encodes() {
        let aac = video_with(&[("video", "h264"), ("audio", "aac")]);
        assert!(audio_source(&aac, Format::M4a).unwrap().1);
        assert!(!audio_source(&aac, Format::Mp3).unwrap().1);
        assert!(!audio_source(&aac, Format::Flac).unwrap().1);
        let ac3 = video_with(&[("video", "h264"), ("audio", "ac3")]);
        let (stream, copy) = audio_source(&ac3, Format::M4a).unwrap();
        assert!(!copy);
        let args = audio_args(stream, Format::M4a, copy);
        assert!(args.windows(2).any(|pair| pair == ["-c:0", "aac"]));
        let (stream, copy) = audio_source(&aac, Format::M4a).unwrap();
        let args = audio_args(stream, Format::M4a, copy);
        assert!(args.windows(2).any(|pair| pair == ["-c:0", "copy"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:1"]));
    }

    #[test]
    fn gif_filter_caps_fast_sources_and_leaves_slow_ones() {
        let mut video = Stream {
            avg_frame_rate: "30000/1001".into(),
            ..Default::default()
        };
        assert!(gif_filter(&video).starts_with("fps=15,scale="));
        video.avg_frame_rate = "12/1".into();
        assert!(gif_filter(&video).starts_with("scale="));
        video.avg_frame_rate = "0/0".into();
        assert!(gif_filter(&video).starts_with("fps=15,"));
        assert!(gif_filter(&video).contains("min(640,iw)"));
    }

    #[test]
    fn extraction_validation_checks_only_the_kept_stream() {
        let before = video_with(&[("video", "h264"), ("audio", "aac")]);
        let kept = Probe {
            streams: vec![before.streams[1].clone()],
            ..Default::default()
        };
        // The output holds exactly the audio stream.
        assert!(validate(&kept, &kept, Format::Mp3).is_ok());
        // The full video does not match an extraction, and a missing stream fails too.
        assert!(validate(&before, &kept, Format::Mp3).is_err());
        let empty = Probe::default();
        assert!(validate(&kept, &empty, Format::Mp3).is_err());
    }
}
