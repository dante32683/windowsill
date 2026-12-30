use super::*;

/// Fault injection is explicit and local to a job. Production has no environment-variable bypass.
#[derive(Default)]
pub(super) struct Hooks {
    #[cfg(test)]
    pub proof_failure: bool,
    #[cfg(test)]
    pub miss_floor: bool,
    #[cfg(test)]
    pub early_floor: bool,
    #[cfg(test)]
    pub isolated_store: Option<std::path::PathBuf>,
}

pub(super) fn record(job: &Job<'_>, encoder: &str, failure: Option<&str>, hooks: &Hooks) {
    #[cfg(test)]
    if hooks.isolated_store.is_some() {
        return;
    }
    let _ = hooks;
    let _ = crate::calibration::record_default(encoder, failure, job.cancellation);
}

pub(super) fn report(job: &Job<'_>, choice: &Choice) -> Result<Report> {
    Ok(Report {
        experimental: true,
        encoder: choice.encoder.clone(),
        original_bytes: std::fs::metadata(&job.plan.input)?.len(),
        windows: windows(job.seconds),
        rounds: Vec::new(),
        proofs: Vec::new(),
        full_encodes: 0,
        retried_in_software: false,
        checking_seconds: 0.0,
        encoding_seconds: 0.0,
        scoring_max_width: measure::MAX_WIDTH,
        scoring_max_height: measure::MAX_HEIGHT,
    })
}

fn unchanged(report: Report, reason: &str) -> Result<Outcome> {
    Ok(Outcome::Unchanged {
        reason: reason.into(),
        report,
    })
}

pub(super) fn run(
    job: &Job<'_>,
    output: &Path,
    choice: &Choice,
    mut report: Report,
    hooks: &Hooks,
) -> Result<Outcome> {
    let scratch = tempfile::Builder::new()
        .prefix(".flip-video-")
        .tempdir_in(output.parent().context("output has no parent")?)?;
    let kind = learned::video_kind(&choice.encoder, job.video.height);
    let store = learned::Store::default_location();
    #[cfg(test)]
    let store = hooks
        .isolated_store
        .as_ref()
        .map(learned::Store::at)
        .or(store);
    let start = store.as_ref().map_or(choice.default_quality(), |store| {
        store.video_start(&kind, choice.default_quality())
    });
    (job.progress)(checking());
    let checking_started = Instant::now();
    let mut source_video = 0u64;
    let mut source_other = 0u64;
    for window in &report.windows {
        let absolute = Window {
            start: window.start + job.start_time,
            seconds: window.seconds,
        };
        let bytes = measure::packet_bytes(
            &job.plan.input,
            Some(absolute),
            job.video.index,
            job.cancellation,
        )?;
        source_video = source_video.saturating_add(bytes.0);
        source_other = source_other.saturating_add(bytes.1);
    }
    while let Some(quality) = next(&report.rounds, start, choice.max_quality()) {
        let mut encoded = 0u64;
        let mut scores = Vec::new();
        for (index, window) in report.windows.iter().enumerate() {
            job.cancellation.check()?;
            let sample = scratch.path().join(format!("sample-{index}.mkv"));
            encode::sample(job, &sample, *window, choice, quality)?;
            encoded = encoded
                .saturating_add(measure::packet_bytes(&sample, None, 0, job.cancellation)?.0);
            scores.push(measure::window_score(job, &sample, 0, *window, false)?);
            std::fs::remove_file(sample)?;
        }
        let score = Score::from_windows(scores)?;
        let ratio = predicted_ratio(encoded, source_video, source_other)
            .context("no video packets in sample windows")?;
        #[cfg(test)]
        let ratio = if hooks.early_floor { 0.95 } else { ratio };
        report.rounds.push(Round {
            quality,
            score,
            predicted_ratio: ratio,
        });
    }
    report.checking_seconds += checking_started.elapsed().as_secs_f64();
    if let Some(value) = estimate(&report.rounds, choice.max_quality())
        && let Some(store) = &store
    {
        let _ = store.push_video(&kind, value);
    }
    let Some(chosen) = report
        .rounds
        .iter()
        .filter(|round| round.score.passes() && round.predicted_ratio <= 0.9)
        .min_by(|a, b| a.predicted_ratio.total_cmp(&b.predicted_ratio))
        .cloned()
    else {
        return unchanged(report, UNCHANGED);
    };
    let fingerprint = encode::copied_fingerprint(
        &job.plan.input,
        &job.before,
        job.video.index,
        job.cancellation,
    )?;
    let candidate = scratch
        .path()
        .join(format!("candidate.{}", job.plan.target.extension()));
    let mut quality = chosen.quality;
    for attempt in 0..2 {
        job.cancellation.check()?;
        let encoding = Instant::now();
        encode::full(job, &candidate, choice, quality)?;
        report.encoding_seconds += encoding.elapsed().as_secs_f64();
        report.full_encodes += 1;
        let bytes = std::fs::metadata(&candidate)?.len();
        let floor = crate::search::clears_saving_floor(bytes, report.original_bytes);
        #[cfg(test)]
        let floor = floor && !hooks.miss_floor;
        if !floor {
            return unchanged(report, UNCHANGED);
        }
        (job.progress)(checking());
        let checking_started = Instant::now();
        encode::validate(job, &candidate, choice)?;
        let after = media::probe_cancellable(&candidate, job.cancellation)?;
        let result_video = after
            .streams
            .iter()
            .position(crate::sharing::is_video)
            .context("candidate has no video")?;
        ensure!(
            encode::copied_fingerprint(
                &candidate,
                &after,
                after.streams[result_video].index,
                job.cancellation
            )? == fingerprint,
            "copied streams or their timing changed; original left intact"
        );
        let mut scores = Vec::new();
        for window in &report.windows {
            scores.push(measure::window_score(
                job,
                &candidate,
                after.streams[result_video].index,
                *window,
                true,
            )?);
        }
        let score = Score::from_windows(scores)?;
        #[cfg(test)]
        let score = if hooks.proof_failure {
            Score::from_windows(vec![0.0; report.windows.len()])?
        } else {
            score
        };
        report.checking_seconds += checking_started.elapsed().as_secs_f64();
        report.proofs.push(Proof {
            quality,
            bytes,
            score: score.clone(),
        });
        if score.passes() {
            job.cancellation.check()?;
            // The engine supplied a disposable file; copying preserves the scratch file's RAII cleanup.
            std::fs::copy(&candidate, output)?;
            record(job, &choice.encoder, None, hooks);
            return Ok(Outcome::Written {
                target: job.plan.target,
                report,
            });
        }
        if attempt == 0 {
            quality = corrective_quality(quality, &score, &report.rounds);
        }
    }
    record(job, &choice.encoder, Some(QUALITY_FAILURE), hooks);
    let _ = hooks;
    unchanged(report, QUALITY_FAILURE)
}
