//! Normal conversion selection reads calibration but never starts it.
use super::{child, command};
use crate::batch::Cancellation;
use anyhow::Result;
#[cfg(feature = "presets")]
use anyhow::ensure;
use std::{sync::OnceLock, time::Duration};

/// NVENC rejects smaller test frames (128x128 failed on 2026-11-12).
const PROBE_SOURCE: &str = "color=s=320x240:d=0.04";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Default)]
pub(super) struct Selection {
    pub encoder: Option<&'static str>,
    #[cfg(feature = "presets")]
    cached: Option<(std::path::PathBuf, crate::calibration::Key)>,
}

impl Selection {
    /// Cache maintenance is best effort: an unwritable cache must not turn an
    /// already validated conversion into a failure or prevent a software retry.
    pub fn record(&self, failure: Option<&str>, cancellation: &Cancellation) {
        #[cfg(feature = "presets")]
        if let (Some(encoder), Some((path, key))) = (self.encoder, &self.cached) {
            let _ = crate::calibration::store::record(path, key, encoder, failure, cancellation);
        }
        #[cfg(not(feature = "presets"))]
        let _ = (failure, cancellation);
    }
}

pub(super) fn select(cancellation: &Cancellation) -> Result<Selection> {
    cancellation.check()?;
    #[cfg(feature = "presets")]
    if let Some(path) = crate::calibration::store::default_path().filter(|path| path.is_file()) {
        match crate::calibration::key::current(cancellation, None) {
            Ok(key) => {
                if let Some(calibration) = crate::calibration::store::read_valid(&path, &key) {
                    let ranked = calibration.ranked(crate::calibration::Codec::H264);
                    ensure!(
                        !ranked.is_empty(),
                        "no working H.264 encoder; rerun flip calibrate --force"
                    );
                    let encoder = ranked
                        .first()
                        .and_then(|encoder| crate::calibration::candidate(&encoder.name))
                        .filter(|candidate| candidate.name != "libx264")
                        .map(|candidate| candidate.name);
                    return Ok(Selection {
                        encoder,
                        cached: Some((path, key)),
                    });
                }
            }
            Err(error) if error.is::<crate::batch::Canceled>() => return Err(error),
            Err(_) => (), // An unreadable identity falls back to the current process's probe.
        }
    }
    Ok(Selection {
        encoder: probe(cancellation)?,
        #[cfg(feature = "presets")]
        cached: None,
    })
}

fn probe(cancellation: &Cancellation) -> Result<Option<&'static str>> {
    static HW: OnceLock<Option<&'static str>> = OnceLock::new();
    if let Some(cached) = HW.get() {
        return Ok(*cached);
    }
    let mut found = None;
    for encoder in ["h264_nvenc", "h264_qsv", "h264_amf"] {
        let mut command = command("ffmpeg")?;
        command.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            PROBE_SOURCE,
            "-frames:v",
            "1",
            "-c:v",
            encoder,
            "-f",
            "null",
            "-",
        ]);
        match child::run_limited(
            &mut command,
            cancellation,
            |_| {},
            Some(PROBE_TIMEOUT),
            None,
        ) {
            Ok((status, _)) if status.success() => {
                found = Some(encoder);
                break;
            }
            Ok(_) => (),
            Err(error) if error.is::<child::TimedOut>() => (),
            Err(error) => return Err(error),
        }
    }
    cancellation.check()?;
    // Engine serializes probing. Direct callers can race; keep the first full result.
    let _ = HW.set(found);
    Ok(*HW.get().unwrap_or(&found))
}
