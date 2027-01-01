//! "Remove audio": a silent copy beside the video, with everything else unchanged. Every source is generated in a
//! disposable directory; ffmpeg is required like the other media tests. To test the ffmpeg that ships with Flip, put its
//! folder first on PATH and name a full build in `FLIP_FIXTURE_FFMPEG` (`tests/lossless.rs`).
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine, media,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use std::{fs, path::Path};

fn ffmpeg(args: &[&str], output: &Path) {
    let tool = std::env::var_os("FLIP_FIXTURE_FFMPEG")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| media::tool("ffmpeg").expect("ffmpeg is required"));
    let result = std::process::Command::new(tool)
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

fn engine(dir: &Path) -> Engine {
    Engine {
        store: StoreOptions {
            root: Some(dir.join("undo")),
            ..Default::default()
        },
    }
}

fn types(path: &Path) -> Vec<String> {
    media::probe(path)
        .unwrap()
        .streams
        .into_iter()
        .map(|s| s.codec_type)
        .collect()
}

/// A clip with a picture that has reordered frames, two audio tracks (the second longer than the picture), a
/// subtitle, two chapters, and a title.
fn full_clip(dir: &Path, format: Format) -> std::path::PathBuf {
    let subtitle = dir.join("words.srt");
    fs::write(&subtitle, "1\n00:00:00,200 --> 00:00:01,000\nHello\n").unwrap();
    let chapters = dir.join("chapters.txt");
    fs::write(
        &chapters,
        ";FFMETADATA1\ntitle=Beach day\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1000\ntitle=One\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=1000\nEND=2000\ntitle=Two\n",
    )
    .unwrap();
    let (video, audio, words): (&[&str], _, _) = match format {
        Format::Webm => (
            &["libvpx-vp9", "-deadline", "realtime", "-cpu-used", "8"],
            "libopus",
            "webvtt",
        ),
        Format::Mkv => (&["libx264", "-preset", "fast", "-bf", "2"], "aac", "srt"),
        _ => (
            &["libx264", "-preset", "fast", "-bf", "2"],
            "aac",
            "mov_text",
        ),
    };
    let output = dir.join(format!("clip.{}", format.extension()));
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=2",
    ];
    args.extend(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"]);
    args.extend(["-f", "lavfi", "-i", "sine=frequency=880:duration=5"]);
    args.extend(["-i", subtitle.to_str().unwrap()]);
    args.extend(["-i", chapters.to_str().unwrap()]);
    args.extend(["-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s"]);
    args.extend(["-map_metadata", "4", "-map_chapters", "4", "-c:v"]);
    args.extend(video);
    args.extend(["-c:a", audio, "-c:s", words]);
    ffmpeg(&args, &output);
    output
}

#[test]
fn every_container_keeps_all_but_the_audio_and_undo_removes_the_copy() {
    for format in [Format::Mp4, Format::Mov, Format::Mkv, Format::Webm] {
        let dir = tempfile::tempdir().unwrap();
        let input = full_clip(dir.path(), format);
        let original = fs::read(&input).unwrap();
        assert_eq!(types(&input).iter().filter(|t| *t == "audio").count(), 2);

        let engine = engine(dir.path());
        let done = engine
            .convert(&input, format, Preset::Mute, &|_| {})
            .unwrap_or_else(|error| panic!("{format:?}: {error:#}"));
        let output = done.result.output;
        assert_eq!(
            output.file_name().unwrap().to_str().unwrap(),
            format!("clip (no audio).{}", format.extension())
        );
        // MP4 and MOV keep chapters in a data track of their own.
        let kept: Vec<_> = types(&output).into_iter().filter(|t| t != "data").collect();
        assert_eq!(kept, ["video", "subtitle"], "{format:?}");
        assert_eq!(media::probe(&output).unwrap().chapters.len(), 2);
        assert_eq!(fs::read(&input).unwrap(), original);

        engine.undo(&output).unwrap();
        assert!(!output.exists());
        assert_eq!(fs::read(&input).unwrap(), original);
    }
}

#[test]
fn rotation_and_a_late_picture_survive() {
    let dir = tempfile::tempdir().unwrap();
    let upright = dir.path().join("upright.mp4");
    // The picture starts 0.4 s after the sound.
    let mut args = vec!["-f", "lavfi", "-i", "sine=duration=2", "-itsoffset", "0.4"];
    args.extend([
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=1",
    ]);
    args.extend([
        "-map", "1:v", "-map", "0:a", "-c:v", "libx264", "-c:a", "aac",
    ]);
    ffmpeg(&args, &upright);
    let input = dir.path().join("phone.mp4");
    let source = upright.to_str().unwrap();
    ffmpeg(
        &["-display_rotation", "90", "-i", source, "-c", "copy"],
        &input,
    );
    let done = engine(dir.path())
        .convert(&input, Format::Mp4, Preset::Mute, &|_| {})
        .unwrap();
    let rotation = |path: &Path| {
        let probe = media::probe(path).unwrap();
        let video = probe.streams.iter().find(|s| s.codec_type == "video");
        let sides = &video.unwrap().side_data_list;
        sides.iter().find_map(|d| d.get("rotation").cloned())
    };
    assert!(rotation(&input).is_some());
    assert_eq!(rotation(&done.result.output), rotation(&input));
}

/// What a Pixel 9 and NVENC write in an HEVC file's configuration record and ffmpeg rewrites when it copies one: the
/// parameter sets' "complete" flag off, and an average frame rate. Real clips from both were refused before.
#[test]
fn a_phone_or_screen_recorder_hevc_video_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("phone.mp4");
    let source = "testsrc2=size=320x180:rate=30:duration=1";
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        source,
        "-f",
        "lavfi",
        "-i",
        "sine=duration=1",
    ];
    args.extend(["-c:v", "libx265", "-x265-params", "log-level=error"]);
    args.extend(["-tag:v", "hvc1", "-c:a", "aac"]);
    ffmpeg(&args, &input);
    let mut bytes = fs::read(&input).unwrap();
    let record = bytes.windows(4).position(|w| w == b"hvcC").unwrap() + 4;
    bytes[record + 19] = 60; // avgFrameRate
    assert_eq!(bytes[record + 23], 0xa0, "the VPS array, complete");
    bytes[record + 23] = 0x20;
    fs::write(&input, &bytes).unwrap();
    let done = engine(dir.path())
        .convert(&input, Format::Mp4, Preset::Mute, &|_| {})
        .unwrap();
    assert_eq!(types(&done.result.output), ["video"]);
}

#[test]
fn a_camera_timecode_survives() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("camera.mov");
    let source = "testsrc2=size=320x180:rate=25:duration=1";
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        source,
        "-f",
        "lavfi",
        "-i",
        "sine=duration=1",
    ];
    args.extend(["-c:v", "libx264", "-c:a", "aac", "-timecode", "01:02:03:04"]);
    ffmpeg(&args, &input);
    assert_eq!(types(&input), ["video", "audio", "data"]);
    let done = engine(dir.path())
        .convert(&input, Format::Mov, Preset::Mute, &|_| {})
        .unwrap();
    let probe = media::probe(&done.result.output).unwrap();
    assert_eq!(types(&done.result.output), ["video", "data"]);
    assert_eq!(probe.streams[1].tags["timecode"], "01:02:03:04");
}

#[test]
fn a_silent_video_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("silent.mp4");
    let source = "testsrc2=size=320x180:rate=25:duration=1";
    ffmpeg(&["-f", "lavfi", "-i", source, "-c:v", "libx264"], &input);
    let done = engine(dir.path())
        .convert(&input, Format::Mp4, Preset::Mute, &|_| {})
        .unwrap();
    assert_eq!(done.unchanged.unwrap().reason, "No audio to remove");
    assert!(!dir.path().join("silent (no audio).mp4").exists());
}

#[test]
fn only_videos_in_their_own_container_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let sound = dir.path().join("sound.mp3");
    ffmpeg(&["-f", "lavfi", "-i", "sine=duration=1"], &sound);
    let engine = engine(dir.path());
    assert!(engine.plan(&sound, Format::Mp3, Preset::Mute).is_err());
    let clip = full_clip(dir.path(), Format::Mp4);
    assert!(engine.plan(&clip, Format::Mov, Preset::Mute).is_err());
}
