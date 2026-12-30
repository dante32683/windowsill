//! The MediaComposition path, with no ffmpeg tools given.

#![cfg(windows)]
mod common;

use common::{FRAME, TempDir, tools_or_skip};
use std::sync::atomic::AtomicBool;
use trim::Keep;
use trim_win::{Error, trim_file};

#[test]
fn media_composition_trims_an_h264_mp4() {
    // ffmpeg only generates the sample and measures the result; the trim itself gets tools = None.
    let Some(tools) = tools_or_skip("MediaComposition") else {
        return;
    };
    let dir = TempDir::new("compose");
    let source = dir.join("src.mp4");
    assert!(tools.make_video(&source, 10, "640x360", 60, &["-c:v", "libx264"]));
    let output = dir.join("out.mp4");
    let cancel = AtomicBool::new(false);
    let result = trim_file(
        &source,
        Keep {
            start: 1.5,
            end: 7.3,
        },
        &output,
        None,
        &cancel,
    );
    match result {
        Ok(()) => {
            let got = tools.duration(&output);
            assert!((got - 5.8).abs() <= FRAME, "duration {got}, expected 5.8");
        }
        Err(Error::Compose(why)) => {
            eprintln!("SKIPPED MediaComposition: unavailable in this process: {why}");
        }
        Err(other) => panic!("{other:?}"),
    }
}

/// Muxes `plain` with an extra stream into `source` (`extra` is the ffmpeg input and map arguments for it).
fn with_extra_stream(
    tools: &common::Tools,
    plain: &std::path::Path,
    source: &std::path::Path,
    extra: &[&str],
) {
    let plain = plain.to_string_lossy();
    let source = source.to_string_lossy();
    let mut args = vec!["-i", &*plain];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["-c", "copy", "-c:s", "mov_text", &*source]);
    tools.run(&args);
}

/// With no ffmpeg, the re-encode is the only backend; a stream it would drop refuses the trim before it renders.
fn assert_refused_without_tools(source: &std::path::Path, output: &std::path::Path, what: &str) {
    let result = trim_file(
        source,
        Keep {
            start: 1.0,
            end: 4.0,
        },
        output,
        None,
        &AtomicBool::new(false),
    );
    match result {
        Err(Error::Unkept(why)) => assert!(why.contains(what), "{why}"),
        other => panic!("expected a refusal naming {what}, got {other:?}"),
    }
    assert!(!output.exists());
}

#[test]
fn media_composition_refuses_a_clip_with_subtitles() {
    let Some(tools) = tools_or_skip("MediaComposition subtitles") else {
        return;
    };
    let dir = TempDir::new("compose-subtitles");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(&plain, 6, "320x180", 60, &["-c:v", "libx264"]));
    let srt = dir.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:03,000\nhello\n").unwrap();
    let source = dir.join("src.mp4");
    let srt = srt.to_string_lossy();
    with_extra_stream(
        &tools,
        &plain,
        &source,
        &["-i", &srt, "-map", "0", "-map", "1"],
    );
    assert_refused_without_tools(&source, &dir.join("out.mp4"), "subtitles");
}

#[test]
fn media_composition_refuses_a_second_audio_track() {
    let Some(tools) = tools_or_skip("MediaComposition audio tracks") else {
        return;
    };
    let dir = TempDir::new("compose-tracks");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(&plain, 6, "320x180", 60, &["-c:v", "libx264"]));
    let source = dir.join("src.mp4");
    with_extra_stream(
        &tools,
        &plain,
        &source,
        &["-map", "0:v", "-map", "0:a", "-map", "0:a"],
    );
    assert_refused_without_tools(&source, &dir.join("out.mp4"), "2 audio tracks");
}
