#[path = "fixtures/isolate.rs"]
mod isolate;
use std::process::Command;

#[test]
fn media_progress_is_json_on_stderr_and_final_result_is_only_on_stdout() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("tone.wav");
    let generated = flip::media::command("ffmpeg")
        .expect("ffmpeg is required for progress regression")
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.3",
        ])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let output = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["convert", "--json"])
        .arg(&input)
        .args(["--to", "flac"])
        .env("FLIP_UNDO_ROOT", temp.path().join("undo"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["results"][0]["ok"], true);
    assert!(result.get("event").is_none());
    let progress = String::from_utf8(output.stderr).unwrap();
    assert!(!progress.trim().is_empty());
    for line in progress.lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(event["event"], "progress");
        assert_eq!(event["file"], input.display().to_string());
        assert!(event["progress"].is_object());
        assert!(event.get("results").is_none());
    }
}

#[test]
fn cli_human_and_json_results_match_for_mixed_batch() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let json_dir = temp.path().join("json");
    let human_dir = temp.path().join("human");
    std::fs::create_dir(&json_dir).unwrap();
    std::fs::create_dir(&human_dir).unwrap();

    let run = |directory: &std::path::Path, json: bool| {
        let good = directory.join("good.txt");
        let bad = directory.join("bad.txt");
        std::fs::write(&good, "plain text").unwrap();
        std::fs::write(&bad, [0xff]).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_flip"));
        command.arg("convert");
        if json {
            command.arg("--json");
        }
        command
            .arg(&good)
            .arg(&bad)
            .args(["--to", "md"])
            .env("FLIP_UNDO_ROOT", directory.join("undo"));
        (command.output().unwrap(), good, bad)
    };

    let (json_output, json_good, json_bad) = run(&json_dir, true);
    let (human_output, human_good, human_bad) = run(&human_dir, false);
    assert!(!json_output.status.success());
    assert!(!human_output.status.success());

    let json: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(json["ok"], false);
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);

    let success = &results[0];
    assert_eq!(success["input"], json_good.display().to_string());
    assert_eq!(success["ok"], true);
    assert!(success.get("error").is_none());
    let conversion = &success["conversion"];
    let json_output_path = std::fs::canonicalize(json_good.with_extension("md")).unwrap();
    assert_eq!(
        conversion["result"]["output"],
        json_output_path.display().to_string()
    );
    assert_eq!(conversion["result"]["warnings"], serde_json::json!([]));

    let failure = &results[1];
    assert_eq!(failure["input"], json_bad.display().to_string());
    assert_eq!(failure["ok"], false);
    assert!(failure.get("conversion").is_none());
    let json_error = failure["error"].as_str().unwrap();

    let human_stdout = String::from_utf8(human_output.stdout).unwrap();
    let human_output_path = std::fs::canonicalize(human_good.with_extension("md")).unwrap();
    assert_eq!(
        human_stdout.trim(),
        format!("Converted {}", human_output_path.display())
    );
    let human_stderr = String::from_utf8(human_output.stderr).unwrap();
    let error_prefix = format!("{}: ", human_bad.display());
    let human_error = human_stderr.trim().strip_prefix(&error_prefix).unwrap();
    assert_eq!(human_error, json_error);
    // Text-to-Markdown keeps spaces as entities so Markdown cannot collapse them.
    for good in [json_good, human_good] {
        assert_eq!(
            std::fs::read(good.with_extension("md")).unwrap(),
            b"plain&#32;text"
        );
    }
}

#[test]
fn json_contract_and_partial_batch_failure() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let good = temp.path().join("good.txt");
    let bad = temp.path().join("bad.txt");
    std::fs::write(&good, "good").unwrap();
    std::fs::write(&bad, [0xff]).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["targets", "--json"])
        .arg(&good)
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["targets"], serde_json::json!(["md"]));
    let out = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["--json", "can-undo"])
        .arg(&good)
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["can_undo"], false);
    // Keep this test read-only outside the scratch folder: success paths with
    // replacement use isolated StoreOptions in roundtrip.rs.
    let out = Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["convert", "--json"])
        .arg(&bad)
        .args(["--to", "md"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["results"][0]["ok"], false);
    assert_eq!(std::fs::read(&bad).unwrap(), vec![0xff]);
    let store = temp.path().join("undo");
    let out = Command::new(env!("CARGO_BIN_EXE_flip"))
        .env("FLIP_UNDO_ROOT", &store)
        .args(["convert", "--json"])
        .arg(&good)
        .arg(&bad)
        .args(["--to", "md"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["results"][0]["ok"], true);
    assert_eq!(json["results"][1]["ok"], false);
    let output = good.with_extension("md");
    assert!(!good.exists() && output.exists());
    let undone = Command::new(env!("CARGO_BIN_EXE_flip"))
        .env("FLIP_UNDO_ROOT", &store)
        .arg("undo")
        .arg(output)
        .output()
        .unwrap();
    assert!(undone.status.success());
    assert_eq!(std::fs::read_to_string(good).unwrap(), "good");
}

/// A PNG written without compression, so a recompression has room to save.
fn loose_png(path: &std::path::Path) {
    use image::{ImageEncoder, codecs::png};
    let (width, height) = (256u32, 192u32);
    let raw: Vec<u8> = (0..width * height)
        .flat_map(|i| {
            [
                (i % width) as u8,
                (i / width) as u8,
                ((i % width + i / width) / 2) as u8,
            ]
        })
        .collect();
    png::PngEncoder::new_with_quality(
        std::fs::File::create(path).unwrap(),
        png::CompressionType::Fast,
        png::FilterType::NoFilter,
    )
    .write_image(&raw, width, height, image::ExtendedColorType::Rgb8)
    .unwrap();
}

/// `flip convert --preset lossless` with the settings file and undo store kept inside `temp`.
fn lossless_cli(
    temp: &std::path::Path,
    settings: Option<&str>,
    extra: &[&str],
) -> std::process::Output {
    let settings_path = temp.join("settings.json");
    if let Some(text) = settings {
        std::fs::write(&settings_path, text).unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_flip"))
        .args(["convert", "--preset", "lossless"])
        .args(extra)
        .env("FLIP_UNDO_ROOT", temp.join("undo"))
        .env("FLIP_SETTINGS", settings_path)
        .output()
        .unwrap()
}

#[test]
fn lossless_preset_reports_a_change_and_an_unchanged_file_in_json_and_human_form() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let shrinks = temp.path().join("shrinks.png");
    let tiny = temp.path().join("tiny.png");
    loose_png(&shrinks);
    image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3]))
        .save(&tiny)
        .unwrap();
    let tiny_bytes = std::fs::read(&tiny).unwrap();

    let json = lossless_cli(
        temp.path(),
        None,
        &["--json", shrinks.to_str().unwrap(), tiny.to_str().unwrap()],
    );
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(result["ok"], true);
    let changed = &result["results"][0]["conversion"];
    assert!(changed.get("unchanged").is_none());
    assert!(
        changed["result"]["output"]
            .as_str()
            .unwrap()
            .ends_with("shrinks.webp")
    );
    let kept = &result["results"][1]["conversion"];
    assert!(!kept["unchanged"]["reason"].as_str().unwrap().is_empty());
    assert_eq!(std::fs::read(&tiny).unwrap(), tiny_bytes);

    // The human form says which file was left alone and why, and exits successfully.
    let human = lossless_cli(temp.path(), None, &[tiny.to_str().unwrap()]);
    assert!(human.status.success());
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.starts_with("Already as small as it gets: "), "{text}");
    assert!(text.contains("tiny.png"), "{text}");
}

#[test]
fn lossless_preset_keeps_a_png_a_png_when_type_changes_are_off() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("shrinks.png");
    loose_png(&input);
    let off = lossless_cli(
        temp.path(),
        Some(r#"{"typeChanges":"never"}"#),
        &["--json", input.to_str().unwrap()],
    );
    assert!(
        off.status.success(),
        "{}",
        String::from_utf8_lossy(&off.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&off.stdout).unwrap();
    let output = result["results"][0]["conversion"]["result"]["output"]
        .as_str()
        .unwrap();
    assert!(output.ends_with("shrinks.png"), "{output}");
    assert!(input.exists() && !temp.path().join("shrinks.webp").exists());
}

#[test]
fn lossless_preset_arguments_are_checked() {
    isolate::encoding_root();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("a.png");
    loose_png(&file);
    let with_smaller = lossless_cli(temp.path(), None, &["--smaller", file.to_str().unwrap()]);
    assert!(!with_smaller.status.success());
    // `--to` is still required when no preset chooses the format.
    let without_target = Command::new(env!("CARGO_BIN_EXE_flip"))
        .arg("convert")
        .arg(&file)
        .output()
        .unwrap();
    assert!(!without_target.status.success());
}
