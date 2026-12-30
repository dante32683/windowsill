use super::*;

fn fixture(fps: u32, seconds: f64) -> Probe {
    Probe {
        streams: vec![
            Stream {
                index: 0,
                codec_type: "video".into(),
                codec_name: "h264".into(),
                width: 1920,
                height: 1080,
                pix_fmt: "yuv420p".into(),
                avg_frame_rate: format!("{fps}/1"),
                bit_rate: Some("10000000".into()),
                ..Default::default()
            },
            Stream {
                index: 1,
                codec_type: "audio".into(),
                codec_name: "aac".into(),
                channels: 2,
                bit_rate: Some("128000".into()),
                ..Default::default()
            },
        ],
        format: crate::media::ProbeFormat {
            format_name: "mov,mp4,m4a,3gp,3g2,mj2".into(),
            duration: Some(seconds.to_string()),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn ladder_boundaries_at_two_limits_and_three_frame_rates() {
    let rungs = [Rung::Hd1080, Rung::Hd720, Rung::Hd720Low, Rung::Sd480];
    for limit in [10_000_000, 20_000_000] {
        for fps in [24, 30, 60] {
            for (index, rung) in rungs.into_iter().enumerate() {
                let floor = rung.floor_kbps() * f64::from(fps.min(30)) / MAX_FPS;
                let boundary = 8.0 * (RATE_CONTROL_MARGIN * limit as f64 - FIXED_BOX_BYTES)
                    / ((floor + rung.audio_kbps()) * 1000.0 + SAMPLE_TABLE_BYTES_PER_SECOND * 8.0);
                assert_eq!(
                    video_plan(&fixture(fps, boundary * (1.0 - 1e-8)), limit)
                        .unwrap()
                        .rung,
                    rung
                );
                let over = video_plan(&fixture(fps, boundary * (1.0 + 1e-8)), limit);
                if let Some(next) = rungs.get(index + 1) {
                    assert_eq!(over.unwrap().rung, *next);
                } else {
                    assert!(over.is_err());
                }
            }
        }
    }
}

#[test]
fn longest_clip_and_bitrate_caps_match_the_design() {
    let limit = 20_000_000;
    assert_eq!(
        video_plan(&fixture(30, 465.0), limit).unwrap().rung,
        Rung::Sd480
    );
    assert!(
        video_plan(&fixture(30, 600.0), limit)
            .unwrap_err()
            .to_string()
            .contains("longest that fits")
    );
    assert!((465.0..468.0).contains(&longest_seconds(limit, 30.0, true)));
    assert_eq!(
        video_plan(&fixture(30, 1.0), limit).unwrap().video_kbps,
        8000.0
    );
    let mut probe = fixture(30, 1.0);
    probe.streams[0].bit_rate = Some("750000".into());
    assert_eq!(video_plan(&probe, limit).unwrap().video_kbps, 750.0);
    assert_eq!(Rung::Hd720.cap_kbps(), 5000.0);
    assert_eq!(Rung::Sd480.cap_kbps(), 2500.0);
    assert_eq!(retry_rate(1000.0, 20_000_000, 25_000_000), 760.0);
}

#[test]
fn copies_each_stream_only_when_all_its_requirements_hold() {
    let limit = 20_000_000;
    let mut probe = fixture(30, 10.0);
    probe.streams[0].bit_rate = Some("750000".into());
    probe.streams[1].bit_rate = Some("48000".into());
    let plan = video_plan(&probe, limit).unwrap();
    assert!(plan.copy_video && plan.copy_audio);
    assert!(already_small(&probe, 1_000_000, limit, &plan));
    probe.streams[1].channels = 6;
    assert!(!video_plan(&probe, limit).unwrap().copy_audio);
    probe.streams[1].channels = 2;
    probe.streams[0].avg_frame_rate = "60/1".into();
    assert!(!video_plan(&probe, limit).unwrap().copy_video);
    probe.streams[0].avg_frame_rate = "30/1".into();
    probe.streams[0].codec_name = "hevc".into();
    assert!(!video_plan(&probe, limit).unwrap().copy_video);
    probe.streams[0].pix_fmt = "yuv420p10le".into();
    assert!(video_plan(&probe, limit).is_err());
    probe.streams[0].pix_fmt = "yuv420p".into();
    probe.streams[0].color_transfer = "smpte2084".into();
    assert!(video_plan(&probe, limit).is_err());
}

#[test]
fn shortcut_refuses_location_extra_tracks_and_missing_rates() {
    let limit = 20_000_000;
    let mut probe = fixture(30, 10.0);
    probe.streams[0].bit_rate = Some("750000".into());
    let plan = video_plan(&probe, limit).unwrap();
    probe.format.tags.insert(
        "com.apple.quicktime.location.ISO6709".into(),
        "+1+2/".into(),
    );
    assert!(!already_small(&probe, 1, limit, &plan));
    probe.format.tags.clear();
    probe.streams[1]
        .tags
        .insert("GPSLatitude".into(), "1".into());
    assert!(!already_small(&probe, 1, limit, &plan));
    probe.streams[1].tags.clear();
    probe.streams.push(probe.streams[1].clone());
    assert!(!already_small(&probe, 1, limit, &plan));
    probe.streams.pop();
    probe.streams[0].bit_rate = None;
    assert!(!video_plan(&probe, limit).unwrap().copy_video);
    probe.streams[0].avg_frame_rate = "0/0".into();
    assert!(video_plan(&probe, limit).is_err());
}

#[test]
fn no_audio_uses_the_available_budget_and_portrait_fits_the_same_rung() {
    let mut probe = fixture(30, 10.0);
    probe.streams.pop();
    probe.streams[0].width = 1080;
    probe.streams[0].height = 1920;
    probe.streams[0].bit_rate = Some("750000".into());
    let plan = video_plan(&probe, 20_000_000).unwrap();
    assert!(plan.copy_video);
    assert_eq!(plan.audio_kbps, 0.0);
    assert!(already_small(&probe, 1, 20_000_000, &plan));
    assert!(longest_seconds(20_000_000, 30.0, false) > longest_seconds(20_000_000, 30.0, true));
}

#[test]
fn a_long_already_small_mp4_does_not_need_the_ladders_encode_floor() {
    let mut probe = fixture(30, 600.0);
    probe.streams[0].bit_rate = Some("100000".into());
    probe.streams[1].bit_rate = Some("48000".into());
    assert!(already_shareable(&probe, 12_000_000, 20_000_000));
    probe.streams[0].pix_fmt = "yuv420p10le".into();
    assert!(!already_shareable(&probe, 12_000_000, 20_000_000));
}
