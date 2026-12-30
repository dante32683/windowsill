#![cfg(feature = "presets")]
#[path = "fixtures/isolate.rs"]
mod isolate;

use flip::{
    batch::Cancellation,
    calibration::{self, Calibration, Encoder, Options},
};
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Output},
};

fn seeded_cache(dir: &Path) -> (std::path::PathBuf, Calibration) {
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
                works: false,
                strikes: 0,
                fps: None,
                reason: Some("test cache".into()),
            })
            .collect(),
    };
    let path = dir.join("calibration.json");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    (path, value)
}

fn cli(dir: &Path, path: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["calibrate", "--json", "--out"])
        .arg(path)
        .arg("--temp")
        .arg(dir.join("scratch"))
        .args(extra)
        // Any accidental default write is detectable without touching real user stores.
        .env("LOCALAPPDATA", dir.join("unexpected-local"))
        .env("APPDATA", dir.join("unexpected-roaming"))
        .env("TEMP", dir.join("unexpected-temp"))
        .env("TMP", dir.join("unexpected-temp"))
        .env(
            calibration::store::PATH_OVERRIDE,
            dir.join("unexpected-default.json"),
        )
        .output()
        .unwrap()
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "{error}: stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_portable(dir: &Path) {
    assert!(!dir.join("unexpected-local").exists());
    assert!(!dir.join("unexpected-roaming").exists());
    assert!(!dir.join("unexpected-default.json").exists());
    assert!(!dir.join("unexpected-temp").exists());
    assert_eq!(std::fs::read_dir(dir.join("scratch")).unwrap().count(), 0);
}

#[test]
fn cli_reuses_matching_cache_and_force_rechecks_without_default_writes() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = seeded_cache(dir.path());
    let before = std::fs::read(&path).unwrap();
    let reused = cli(dir.path(), &path, &[]);
    assert!(reused.status.success(), "{:?}", json(&reused));
    let result = json(&reused);
    assert_eq!(result["ok"], true);
    assert_eq!(result["reused"], true);
    assert_eq!(result["path"], path.to_str().unwrap());
    assert!(
        reused.stderr.is_empty(),
        "a reused cache must not report encoder probes"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let invalid = dir.path().join("invalid.mp4");
    std::fs::write(&invalid, b"not a video").unwrap();
    let forced = cli(
        dir.path(),
        &path,
        &["--force", "--clip", invalid.to_str().unwrap()],
    );
    assert!(!forced.status.success());
    assert_eq!(json(&forced)["ok"], false);
    assert!(
        json(&forced)["error"]
            .as_str()
            .unwrap()
            .contains("calibration clip")
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "failed force must preserve the old cache"
    );
    assert_portable(dir.path());
}

#[test]
fn cli_invalidates_a_changed_driver_before_attempting_new_measurements() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let (path, mut value) = seeded_cache(dir.path());
    // This also works on a host with no enumerated adapters.
    if let Some(adapter) = value.key.gpus.first_mut() {
        adapter.driver.push_str("-changed");
    } else {
        value.key.gpus.push(calibration::Adapter {
            name: "test adapter".into(),
            driver: "changed".into(),
        });
    }
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let invalid = dir.path().join("invalid.mp4");
    std::fs::write(&invalid, b"not a video").unwrap();
    let output = cli(dir.path(), &path, &["--clip", invalid.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        json(&output)["error"]
            .as_str()
            .unwrap()
            .contains("calibration clip")
    );
    assert_portable(dir.path());
}

#[test]
fn human_calibration_groups_vendor_and_codec_and_keeps_failure_reasons() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let (path, mut value) = seeded_cache(dir.path());
    let software = value
        .encoders
        .iter_mut()
        .find(|encoder| encoder.name == "libx264")
        .unwrap();
    software.works = true;
    software.fps = Some(50.0);
    software.reason = None;
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["calibrate", "--out"])
        .arg(&path)
        .arg("--temp")
        .arg(dir.path().join("scratch"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("Using saved calibration ("), "{text}");
    assert!(text.contains("Software h264 (libx264): 50.0 fps"), "{text}");
    assert!(
        text.contains("NVIDIA av1 (av1_nvenc): unavailable: test cache"),
        "{text}"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn cli_rejects_real_clips_outside_three_to_twenty_seconds_before_publishing() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    for seconds in [2, 21] {
        let clip = dir.path().join(format!("{seconds}.mp4"));
        let generated = flip::media::command("ffmpeg")
            .unwrap()
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("color=s=320x240:r=1:d={seconds}"))
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let path = dir.path().join(format!("{seconds}.json"));
        let output = cli(dir.path(), &path, &["--clip", clip.to_str().unwrap()]);
        assert!(!output.status.success());
        assert!(
            json(&output)["error"]
                .as_str()
                .unwrap()
                .contains("between 3 and 20 seconds")
        );
        assert!(!path.exists());
    }
    assert_portable(dir.path());
}

#[test]
fn cancelled_calibration_does_not_create_a_store_or_scratch_directory() {
    isolate::encoding_root();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("store/calibration.json");
    let scratch = dir.path().join("scratch");
    let cancellation = Cancellation::default();
    cancellation.cancel();
    let error = calibration::calibrate(
        &Options {
            out: Some(out.clone()),
            temp: Some(scratch.clone()),
            ..Default::default()
        },
        &cancellation,
        &|_| panic!("cancelled calibration reported progress"),
    )
    .unwrap_err();
    assert!(error.is::<flip::batch::Canceled>());
    assert!(!out.exists());
    assert!(!scratch.exists());
}
