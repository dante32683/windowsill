//! "More formats": lossy conversions saved beside the original. Every source is
//! generated in a disposable directory; ffmpeg is required like the other media tests.
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine, media,
    plan::{self, Format, Preset},
    undo::StoreOptions,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const VIDEO_TITLE: &str = "Beach day";
const SOURCE_WIDTH_PX: u32 = 800;
// Flip policy from media/more.rs: GIFs are at most 640 px wide.
const GIF_MAX_WIDTH_PX: u32 = 640;

fn ffmpeg(args: &[&str], output: &Path) {
    let result = media::command("ffmpeg")
        .expect("ffmpeg is required for More formats tests")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

/// An H.264 + AAC clip with a title, `audio_tracks` audio streams (0, 1, or 2).
fn video(dir: &Path, name: &str, audio_tracks: usize) -> PathBuf {
    let path = dir.join(name);
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=800x450:rate=25:duration=1",
    ];
    for _ in 0..audio_tracks {
        args.extend(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"]);
    }
    let title = format!("title={VIDEO_TITLE}");
    args.extend(["-map", "0:v"]);
    let audio_maps: Vec<String> = (1..=audio_tracks).map(|i| format!("{i}:a")).collect();
    for map in &audio_maps {
        args.extend(["-map", map]);
    }
    args.extend([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        "-metadata",
        &title,
        // A phone-style tag outside the standard set.
        "-metadata",
        "com.android.version=14",
    ]);
    ffmpeg(&args, &path);
    path
}

fn engine(dir: &Path) -> Engine {
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

fn leftover_temp_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".flip-")
        })
        .count()
}

#[test]
fn video_extracts_each_audio_format_beside_the_untouched_original() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = video(dir.path(), "clip.mp4", 1);
    let original = fs::read(&input).unwrap();
    let engine = engine(dir.path());
    for (target, codec) in [
        (Format::Mp3, "mp3"),
        (Format::Wav, "pcm_s24le"),
        (Format::Flac, "flac"),
    ] {
        let conversion = engine
            .convert(&input, target, Preset::Normal, &|_| {})
            .unwrap();
        let output = conversion.result.output.clone();
        assert!(conversion.plan.more);
        // The engine canonicalizes paths, so compare the name beside the input.
        assert_eq!(
            output.file_name().unwrap().to_string_lossy(),
            format!("clip.{}", target.extension())
        );
        assert_eq!(fs::read(&input).unwrap(), original, "{target:?}");
        let probe = media::probe(&output).unwrap();
        assert_eq!(probe.streams.len(), 1, "{target:?}");
        assert_eq!(probe.streams[0].codec_type, "audio");
        assert_eq!(probe.streams[0].codec_name, codec, "{target:?}");
        if target == Format::Mp3 {
            let title = probe
                .format
                .tags
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("title"));
            assert_eq!(title.map(|(_, v)| v.as_str()), Some(VIDEO_TITLE));
        }
        // Undo deletes the new file and leaves the video alone.
        assert!(engine.can_undo(&output).unwrap());
        let report = engine.undo_report(&output).unwrap();
        assert!(report.removed);
        assert!(!output.exists());
        assert_eq!(fs::read(&input).unwrap(), original);
    }
    assert_eq!(leftover_temp_files(dir.path()), 0);
}

#[test]
fn video_to_gif_is_capped_in_width_and_drops_audio() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = video(dir.path(), "clip.mp4", 1);
    let engine = engine(dir.path());
    let output = engine
        .convert(&input, Format::Gif, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    assert_eq!(output.file_name().unwrap(), "clip.gif");
    let probe = media::probe(&output).unwrap();
    assert_eq!(probe.streams.len(), 1);
    assert_eq!(probe.streams[0].codec_name, "gif");
    const { assert!(SOURCE_WIDTH_PX > GIF_MAX_WIDTH_PX) };
    assert_eq!(probe.streams[0].width, GIF_MAX_WIDTH_PX);
    assert_eq!(probe.streams[0].height, 360); // 450 * 640 / 800
    assert!(plan::detect(&output).unwrap().animated);
    assert_eq!(leftover_temp_files(dir.path()), 0);
    engine.undo(&output).unwrap();
    assert!(!output.exists());
}

#[test]
fn audio_extraction_refuses_missing_or_extra_tracks_and_plans_over_taken_names() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let silent = video(dir.path(), "silent.mp4", 0);
    let error = engine
        .convert(&silent, Format::Mp3, Preset::Normal, &|_| {})
        .unwrap_err();
    assert!(format!("{error:#}").contains(media::NO_AUDIO_TRACK));
    let two = video(dir.path(), "two.mp4", 2);
    let error = engine
        .convert(&two, Format::Mp3, Preset::Normal, &|_| {})
        .unwrap_err();
    assert!(format!("{error:#}").contains(media::MULTIPLE_AUDIO_TRACKS));
    // A silent video still converts to GIF.
    assert!(
        engine
            .convert(&silent, Format::Gif, Preset::Normal, &|_| {})
            .is_ok()
    );
    let taken = dir.path().join("two.mp3");
    fs::write(&taken, b"someone else's").unwrap();
    // A taken name is numbered when published, not refused: planning still succeeds.
    let planned = engine.plan(&two, Format::Mp3, Preset::Normal).unwrap();
    assert_eq!(planned.output.file_name().unwrap(), "two.mp3");
    assert_eq!(fs::read(&taken).unwrap(), b"someone else's");
    assert_eq!(leftover_temp_files(dir.path()), 0);
}

#[test]
fn animated_gif_becomes_mp4_and_webm_but_a_static_gif_gets_nothing() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    // 101 x 51 is odd on purpose: yuv420p needs even dimensions.
    let animated = dir.path().join("loop.gif");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=101x51:rate=10:duration=1",
        ],
        &animated,
    );
    let still = dir.path().join("still.gif");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=101x51:rate=10:duration=1",
            "-frames:v",
            "1",
        ],
        &still,
    );
    let engine = engine(dir.path());
    assert_eq!(
        engine.more_targets(&animated).unwrap(),
        [Format::Mp4, Format::Webm]
    );
    assert!(engine.more_targets(&still).unwrap().is_empty());
    // The normal GIF targets are unchanged for both.
    assert_eq!(
        engine.targets(&animated).unwrap(),
        engine.targets(&still).unwrap()
    );
    let original = fs::read(&animated).unwrap();
    for (target, codec) in [(Format::Mp4, "h264"), (Format::Webm, "vp9")] {
        let output = engine
            .convert(&animated, target, Preset::Normal, &|_| {})
            .unwrap()
            .result
            .output;
        let probe = media::probe(&output).unwrap();
        assert_eq!(probe.streams.len(), 1);
        assert_eq!(probe.streams[0].codec_name, codec);
        assert_eq!(probe.streams[0].width % 2, 0);
        assert_eq!(probe.streams[0].height % 2, 0);
        assert_eq!(fs::read(&animated).unwrap(), original);
        engine.undo(&output).unwrap();
        assert!(!output.exists());
    }
    // A static GIF cannot be planned for video at all.
    assert!(engine.plan(&still, Format::Mp4, Preset::Normal).is_err());
}

#[test]
fn canceling_removes_partial_output_for_audio_and_gif() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = video(dir.path(), "clip.mp4", 1);
    let engine = engine(dir.path());
    for target in [Format::Mp3, Format::Gif] {
        let cancellation = flip::batch::Cancellation::default();
        cancellation.cancel();
        let error = engine
            .convert_cancellable(&input, target, Preset::Normal, &|_| {}, &cancellation)
            .unwrap_err();
        assert!(error.is::<flip::batch::Canceled>());
        // Canceling from the first progress report reaches a running ffmpeg.
        let cancellation = flip::batch::Cancellation::default();
        let stopper = cancellation.clone();
        let error = engine
            .convert_cancellable(
                &input,
                target,
                Preset::Normal,
                &|_| stopper.cancel(),
                &cancellation,
            )
            .unwrap_err();
        assert!(error.is::<flip::batch::Canceled>(), "{target:?}: {error:#}");
        assert!(
            !dir.path()
                .join(format!("clip.{}", target.extension()))
                .exists()
        );
    }
    assert_eq!(leftover_temp_files(dir.path()), 0);
}

#[test]
fn cli_lists_more_targets_and_converts_to_one() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = video(dir.path(), "clip.mp4", 1);
    let flip = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_flip"));
        command.env("FLIP_UNDO_ROOT", dir.path().join("undo"));
        command
    };
    let listed = flip()
        .args(["--json", "targets"])
        .arg(&input)
        .output()
        .unwrap();
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        listed["targets"],
        serde_json::json!(["mp4", "mov", "webm", "mkv"])
    );
    assert_eq!(
        listed["more_targets"],
        serde_json::json!(["mp3", "wav", "flac", "gif"])
    );
    let plain = flip().arg("targets").arg(&input).output().unwrap();
    assert!(String::from_utf8_lossy(&plain.stdout).contains("mp3 (more)"));
    let converted = flip()
        .args(["convert", "--to", "mp3"])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        converted.status.success(),
        "{}",
        String::from_utf8_lossy(&converted.stderr)
    );
    let output = dir.path().join("clip.mp3");
    assert!(output.exists() && input.exists());
    let can_undo = flip().args(["can-undo"]).arg(&output).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&can_undo.stdout).trim(), "true");
    let undone = flip().arg("undo").arg(&output).output().unwrap();
    assert!(undone.status.success());
    assert!(!output.exists() && input.exists());
}
