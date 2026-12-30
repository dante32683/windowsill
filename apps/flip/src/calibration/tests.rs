use super::*;

fn fixture() -> Calibration {
    Calibration {
        schema: SCHEMA,
        key: Key {
            ffmpeg: "ffmpeg version test|123|456".into(),
            gpus: vec![Adapter {
                name: "Intel".into(),
                driver: "1".into(),
            }],
        },
        checked: 0,
        encoders: CANDIDATES
            .iter()
            .map(|candidate| Encoder {
                name: candidate.name.into(),
                codec: candidate.codec,
                works: true,
                strikes: 0,
                fps: Some(if candidate.name == "libx264" {
                    50.0
                } else {
                    100.0
                }),
                reason: None,
            })
            .collect(),
    }
}

#[test]
fn identity_changes_and_schema_changes_invalidate_without_an_expiry() {
    let calibration = fixture();
    assert!(calibration.is_valid(&calibration.key));
    let mut changed = calibration.key.clone();
    changed.ffmpeg.push('x');
    assert!(!calibration.is_valid(&changed));
    let mut changed = calibration.key.clone();
    changed.gpus[0].driver = "2".into();
    assert!(!calibration.is_valid(&changed));
    let mut changed = calibration.key.clone();
    changed.gpus[0].name = "Renamed adapter".into();
    assert!(!calibration.is_valid(&changed));
    let mut changed = calibration.key.clone();
    changed.gpus.push(Adapter {
        name: "NVIDIA".into(),
        driver: "1".into(),
    });
    assert!(!calibration.is_valid(&changed));
    let mut changed = calibration.clone();
    changed.schema += 1;
    assert!(!changed.is_valid(&calibration.key));
    let mut old = calibration.clone();
    old.checked = 1; // Age alone cannot invalidate an encoder test.
    assert!(old.is_valid(&calibration.key));
}

#[test]
fn invalid_or_duplicate_encoder_entries_cannot_supply_a_working_cache() {
    let calibration = fixture();
    let mut corrupt = calibration.clone();
    corrupt.encoders[0].fps = Some(0.0);
    assert!(!corrupt.is_valid(&calibration.key));
    corrupt.encoders[0].fps = Some(f64::NAN);
    assert!(!corrupt.is_valid(&calibration.key));
    let mut duplicate = calibration.clone();
    duplicate.encoders[0] = duplicate.encoders[1].clone();
    assert!(!duplicate.is_valid(&calibration.key));
}

#[test]
fn ranking_keeps_vendor_order_and_demotes_only_slow_h264_hardware() {
    let mut calibration = fixture();
    let names = |c: &Calibration, codec| {
        c.ranked(codec)
            .into_iter()
            .map(|e| e.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&calibration, Codec::H264),
        ["h264_nvenc", "h264_qsv", "h264_amf", "libx264"]
    );
    calibration.encoders[0].fps = Some(10.0);
    calibration.encoders[2].fps = Some(20.0);
    assert_eq!(
        names(&calibration, Codec::H264),
        ["h264_qsv", "libx264", "h264_nvenc", "h264_amf"]
    );
    assert_eq!(
        names(&calibration, Codec::Av1),
        ["av1_nvenc", "av1_qsv", "av1_amf"]
    );
    calibration.encoders[9].works = false;
    assert_eq!(
        names(&calibration, Codec::H264),
        ["h264_nvenc", "h264_qsv", "h264_amf"]
    );
}

#[test]
fn strikes_are_consecutive_and_two_disable_until_recalibration() {
    let mut calibration = fixture();
    calibration.record("h264_qsv", Some("device unavailable"));
    assert_eq!(calibration.encoders[1].strikes, 1);
    assert!(calibration.encoders[1].works);
    calibration.record("h264_qsv", None);
    assert_eq!(calibration.encoders[1].strikes, 0);
    assert!(calibration.encoders[1].reason.is_none());
    calibration.record("h264_qsv", Some("device unavailable"));
    calibration.record("h264_qsv", Some("quality proof failed twice"));
    assert_eq!(calibration.encoders[1].strikes, 2);
    assert!(!calibration.encoders[1].works);
    assert_eq!(
        calibration.encoders[1].reason.as_deref(),
        Some("quality proof failed twice")
    );
    calibration.record("h264_qsv", None);
    assert!(!calibration.encoders[1].works);
    assert!(calibration.is_valid(&calibration.key));
}

#[test]
fn errors_keep_the_first_vendor_diagnostic() {
    assert_eq!(
        first_error_line(
            "\n[h264_nvenc @ 0001] Driver does not support the required nvenc API version.\nError opening output\n"
        ),
        "[h264_nvenc @ 0001] Driver does not support the required nvenc API version."
    );
    assert_eq!(
        first_error_line(
            "[h264_nvenc @ 0002] No capable devices found\nError while opening encoder"
        ),
        "[h264_nvenc @ 0002] No capable devices found"
    );
    assert_eq!(
        first_error_line("\n  \n"),
        "encoder failed without a diagnostic"
    );
}

#[test]
fn missing_source_filters_abort_calibration_instead_of_rejecting_encoders() {
    let cancellation = Cancellation::default();
    for filter in [
        "testsrc2", "noise", "color", "scale", "pad", "fps", "format",
    ] {
        let message = format!(
            "[AVFilterGraph @ 0001] Error processing filtergraph\n[AVFilterGraph @ 0001] No such filter: '{filter}'\nError opening input files: Filter not found"
        );
        let error = measurement_error(&message);
        assert!(!error.is::<EncoderRejected>());
        let error = measurement_result(&CANDIDATES[0], Err(error), &cancellation).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing a required ffmpeg filter")
        );
        assert!(error.to_string().contains(filter));
    }
}

#[test]
fn other_source_construction_failures_abort_but_device_failures_are_stored() {
    let cancellation = Cancellation::default();
    for message in [
        "[in#0 @ 0001] Error opening input: Invalid data found when processing input",
        "Error while opening decoder for input stream #0:0 : Decoder not found",
        "[Parsed_scale_0 @ 0001] Failed to configure output pad on Parsed_scale_0",
        "Error reinitializing filters!",
    ] {
        let error = measurement_error(message);
        assert!(!error.is::<EncoderRejected>(), "{message}");
        let error = measurement_result(&CANDIDATES[0], Err(error), &cancellation).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cannot construct calibration source")
        );
    }
    for message in [
        "[h264_nvenc @ 0001] Driver does not support the required nvenc API version.\nError while opening encoder",
        "[h264_nvenc @ 0002] No capable devices found\nError while opening encoder",
    ] {
        let error = measurement_error(message);
        assert!(error.is::<EncoderRejected>());
        let encoder = measurement_result(&CANDIDATES[0], Err(error), &cancellation).unwrap();
        assert!(!encoder.works);
        assert_eq!(
            encoder.reason.as_deref(),
            Some(first_error_line(message).as_str())
        );
    }
}

#[test]
fn cancelled_publish_preserves_previous_cache_and_cleans_scratch_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("calibration.json");
    let mut calibration = fixture();
    let cancellation = Cancellation::default();
    store::write(&path, &calibration, &cancellation).unwrap();
    let before = std::fs::read(&path).unwrap();
    cancellation.cancel();
    calibration.record("h264_qsv", Some("device unavailable"));
    assert!(
        store::write(&path, &calibration, &cancellation)
            .unwrap_err()
            .is::<Canceled>()
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[test]
fn store_merges_success_and_failure_under_its_lock() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("calibration.json");
    let calibration = fixture();
    let cancellation = Cancellation::default();
    store::write(&path, &calibration, &cancellation).unwrap();
    store::record(
        &path,
        &calibration.key,
        "h264_qsv",
        Some("device"),
        &cancellation,
    )
    .unwrap();
    assert_eq!(
        store::read_valid(&path, &calibration.key).unwrap().encoders[1].strikes,
        1
    );
    store::record(&path, &calibration.key, "h264_qsv", None, &cancellation).unwrap();
    assert_eq!(
        store::read_valid(&path, &calibration.key).unwrap().encoders[1].strikes,
        0
    );
    let mut stale = calibration.key.clone();
    stale.ffmpeg.push('x');
    store::record(&path, &stale, "h264_qsv", Some("device"), &cancellation).unwrap();
    assert_eq!(
        store::read_valid(&path, &calibration.key).unwrap().encoders[1].strikes,
        0
    );
}

#[test]
fn generated_source_keeps_the_measured_grain_and_frame_count() {
    assert_eq!(
        CALIBRATION_NOISE,
        format!("noise=alls={CALIBRATION_GRAIN}:allf=t+u")
    );
    assert_eq!(CALIBRATION_FRAMES, 3 * 30);
}

#[cfg(windows)]
#[test]
fn a_hung_candidate_is_killed_and_recorded_as_timed_out() {
    let temp = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::default();
    let mut command = Command::new("powershell.exe");
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Start-Sleep -Seconds 300",
    ]);
    let started = Instant::now();
    let result = media::child::run_limited(
        &mut command,
        &cancellation,
        |_| {},
        Some(Duration::from_millis(80)),
        Some(temp.path()),
    );
    // The candidate sleeps 300 s; only the 80 ms limit can end it within this bound.
    assert!(started.elapsed() < crate::UNHURRIED);
    let encoder = measurement_result(&CANDIDATES[0], result.map(|_| 1.0), &cancellation).unwrap();
    assert!(!encoder.works);
    assert_eq!(encoder.reason.as_deref(), Some("timed out"));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}
