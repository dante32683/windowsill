//! Trim mode's Save, on the job's worker (`docs/trim.md`, Saving): `trim_win::trim_file` cuts the kept range into
//! the temporary file Flip's engine makes beside the clip, and `Engine::replace_with_since_cancellable` publishes it
//! over the clip through the undo journal, only if the clip is still the file trim mode opened and Cancel wasn't
//! pressed before the original moves (the engine checks again after the cut, and once it holds the undo lock). The ffmpeg it uses is Flip's
//! lookup (`flip::media::tool`: beside the host's exe, on PATH, or WinGet's Gyan install); without one, a video is
//! re-encoded whole through Windows and a WAV is cut in-process.

use crate::jobs::{self, Ending, Message};
use flip::{batch::Cancellation, undo::SourceStamp};
use std::{
    path::Path,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};
use trim::Keep;

/// Cuts `file` to `keep` and saves it over the file, reporting progress to the card's notice slot.
pub(crate) fn save(
    file: &Path,
    keep: Keep,
    opened: &SourceStamp,
    progress: &Sender<Message>,
    window: isize,
    cancellation: &Cancellation,
    log: fn(&str),
) -> Result<Ending, String> {
    let engine = flip::Engine::default();
    let (ffmpeg, ffprobe) = (flip::media::tool("ffmpeg").ok(), flip::media::tool("ffprobe").ok());
    let tools = ffmpeg.as_deref().zip(ffprobe.as_deref());
    match tools {
        Some((ffmpeg, _)) => log(&format!("trim {}: ffmpeg {}", file.display(), ffmpeg.display())),
        None => log(&format!("trim {}: no ffmpeg, so Windows re-encodes the kept range", file.display())),
    }
    // Before the engine's own read guard opens the clip, which would count as a holder here.
    if !wait_until_renamable(file) {
        log(&format!("trim {}: still held by another program; saving anyway", file.display()));
    }
    let canceled = || cancellation.is_canceled();
    let report = |fraction: f64| {
        let _ = progress.send(Message::Progress(fraction));
        jobs::wake(window);
    };
    let refused = std::cell::Cell::new(false);
    let saved = engine
        .replace_with_since_cancellable(file, opened, cancellation, |input, temp| {
            trim_win::trim_file_reporting(input, keep, temp, tools, &canceled, &report).map_err(|error| {
                refused.set(matches!(error, trim_win::Error::Unkept(_)));
                // A canceled job's ending logs only "canceled", so a cancel that couldn't stop ffmpeg cleanly (its
                // files still held) is logged here.
                if cancellation.is_canceled() && !matches!(error, trim_win::Error::Canceled) {
                    log(&format!("trim {}: canceled, but {}", file.display(), error.detail()));
                }
                anyhow::anyhow!("{error}: {}", error.detail())
            })?;
            Ok(())
        })
        .map_err(|error| format!("{error:#}"));
    let saved = match saved {
        Err(why) if refused.get() => {
            log(&format!("trim {}: refused, nothing changed: {why}", file.display()));
            return Ok(Ending::Said(UNKEPT));
        }
        other => other?,
    };
    Ok(Ending::Changed(jobs::outcome_of(&engine, file, &saved.output)?))
}

/// What the row says when the clip has a stream a trim can't carry (`trim_win::Error::Unkept`: subtitles, say);
/// the log names the streams. It starts with "Couldn't", as every failure does (cohesion rule 10, `docs/design.md`),
/// and as a refused Rotate says "Couldn't rotate".
const UNKEPT: &str = "Couldn't trim · has tracks Trim can't keep";

/// How long a save waits for other handles on the clip to close before it publishes, and how often it looks. The
/// media engine lets go of a file a moment after `Shutdown` returns, and Explorer's thumbnailer or the indexer may
/// open a clip just staged or saved without sharing delete; Windows then refuses the rename that publishes the save
/// (seen on a desktop PC, 2026-11-16, as "being used by another process"). Two seconds covers both with room.
const FREE_PATIENCE: Duration = Duration::from_secs(2);
const FREE_POLL: Duration = Duration::from_millis(25);
/// Win32 `DELETE` access: the right a rename needs, which any handle opened without sharing delete blocks.
const DELETE_ACCESS: u32 = 0x0001_0000;
/// Share read, write, and delete: this probe never blocks anyone itself.
const SHARE_ALL: u32 = 0x7;

/// Waits up to `FREE_PATIENCE` until nothing else holds `file` in a way that blocks renaming it. True once it is
/// free; false when the time ran out (the caller tries anyway and reports Windows' refusal).
pub(crate) fn wait_until_renamable(file: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    let start = Instant::now();
    loop {
        let probe = std::fs::OpenOptions::new().access_mode(DELETE_ACCESS).share_mode(SHARE_ALL).open(file);
        if probe.is_ok() {
            return true;
        }
        if start.elapsed() >= FREE_PATIENCE {
            return false;
        }
        std::thread::sleep(FREE_POLL);
    }
}
