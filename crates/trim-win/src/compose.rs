//! The whole-range encode through `Windows.Media.Editing.MediaComposition`, for hosts with no ffmpeg (Glimpse;
//! `docs/trim.md`, Smart cut). Exact to the frame, re-encodes everything it keeps.

use crate::Cancel;
use crate::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;
use trim::Keep;
use windows::{
    Foundation::TimeSpan,
    Media::{
        Editing::{MediaClip, MediaComposition, MediaTrimmingPreference},
        MediaProperties::MediaEncodingProfile,
        Transcoding::TranscodeFailureReason,
    },
    Storage::{CreationCollisionOption, StorageFile, StorageFolder},
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize},
    core::HSTRING,
};
use windows_future::{AsyncOperationProgressHandler, AsyncStatus};

/// `TimeSpan` counts 100 ns ticks (Windows.Foundation.TimeSpan).
const TICKS_PER_SECOND: f64 = 10_000_000.0;
/// How often a render in progress is checked for completion and the cancel flag.
const POLL: Duration = Duration::from_millis(20);
/// `RenderToFileAsync` reports its progress as a percentage (0 to 100).
const PERCENT: f64 = 100.0;
/// The prefix Windows' long-path form puts before a drive path (`\\?\C:\...`), which `std::fs::canonicalize` and
/// Flip's temporary files use; `StorageFile` and `StorageFolder` refuse it.
const VERBATIM_DISK: &str = r"\\?\";
/// The name (before the output's extension) of the file MediaComposition renders into, inside a scratch folder.
const RENDER_NAME: &str = "render";

fn fail(what: &str) -> impl Fn(windows::core::Error) -> Error + '_ {
    move |e| Error::Compose(format!("{what}: {e}"))
}

fn span(seconds: f64) -> TimeSpan {
    TimeSpan {
        Duration: (seconds.max(0.0) * TICKS_PER_SECOND).round() as i64,
    }
}

/// Trims `input` to `keep` into `output` by rendering the kept range; blocks the calling thread, doing the
/// WinRT work on a worker thread of its own (the calling thread may be a UI thread that must not block on WinRT).
pub fn trim(input: &Path, keep: Keep, output: &Path, cancel: &dyn Cancel) -> Result<(), Error> {
    trim_reporting(input, keep, output, cancel, &std::env::temp_dir(), &|_| {})
}

/// `trim` that renders in a scratch folder under `scratch_root` and tells `progress` how far the render is, 0 to 1.
pub fn trim_reporting(
    input: &Path,
    keep: Keep,
    output: &Path,
    cancel: &dyn Cancel,
    scratch_root: &Path,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    let absolute = |p: &Path| {
        std::path::absolute(p)
            .map(plain)
            .map_err(|e| Error::Io("resolving a path".into(), e))
    };
    let input = absolute(input)?;
    // Windows renders into a file of its own making (CreateFileAsync replaces whatever is there), so it renders into
    // a scratch folder of Trim's own (removed when `scratch` drops, or swept if the host dies) and the result is
    // copied into `output` in place: a caller's temporary file (Flip's journal tracks its identity) stays the same
    // file.
    let scratch = crate::Scratch::create(&crate::owned_dir(scratch_root)?)?;
    let extension = output.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let rendered = absolute(&scratch.path().join(format!("{RENDER_NAME}.{extension}")))?;
    let result = thread::scope(|scope| {
        scope
            .spawn(|| render(&input, keep, &rendered, cancel, progress))
            .join()
            .unwrap_or_else(|_| Err(Error::Compose("the render thread panicked".into())))
    })
    .and_then(|()| copy_into(&rendered, output, cancel));
    drop(scratch);
    result
}

/// Copies `from` over `to`'s contents, keeping `to` the same file (truncated and rewritten, not replaced), a chunk
/// at a time so a cancel stops a long copy.
fn copy_into(from: &Path, to: &Path, cancel: &dyn Cancel) -> Result<(), Error> {
    let source =
        std::fs::File::open(from).map_err(|e| Error::Io("reading the render".into(), e))?;
    let target =
        std::fs::File::create(to).map_err(|e| Error::Io("writing the trimmed file".into(), e))?;
    crate::copy_chunks(source, target, u64::MAX, cancel, "writing the trimmed file").map(drop)
}

/// A drive path without the `\\?\` prefix, which the Storage APIs don't take; other paths unchanged.
fn plain(path: PathBuf) -> PathBuf {
    match path
        .to_str()
        .and_then(|text| text.strip_prefix(VERBATIM_DISK))
    {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

fn render(
    input: &Path,
    keep: Keep,
    output: &Path,
    cancel: &dyn Cancel,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    // Already initialized in another mode on this thread is fine; the thread is fresh so it is normally the first.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let source = StorageFile::GetFileFromPathAsync(&HSTRING::from(input.as_os_str()))
        .and_then(|op| op.join())
        .map_err(fail("opening the clip"))?;
    let clip = MediaClip::CreateFromFileAsync(&source)
        .and_then(|op| op.join())
        .map_err(fail("reading the clip"))?;
    // MediaComposition renders one video stream and one embedded audio track (`SelectedEmbeddedAudioTrackIndex`)
    // and nothing else; a file with more is refused rather than saved without it.
    if let Some(refusal) = crate::source_streams::composition_refusal(input)? {
        return Err(refusal);
    }
    let original = clip.OriginalDuration().map_err(fail("reading the clip"))?;
    let original_seconds = original.Duration as f64 / TICKS_PER_SECOND;
    clip.SetTrimTimeFromStart(span(keep.start))
        .map_err(fail("trimming"))?;
    clip.SetTrimTimeFromEnd(span(original_seconds - keep.end))
        .map_err(fail("trimming"))?;
    let composition = MediaComposition::new().map_err(fail("composing"))?;
    composition
        .Clips()
        .and_then(|clips| clips.Append(&clip))
        .map_err(fail("composing"))?;

    let folder = output
        .parent()
        .ok_or_else(|| Error::Compose("the output has no folder".into()))?;
    let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(folder.as_os_str()))
        .and_then(|op| op.join())
        .map_err(fail("opening the output folder"))?;
    let name = output.file_name().unwrap_or_default();
    let destination = folder
        .CreateFileAsync(
            &HSTRING::from(name),
            CreationCollisionOption::ReplaceExisting,
        )
        .and_then(|op| op.join())
        .map_err(fail("creating the output"))?;

    // The source's own encoding (codec, size, frame rate, bitrate) so the result looks like the original;
    // the default profile if the source's can't be encoded (Glimpse's AV1, say).
    let with_source_profile = MediaEncodingProfile::CreateFromFileAsync(&source)
        .and_then(|op| op.join())
        .and_then(|profile| {
            composition.RenderToFileWithProfileAsync(
                &destination,
                MediaTrimmingPreference::Precise,
                &profile,
            )
        });
    let result = match with_source_profile {
        Ok(op) => wait(&op, cancel, progress),
        Err(_) => Err(Error::Compose(
            "the source's encoding profile is unavailable".into(),
        )),
    };
    let result = match result {
        Err(Error::Compose(_)) => {
            let op = composition
                .RenderToFileWithTrimmingPreferenceAsync(
                    &destination,
                    MediaTrimmingPreference::Precise,
                )
                .map_err(fail("rendering"))?;
            wait(&op, cancel, progress)
        }
        other => other,
    };
    if result.is_err() {
        let _ = std::fs::remove_file(output);
    }
    result
}

/// Waits for a render, canceling it when `cancel` is set and passing its progress on. This is the blocking wait the
/// design calls `.get()` (windows-future 0.3 names it `join`), spelled as a poll so the cancel flag is seen. The
/// render reports progress on a thread of its own; the poll hands the latest share to `progress` on this one.
fn wait(
    op: &windows_future::IAsyncOperationWithProgress<TranscodeFailureReason, f64>,
    cancel: &dyn Cancel,
    progress: &dyn Fn(f64),
) -> Result<(), Error> {
    let latest = Arc::new(AtomicU64::new(0f64.to_bits()));
    let sink = latest.clone();
    // No progress is only a missing percentage, never a failed render.
    let _ = op.SetProgress(&AsyncOperationProgressHandler::new(
        move |_, percent: windows_core::Ref<f64>| {
            let percent: f64 = *percent;
            sink.store(
                (percent / PERCENT).clamp(0.0, 1.0).to_bits(),
                Ordering::Relaxed,
            );
            Ok(())
        },
    ));
    let mut canceled = false;
    let mut told = 0f64;
    while op.Status().map_err(fail("rendering"))? == AsyncStatus::Started {
        if cancel.is_set() && !canceled {
            let _ = op.Cancel();
            canceled = true;
        }
        let share = f64::from_bits(latest.load(Ordering::Relaxed));
        if share > told {
            told = share;
            progress(share);
        }
        thread::sleep(POLL);
    }
    if canceled {
        return Err(Error::Canceled);
    }
    match op.join().map_err(fail("rendering"))? {
        TranscodeFailureReason::None => Ok(()),
        reason => Err(Error::Compose(format!("rendering failed ({reason:?})"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verbatim_prefix_goes_only_from_drive_paths() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\v\a.mp4")),
            PathBuf::from(r"C:\v\a.mp4")
        );
        assert_eq!(
            plain(PathBuf::from(r"\\?\UNC\host\share\a.mp4")),
            PathBuf::from(r"\\?\UNC\host\share\a.mp4")
        );
        assert_eq!(
            plain(PathBuf::from(r"C:\v\a.mp4")),
            PathBuf::from(r"C:\v\a.mp4")
        );
    }
}
