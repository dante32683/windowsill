use super::*;

#[test]
fn recorded_hdr_and_10bit_facts_are_refused() {
    for json in [
        r#"{"index":0,"pix_fmt":"yuv420p10le"}"#,
        r#"{"index":0,"pix_fmt":"p010le"}"#,
        r#"{"index":0,"pix_fmt":"yuv420p","color_transfer":"smpte2084"}"#,
        r#"{"index":0,"pix_fmt":"yuv420p","color_transfer":"arib-std-b67"}"#,
        r#"{"index":0,"pix_fmt":"yuv420p","bits_per_raw_sample":"10"}"#,
    ] {
        assert!(crate::sharing::hdr_or_deep(
            &serde_json::from_str(json).unwrap()
        ));
    }
    let sdr: media::Stream =
        serde_json::from_str(r#"{"index":0,"pix_fmt":"yuv420p","color_transfer":"bt709"}"#)
            .unwrap();
    assert!(!crate::sharing::hdr_or_deep(&sdr));
}

#[test]
fn only_device_attributed_failures_retry_and_strikes_disable_then_reset() {
    assert!(media::hardware_failure(
        "Error while opening encoder h264_qsv: device failed",
        "h264_qsv"
    ));
    assert!(!media::hardware_failure(
        "No space left on device",
        "h264_qsv"
    ));
    let mut calibration = crate::calibration::Calibration {
        schema: crate::calibration::SCHEMA,
        key: crate::calibration::Key {
            ffmpeg: "fixture".into(),
            gpus: vec![],
        },
        checked: 0,
        encoders: vec![crate::calibration::Encoder {
            name: "h264_qsv".into(),
            codec: crate::calibration::Codec::H264,
            works: true,
            strikes: 0,
            fps: Some(90.0),
            reason: None,
        }],
    };
    calibration.record("h264_qsv", Some(QUALITY_FAILURE));
    assert_eq!(calibration.encoders[0].strikes, 1);
    calibration.record("h264_qsv", None);
    assert_eq!(calibration.encoders[0].strikes, 0);
    calibration.record("h264_qsv", Some("device failed"));
    calibration.record("h264_qsv", Some(QUALITY_FAILURE));
    assert!(!calibration.encoders[0].works);
    assert_eq!(calibration.encoders[0].strikes, 2);
}

fn fixture(input: &Path, webm: bool, cancellation: &Cancellation) {
    let mut command = media::command("ffmpeg").expect("phase 6 requires bundled ffmpeg on PATH");
    command.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x240:rate=12:duration=10,noise=alls=4:allf=t+u",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=10",
        "-threads",
        "2",
        "-c:v",
    ]);
    if webm {
        command.args(["libvpx-vp9", "-lossless", "1", "-c:a", "libopus"]);
    } else {
        command.args([
            "libx264",
            "-preset",
            "ultrafast",
            "-qp",
            "0",
            "-c:a",
            "aac",
            "-movflags",
            "+use_metadata_tags",
        ]);
    }
    command
        .args([
            "-metadata",
            "title=Keep this title",
            "-metadata",
            "location=+38.0000-122.0000/",
        ])
        .arg(input);
    let (status, error) = media::child::run(&mut command, cancellation, |_| {}).unwrap();
    assert!(status.success(), "fixture generation: {error}");
}

fn fixture_plan(input: &Path, output: &Path, target: Format) -> Plan {
    Plan {
        input: input.into(),
        output: output.into(),
        detection: crate::plan::Detection {
            kind: Kind::Video,
            source: target.extension().into(),
            animated: false,
        },
        target,
        preset: Preset::Smallest,
        more: false,
    }
}

#[test]
fn software_video_checks_final_output_and_faults_keep_the_input() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.mp4");
    let output = dir.path().join("result.mp4");
    let cancellation = Cancellation::default();
    fixture(&input, false, &cancellation);
    let original = std::fs::read(&input).unwrap();
    let plan = fixture_plan(&input, &output, Format::Mp4);
    let job = prepare(&plan, &|_| {}, &cancellation).unwrap();
    assert!(crate::sharing::has_location(&job.before));
    for scenario in 0..4 {
        let hooks = search::Hooks {
            proof_failure: scenario == 3,
            miss_floor: scenario == 2,
            early_floor: scenario == 1,
            isolated_store: Some(dir.path().join(format!("learned-{scenario}.json"))),
        };
        let outcome = execute(&job, &output, software(Format::Mp4), &hooks).unwrap();
        match (scenario, outcome) {
            (0, Outcome::Written { report, .. }) => {
                assert_eq!(report.full_encodes, 1);
                assert!(report.proofs.last().unwrap().score.passes());
                assert!(report.rounds.len() <= 3);
                let after = media::probe(&output).unwrap();
                assert!(!crate::sharing::has_location(&after));
                assert_eq!(
                    after.format.tags.get("title").map(String::as_str),
                    Some("Keep this title")
                );
                std::fs::remove_file(&output).unwrap();
            }
            (1, Outcome::Unchanged { reason, report }) => {
                assert_eq!(reason, UNCHANGED);
                assert_eq!(report.full_encodes, 0);
            }
            (2, Outcome::Unchanged { reason, report }) => {
                assert_eq!(reason, UNCHANGED);
                assert_eq!(report.full_encodes, 1);
            }
            (3, Outcome::Unchanged { reason, report }) => {
                assert_eq!(reason, QUALITY_FAILURE);
                assert_eq!(report.full_encodes, 2);
                assert_eq!(report.proofs.len(), 2);
                assert!(
                    report.proofs[1].quality <= report.proofs[0].quality.saturating_sub(2).max(1)
                );
            }
            _ => panic!("unexpected phase-6 outcome for scenario {scenario}"),
        }
        assert_eq!(std::fs::read(&input).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".flip-video-"))
                .count(),
            0
        );
    }
}

#[test]
fn software_webm_keeps_vp9_and_cancel_never_creates_a_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("source.webm");
    let output = dir.path().join("result.webm");
    let cancellation = Cancellation::default();
    fixture(&input, true, &cancellation);
    let plan = fixture_plan(&input, &output, Format::Webm);
    let job = prepare(&plan, &|_| {}, &cancellation).unwrap();
    let hooks = search::Hooks {
        isolated_store: Some(dir.path().join("learned.json")),
        ..Default::default()
    };
    match execute(&job, &output, software(Format::Webm), &hooks).unwrap() {
        Outcome::Written { .. } => {
            assert_eq!(media::probe(&output).unwrap().streams[0].codec_name, "vp9")
        }
        Outcome::Unchanged { reason, .. } => panic!("lossless VP9 fixture should shrink: {reason}"),
    }
    cancellation.cancel();
    assert!(
        execute(
            &job,
            &dir.path().join("canceled.webm"),
            software(Format::Webm),
            &hooks
        )
        .unwrap_err()
        .is::<crate::batch::Canceled>()
    );
    assert!(!dir.path().join("canceled.webm").exists());
}

/// Pixel footage has a delayed video start, irregular frame durations, full range, and a rotation
/// matrix. A default 1/framerate encoder time base silently rounded those timestamps; the samples
/// passed while the full proof compared neighboring frames and scored about 40 regardless of quality.
#[test]
fn variable_frame_times_and_delayed_video_survive_the_full_encode() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("unrotated.mp4");
    let input = dir.path().join("delayed-rotated.mp4");
    let output = dir.path().join("full.mp4");
    let sample = dir.path().join("sample.mkv");
    let cancellation = Cancellation::default();
    let mut command = media::command("ffmpeg").unwrap();
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-filter_threads",
            "1",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3.3",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-vf",
            r"settb=1/90000,setpts=N*3000+22320+40*mod(N\,3)",
            "-fps_mode:v",
            "passthrough",
            "-enc_time_base:v",
            "filter",
            "-threads:v",
            "1",
            "-c:v",
            "libx264",
            "-preset:v",
            "ultrafast",
            "-qp:v",
            "0",
            "-pix_fmt:v",
            "yuvj420p",
            "-color_range:v",
            "pc",
            "-colorspace:v",
            "bt709",
            "-color_trc:v",
            "bt709",
            "-color_primaries:v",
            "bt709",
            "-c:a",
            "aac",
            "-avoid_negative_ts",
            "disabled",
            "-video_track_timescale",
            "90000",
        ])
        .arg(&base);
    let (status, error) = media::child::run(&mut command, &cancellation, |_| {}).unwrap();
    assert!(status.success(), "VFR fixture: {error}");
    let mut command = media::command("ffmpeg").unwrap();
    command
        // ffmpeg 7+ writes a display matrix only from this input option, not `rotate` metadata.
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-display_rotation:v:0",
            "90",
            "-i",
        ])
        .arg(&base)
        .args(["-map", "0", "-c", "copy"])
        .arg(&input);
    let (status, error) = media::child::run(&mut command, &cancellation, |_| {}).unwrap();
    assert!(status.success(), "rotation fixture: {error}");
    let plan = fixture_plan(&input, &output, Format::Mp4);
    let job = prepare(&plan, &|_| {}, &cancellation).unwrap();
    assert_eq!(job.video.pix_fmt, "yuvj420p");
    assert!(
        job.video
            .side_data_list
            .iter()
            .any(|data| data.get("rotation").is_some())
    );
    let source_pts = video_pts(&input, &cancellation);
    assert!((source_pts[0] - 0.248).abs() < 0.001);
    assert!((source_pts[2] - source_pts[1] - 1.0 / 30.0).abs() > 0.0001);
    let choice = software(Format::Mp4);
    let window = windows(job.seconds)[0];
    encode::sample(&job, &sample, window, &choice, 18).unwrap();
    encode::full(&job, &output, &choice, 18).unwrap();
    encode::validate(&job, &output, &choice).unwrap();
    let actual_pts = video_pts(&output, &cancellation);
    assert_eq!(actual_pts.len(), source_pts.len());
    assert!(
        source_pts
            .iter()
            .zip(&actual_pts)
            .all(|(source, actual)| (source - actual).abs() <= 0.000001)
    );
    let sampled = measure::window_score(&job, &sample, 0, window, false).unwrap();
    let proved = measure::window_score(&job, &output, 0, window, true).unwrap();
    assert!(
        sampled >= MEAN_FLOOR && proved >= MEAN_FLOOR,
        "sample={sampled}, proof={proved}"
    );
    assert!(
        (sampled - proved).abs() < 2.0,
        "sample={sampled}, proof={proved}"
    );
}

fn video_pts(input: &Path, cancellation: &Cancellation) -> Vec<f64> {
    let mut command = media::command("ffprobe").unwrap();
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(input);
    let mut bytes = Vec::new();
    let (status, error) = media::child::run(&mut command, cancellation, |chunk| {
        bytes.extend_from_slice(chunk)
    })
    .unwrap();
    assert!(status.success(), "packet times: {error}");
    let mut timestamps: Vec<f64> = String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    timestamps.sort_by(f64::total_cmp);
    timestamps
}
