use super::*;

fn round(quality: u8, values: &[f64]) -> Round {
    Round {
        quality,
        score: Score::from_windows(values.to_vec()).unwrap(),
        predicted_ratio: 0.5,
    }
}

#[test]
fn duration_windows_cover_short_and_long_files_without_overlap() {
    for (duration, count) in [(2.0, 1), (10.0, 1), (45.0, 3), (360.0, 4), (7200.0, 4)] {
        let samples = windows(duration);
        assert_eq!(samples.len(), count);
        for window in &samples {
            assert!(window.start >= 0.0 && window.start + window.seconds <= duration);
            assert_eq!(window.seconds, 2.0);
        }
        assert!(
            samples
                .windows(2)
                .all(|pair| pair[0].start + pair[0].seconds <= pair[1].start)
        );
    }
    assert_eq!(
        windows(4.0),
        [Window {
            start: 0.0,
            seconds: 4.0
        }]
    );
    assert!(windows(f64::NAN).is_empty());
    assert!(windows(0.0).is_empty());
}

#[test]
fn inverse_quality_search_tightens_failures_and_relaxes_excess_quality() {
    assert_eq!(next(&[], 22, 51), Some(22));
    assert_eq!(next(&[round(22, &[90.0])], 22, 51), Some(16));
    assert_eq!(next(&[round(22, &[99.0])], 22, 51), Some(25));
    assert_eq!(next(&[round(22, &[96.0])], 22, 51), None);
    assert_eq!(next(&[round(22, &[99.0, 92.9])], 22, 51), Some(20));
    // Measured slope -2, rather than the initial slope -1.
    let rounds = [round(20, &[98.0]), round(24, &[90.0])];
    assert_eq!(next(&rounds, 22, 51), Some(21));
    assert_eq!(estimate(&rounds, 51), Some(21));
    assert_eq!(
        next(
            &[round(20, &[98.0]), round(24, &[90.0]), round(21, &[94.0])],
            22,
            51
        ),
        None
    );
    assert_eq!(corrective_quality(22, &round(22, &[90.0]).score, &[]), 16);
    assert_eq!(corrective_quality(22, &round(22, &[95.0]).score, &[]), 20);
    assert!(Score::from_windows(vec![f64::NAN]).is_err());
}

#[test]
fn codec_policy_keeps_the_source_unless_the_setting_allows_newer_codecs() {
    let working = ["av1_qsv", "hevc_qsv", "h264_qsv", "libx264"].map(str::to_owned);
    for (source, container, old, new) in [
        ("hevc", Format::Mp4, Codec::Hevc, Codec::Av1),
        ("vp9", Format::Webm, Codec::Vp9, Codec::Av1),
        ("vp9", Format::Mkv, Codec::Vp9, Codec::Av1),
        ("av1", Format::Mp4, Codec::Av1, Codec::Av1),
    ] {
        assert_eq!(
            choose(source, container, false, &working).unwrap().codec,
            old
        );
        assert_eq!(
            choose(source, container, true, &working).unwrap().codec,
            new
        );
    }
    let software = ["libx264".to_owned()];
    for newer in [false, true] {
        assert_eq!(
            choose("hevc", Format::Mp4, newer, &software).unwrap().codec,
            Codec::H264
        );
        assert_eq!(
            choose("vp9", Format::Webm, newer, &software).unwrap().codec,
            Codec::Vp9
        );
    }
    assert!(choose("h264", Format::Jpg, false, &working).is_none());
}

#[test]
fn prediction_counts_audio_and_other_copied_payloads() {
    assert_eq!(predicted_ratio(400, 1000, 1000), Some(0.7));
    assert_eq!(predicted_ratio(400, 1000, 0), Some(0.4));
    assert_eq!(predicted_ratio(400, 0, 1000), None);
    // A large copied audio track can prevent an otherwise promising video saving.
    assert!(predicted_ratio(50, 1000, 20000).unwrap() > 0.9);
}
