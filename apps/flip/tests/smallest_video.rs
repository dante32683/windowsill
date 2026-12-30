#![cfg(feature = "presets")]
#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine,
    batch::Cancellation,
    calibration,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use std::path::Path;

#[test]
fn smallest_video_publishes_only_a_proven_candidate_and_undo_restores_exact_bytes() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("clip.mp4");
    let mut command = flip::media::command("ffmpeg").unwrap();
    command.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=24:duration=10",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "8",
        "-pix_fmt",
        "yuv420p",
        "-metadata",
        "title=Keep title",
    ]);
    command.arg(&input);
    assert!(command.output().unwrap().status.success());
    let original = std::fs::read(&input).unwrap();
    let key = calibration::key::current(&Cancellation::default(), Some(dir.path())).unwrap();
    let cache = calibration::Calibration {
        schema: calibration::SCHEMA,
        key,
        checked: 1,
        encoders: calibration::CANDIDATES
            .iter()
            .map(|c| calibration::Encoder {
                name: c.name.into(),
                codec: c.codec,
                works: c.name == "libx264",
                strikes: 0,
                fps: (c.name == "libx264").then_some(100.0),
                reason: None,
            })
            .collect(),
    };
    let calibration_path = dir.path().join("calibration.json");
    std::fs::write(&calibration_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    // This binary has one test; its environment is isolated from every other integration test process.
    unsafe {
        std::env::set_var(calibration::store::PATH_OVERRIDE, &calibration_path);
        std::env::set_var(
            flip::learned::PATH_OVERRIDE,
            dir.path().join("learned.json"),
        );
        std::env::set_var("FLIP_SETTINGS", dir.path().join("settings.json"));
    }
    let engine = Engine {
        store: StoreOptions {
            root: Some(dir.path().join("undo")),
            ..Default::default()
        },
    };
    let result = engine
        .convert(&input, Format::Mp4, Preset::Smallest, &|_| {})
        .unwrap();
    assert!(!result.is_unchanged(), "{:?}", result.unchanged);
    let report = result.video.as_ref().unwrap();
    assert!(report.experimental);
    assert_eq!(report.full_encodes, 1);
    assert!(report.proofs.last().unwrap().score.mean >= 95.0);
    assert!(
        std::fs::metadata(&result.result.output).unwrap().len() * 100 <= original.len() as u64 * 90
    );
    assert!(engine.can_undo(Path::new(&result.result.output)).unwrap());
    engine.undo(&result.result.output).unwrap();
    assert_eq!(std::fs::read(&input).unwrap(), original);
}
