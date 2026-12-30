#![cfg(feature = "presets")]
//! "For sharing" video through the CLI (smart-presets-plan.md, phase 7 integration tests). A seeded
//! calibration marks every hardware encoder unavailable, so these run software x264 on any PC and never
//! calibrate or write outside the temp folder.
#[path = "fixtures/isolate.rs"]
mod isolate;

use flip::{
    batch::Cancellation,
    calibration::{self, Calibration, Encoder},
};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// A sharing size small enough that a short generated clip must be encoded to fit.
const SMALL_SHARING_MEGABYTES: u32 = 2;

fn software_only_cache(dir: &Path) -> PathBuf {
    let key = calibration::key::current(&Cancellation::default(), Some(dir)).unwrap();
    let value = Calibration {
        schema: calibration::SCHEMA,
        key,
        checked: 1,
        encoders: calibration::CANDIDATES
            .iter()
            .map(|candidate| Encoder {
                name: candidate.name.into(),
                codec: candidate.codec,
                works: candidate.name == "libx264",
                strikes: 0,
                fps: None,
                reason: (candidate.name != "libx264").then(|| "test cache: software only".into()),
            })
            .collect(),
    };
    let path = dir.join("calibration.json");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    path
}

fn share(dir: &Path, input: &Path, megabytes: u32) -> Value {
    std::fs::write(
        dir.join("settings.json"),
        format!(r#"{{"sharingMegabytes":{megabytes}}}"#),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["convert", "--json", "--preset", "sharing"])
        .arg(input)
        .env("FLIP_UNDO_ROOT", dir.join("undo"))
        .env("FLIP_SETTINGS", dir.join("settings.json"))
        .env(calibration::store::PATH_OVERRIDE, software_only_cache(dir))
        .env(flip::learned::PATH_OVERRIDE, dir.join("learned.json"))
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Generates an H.264 MP4 from lavfi `source` with extra output `args`.
fn generate(path: &Path, source: &str, args: &[&str]) {
    let mut command = flip::media::command("ffmpeg").unwrap();
    command
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", source])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-threads", "2"])
        .args(args)
        .arg(path);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "fixture: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn shared_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().contains("(shared)"))
        .collect()
}

#[test]
fn a_large_clip_lands_under_the_size_with_x264_and_undo_removes_only_the_copy() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    // Lossless noise: far over the small sharing size, so the ladder must encode.
    generate(
        &input,
        "testsrc2=size=640x360:rate=30:duration=10,noise=alls=20:allf=t+u",
        &["-preset", "ultrafast", "-qp", "0"],
    );
    let original = std::fs::read(&input).unwrap();
    assert!(original.len() as u64 > u64::from(SMALL_SHARING_MEGABYTES) * 1_000_000);
    let value = share(dir.path(), &input, SMALL_SHARING_MEGABYTES);
    assert_eq!(value["results"][0]["ok"], true, "{value}");
    let conversion = &value["results"][0]["conversion"];
    let report = &conversion["sharing"];
    assert!(report["encodes"].as_u64().unwrap() >= 1, "{report}");
    assert_eq!(report["copied_video"], false);
    let output = PathBuf::from(conversion["result"]["output"].as_str().unwrap());
    let bytes = std::fs::metadata(&output).unwrap().len();
    assert!(
        bytes <= u64::from(SMALL_SHARING_MEGABYTES) * 1_000_000,
        "{bytes}"
    );
    assert_eq!(report["output_bytes"].as_u64().unwrap(), bytes);
    assert_eq!(output.file_name().unwrap(), "clip (shared).mp4");
    assert_eq!(std::fs::read(&input).unwrap(), original);

    let undo = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["undo", "--json"])
        .arg(&output)
        .env("FLIP_UNDO_ROOT", dir.path().join("undo"))
        .output()
        .unwrap();
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert!(!output.exists());
    assert_eq!(std::fs::read(&input).unwrap(), original);
}

#[test]
fn a_clip_longer_than_the_lowest_rung_fits_is_refused_with_the_longest_that_fits() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("long.mp4");
    // Ten minutes at 30 fps, past 480p's 7 min 45 s at 20 MB (the floors scale with frame rate). 4:4:4
    // video can't be copied, so the clip can't pass as already small enough whatever its size (design).
    generate(
        &input,
        "color=c=gray:size=64x64:rate=30:duration=600",
        &["-preset", "ultrafast", "-pix_fmt", "yuv444p"],
    );
    let original = std::fs::read(&input).unwrap();
    let value = share(dir.path(), &input, 20);
    let row = &value["results"][0];
    assert_eq!(row["ok"], false, "{value}");
    let error = row["error"].as_str().unwrap();
    assert!(
        error.contains("couldn't fit this under 20 MB") && error.contains("the longest that fits"),
        "{error}"
    );
    assert!(shared_files(dir.path()).is_empty());
    assert_eq!(std::fs::read(&input).unwrap(), original);
}

#[test]
fn a_small_clip_with_a_location_tag_is_remuxed_without_it_not_reencoded() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("tagged.mp4");
    generate(
        &input,
        "testsrc2=size=320x240:rate=30:duration=5",
        &[
            "-crf",
            "28",
            "-metadata",
            "location=+37.7749-122.4194/",
            "-metadata",
            "title=Trip",
        ],
    );
    assert!(flip::sharing::has_location(
        &flip::media::probe(&input).unwrap()
    ));
    let original = std::fs::read(&input).unwrap();
    let value = share(dir.path(), &input, 20);
    assert_eq!(value["results"][0]["ok"], true, "{value}");
    let conversion = &value["results"][0]["conversion"];
    assert_eq!(conversion["sharing"]["encodes"], 0, "{conversion}");
    assert_eq!(conversion["sharing"]["copied_video"], true);
    let output = PathBuf::from(conversion["result"]["output"].as_str().unwrap());
    let after = flip::media::probe(&output).unwrap();
    assert!(!flip::sharing::has_location(&after));
    assert_eq!(
        after.format.tags.get("title").map(String::as_str),
        Some("Trip")
    );
    assert_eq!(std::fs::read(&input).unwrap(), original);
}
