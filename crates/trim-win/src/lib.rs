//! Trim's real cutters (`crates/preview-card/docs/trim.md`): ffmpeg behind the `trim::Cutter` seam
//! (`FfmpegCutter`), Windows' `MediaComposition` for hosts with no ffmpeg, and `trim_file`, the one call a UI
//! makes. No window, card, or filmstrip lives here. Software encoders only; hardware encoders are out of scope.

mod encoder;
mod error;
mod ffmpeg;
#[cfg(windows)]
mod mp4_tracks;
mod probe;
mod process;

#[cfg(windows)]
pub mod compose;
#[cfg(windows)]
mod job;
#[cfg(windows)]
mod source_streams;

pub use error::Error;
pub use ffmpeg::FfmpegCutter;
pub use probe::{Media, Stream};

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use trim::{Keep, Method};

/// The folder Trim keeps all its scratch folders in (the smart cut's pieces and MediaComposition's renders), under
/// the system temp directory (or a test's root). Only entries inside it are ever swept.
const OWNED_DIR: &str = "windowsill-trim";
/// Prefix of the scratch folders `trim_file` makes inside `OWNED_DIR`.
const SCRATCH_PREFIX: &str = "trim-";
/// The file `Scratch::create` writes into each folder it makes, right after making it: the sweep deletes only a
/// folder whose marker reads `owner_marker(pid)` for the pid in its name, so a folder Trim didn't make is never
/// deleted, whatever it is called.
const OWNER_MARKER: &str = "trim-owner";
/// How much a file copy moves between cancel checks: 1 MiB keeps memory flat and sees a cancel within milliseconds.
const COPY_CHUNK: usize = 1 << 20;
/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

/// What a trim polls to stop early: an `AtomicBool`, or any `Fn() -> bool` (the preview card passes its
/// `flip::batch::Cancellation` this way). Set, the running tool is killed and the call returns `Error::Canceled`.
pub trait Cancel: Sync {
    fn is_set(&self) -> bool;
}

impl Cancel for AtomicBool {
    fn is_set(&self) -> bool {
        self.load(Ordering::Relaxed)
    }
}

impl<F: Fn() -> bool + Sync> Cancel for F {
    fn is_set(&self) -> bool {
        self()
    }
}

/// Trims `input` to `keep` into `output`, choosing the method by `trim::method_for`: a WAV is cut by samples, a
/// file with ffmpeg tools (`Some((ffmpeg, ffprobe))`) is smart-cut, and without tools the whole kept range goes
/// through MediaComposition. A smart cut that can't match a stream falls back to MediaComposition too.
///
/// `output` should be a new path (a temp file the caller publishes): it is overwritten, and removed if the trim
/// fails or is canceled. Set `cancel` and the running ffmpeg is killed and the call returns `Error::Canceled`
/// within about 20 ms. Pieces are written under a scratch folder in the system temp directory, removed on every
/// exit.
pub fn trim_file(
    input: &Path,
    keep: Keep,
    output: &Path,
    tools: Option<(&Path, &Path)>,
    cancel: &dyn Cancel,
) -> Result<(), Error> {
    trim_file_reporting(input, keep, output, tools, cancel, &|_| {})
}

/// `trim_file` that tells `progress` how far it is, 0 to 1, as it goes: after each piece of a smart cut, and as
/// MediaComposition renders. A WAV cut and a single copy report nothing; they take a moment.
pub fn trim_file_reporting(
    input: &Path,
    keep: Keep,
    output: &Path,
    tools: Option<(&Path, &Path)>,
    cancel: &dyn Cancel,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    trim_in(
        input,
        keep,
        output,
        tools,
        cancel,
        &std::env::temp_dir(),
        progress,
    )
}

/// `trim_file` with the folder the scratch folder is made in chosen by the caller (tests use it to look inside).
pub fn trim_file_in(
    input: &Path,
    keep: Keep,
    output: &Path,
    tools: Option<(&Path, &Path)>,
    cancel: &dyn Cancel,
    scratch_root: &Path,
) -> Result<(), Error> {
    trim_in(input, keep, output, tools, cancel, scratch_root, &|_| {})
}

fn trim_in(
    input: &Path,
    keep: Keep,
    output: &Path,
    tools: Option<(&Path, &Path)>,
    cancel: &dyn Cancel,
    scratch_root: &Path,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    let owned = &owned_dir(scratch_root)?;
    sweep_stale(owned);
    // Every arm is an expression with no early return, so a failure always reaches the cleanup below.
    let result = match trim::method_for(input, tools.is_some()) {
        Method::Wav => trim_wav(input, keep, output, cancel),
        Method::SmartCut => {
            let (ffmpeg, ffprobe) =
                tools.expect("method_for returns SmartCut only when tools exist");
            let cutter = FfmpegCutter::new(ffmpeg, ffprobe, cancel);
            smart_cut_or_compose(&cutter, input, keep, output, scratch_root, progress)
        }
        Method::Encode => compose_whole_range(input, keep, output, cancel, scratch_root, progress),
    };
    // A cancel that lands after the last tool finished (during the WAV write or the render's copy) still counts:
    // the caller publishes `output` only on Ok.
    let result = result.and_then(|()| {
        if cancel.is_set() {
            Err(Error::Canceled)
        } else {
            Ok(())
        }
    });
    if result.is_err() {
        let _ = fs::remove_file(output);
    }
    result
}

/// Cuts a WAV by samples, streaming the kept range from the source in `COPY_CHUNK`s, so a long recording never sits
/// in memory and a cancel stops it between chunks.
fn trim_wav(input: &Path, keep: Keep, output: &Path, cancel: &dyn Cancel) -> Result<(), Error> {
    use std::io::{Seek, SeekFrom};
    let mut source = fs::File::open(input).map_err(|e| Error::Io("reading the WAV".into(), e))?;
    let cut = trim::wav::Located::read(&mut source)?.cut(keep);
    source
        .seek(SeekFrom::Start(cut.data.start))
        .map_err(|e| Error::Io("reading the WAV".into(), e))?;
    let what = "writing the trimmed WAV";
    let mut target =
        std::io::BufWriter::new(fs::File::create(output).map_err(|e| Error::Io(what.into(), e))?);
    target
        .write_all(&cut.header)
        .map_err(|e| Error::Io(what.into(), e))?;
    let want = cut.data.end - cut.data.start;
    let copied = copy_chunks(&mut source, &mut target, want, cancel, what)?;
    if copied != want {
        return Err(Error::Wav(trim::wav::Error::Read(
            std::io::ErrorKind::UnexpectedEof,
        )));
    }
    if cut.pad {
        target
            .write_all(&[0])
            .map_err(|e| Error::Io(what.into(), e))?;
    }
    target.flush().map_err(|e| Error::Io(what.into(), e))
}

/// Copies up to `limit` bytes from `source` to `target` a `COPY_CHUNK` at a time, stopping with `Error::Canceled`
/// when `cancel` is set. Returns the bytes copied; `what` names the step in an I/O error.
pub(crate) fn copy_chunks(
    mut source: impl Read,
    mut target: impl Write,
    limit: u64,
    cancel: &dyn Cancel,
    what: &str,
) -> Result<u64, Error> {
    let io = |e| Error::Io(what.to_owned(), e);
    let mut chunk = vec![0u8; COPY_CHUNK];
    let mut copied = 0u64;
    while copied < limit {
        if cancel.is_set() {
            return Err(Error::Canceled);
        }
        let want = (limit - copied).min(COPY_CHUNK as u64) as usize;
        let n = source.read(&mut chunk[..want]).map_err(io)?;
        if n == 0 {
            break;
        }
        target.write_all(&chunk[..n]).map_err(io)?;
        copied += n as u64;
    }
    target.flush().map_err(io)?;
    Ok(copied)
}

/// A smart cut in a scratch folder under `scratch_root`, after checking the file has no stream a trim would drop.
/// A stream this ffmpeg can't encode to match (HEVC or AV1 without libx265 or a software AV1 encoder, as in Flip's
/// minimal bundle) re-encodes the whole range through Windows instead of failing, unless Windows would drop
/// something the file has.
fn smart_cut_or_compose(
    cutter: &FfmpegCutter,
    input: &Path,
    keep: Keep,
    output: &Path,
    scratch_root: &Path,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    // A trim carries every stream or refuses; it never drops one quietly.
    let media = cutter.media(input)?;
    if let Some(refusal) = media.refusal() {
        return Err(refusal);
    }
    let cut = Scratch::create(&owned_dir(scratch_root)?).and_then(|scratch| {
        trim::smart_cut_reporting(cutter, input, keep, &scratch.0, output, progress)
    });
    match cut {
        Err(Error::Unmatched(why)) => match media.composition_refusal(&why) {
            Some(refusal) => Err(refusal),
            None => compose_whole_range(input, keep, output, cutter.cancel, scratch_root, progress),
        },
        other => other,
    }?;
    cutter.check_length(input, keep, output)
}

#[cfg(windows)]
fn compose_whole_range(
    input: &Path,
    keep: Keep,
    output: &Path,
    cancel: &dyn Cancel,
    scratch_root: &Path,
    progress: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    compose::trim_reporting(input, keep, output, cancel, scratch_root, progress)
}

#[cfg(not(windows))]
fn compose_whole_range(
    _: &Path,
    _: Keep,
    _: &Path,
    _: &dyn Cancel,
    _: &Path,
    _: &(dyn Fn(f64) + Sync),
) -> Result<(), Error> {
    Err(Error::Compose(
        "MediaComposition exists only on Windows".into(),
    ))
}

/// A scratch folder removed when dropped, whichever way the trim ends (an error, a cancel, or a panic).
pub(crate) struct Scratch(PathBuf);

/// Trim's own folder under `root` (`OWNED_DIR`), made if it isn't there. A reparse point (a link to somewhere
/// else) is refused, so a sweep never follows one out of the folder.
pub(crate) fn owned_dir(root: &Path) -> Result<PathBuf, Error> {
    let dir = root.join(OWNED_DIR);
    fs::create_dir_all(&dir).map_err(|e| Error::Io("making Trim's temp folder".into(), e))?;
    let meta = fs::symlink_metadata(&dir)
        .map_err(|e| Error::Io("reading Trim's temp folder".into(), e))?;
    if is_reparse_point(&meta) || !meta.is_dir() {
        return Err(Error::Io(
            "Trim's temp folder".into(),
            std::io::Error::other(format!("{} is a link, not a folder", dir.display())),
        ));
    }
    Ok(dir)
}

/// `FILE_ATTRIBUTE_REPARSE_POINT` (winnt.h): a symbolic link or junction.
#[cfg(windows)]
const REPARSE_POINT: u32 = 0x400;

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

impl Scratch {
    /// A new folder in `owned` (`owned_dir`), made with `create_dir`, so an existing folder is never adopted (a name
    /// already taken moves on to the next number), with its owner marker written at once (`OWNER_MARKER`).
    pub(crate) fn create(owned: &Path) -> Result<Self, Error> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        loop {
            let name = format!(
                "{SCRATCH_PREFIX}{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = owned.join(name);
            match fs::create_dir(&path) {
                Ok(()) => {
                    // Made by this call, so it is ours to remove if the marker can't be written.
                    let scratch = Scratch(path);
                    fs::write(
                        scratch.0.join(OWNER_MARKER),
                        owner_marker(std::process::id()),
                    )
                    .map_err(|e| Error::Io("marking the scratch folder".into(), e))?;
                    return Ok(scratch);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io("making the scratch folder".into(), e)),
            }
        }
    }
}

/// Removes, inside Trim's own folder only, the scratch folders a process that is no longer running left (a host that
/// quit or crashed mid-trim never ran `Scratch`'s drop). A folder goes only when its name gives a pid and its marker
/// reads `owner_marker` for that pid; anything else (a file, a reparse point, an unmarked folder) is left alone.
fn sweep_stale(owned: &Path) {
    let Ok(entries) = fs::read_dir(owned) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_point(&meta) || !meta.is_dir() {
            continue;
        }
        let Some(pid) = entry.file_name().to_str().and_then(scratch_owner) else {
            continue;
        };
        let marked =
            fs::read_to_string(path.join(OWNER_MARKER)).is_ok_and(|text| text == owner_marker(pid));
        if !marked || pid == std::process::id() || owner_running(pid) {
            continue;
        }
        let _ = fs::remove_dir_all(&path);
    }
}

/// What a scratch folder's `OWNER_MARKER` file holds for the process `pid` that made it.
fn owner_marker(pid: u32) -> String {
    format!("windowsill-trim scratch folder of process {pid}\n")
}

/// The process id in a scratch folder's name (`trim-<pid>-<n>`); `None` for any other name.
fn scratch_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(SCRATCH_PREFIX)?;
    let (pid, counter) = rest.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(pid) && digits(counter) {
        pid.parse().ok()
    } else {
        None
    }
}

#[cfg(windows)]
fn owner_running(pid: u32) -> bool {
    job::running(pid)
}

#[cfg(not(windows))]
fn owner_running(_: u32) -> bool {
    true
}

impl Scratch {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_names_give_their_owner_and_other_names_none() {
        assert_eq!(scratch_owner("trim-4242-0"), Some(4242));
        assert_eq!(scratch_owner("trim-render-4242-3.mp4"), None);
        assert_eq!(scratch_owner("trim-win-test-4242-cancel"), None);
        assert_eq!(scratch_owner("trim-4242"), None);
        assert_eq!(scratch_owner("trim-4242-0.backup"), None);
        assert_eq!(scratch_owner("other-4242-0"), None);
    }

    #[cfg(windows)]
    #[test]
    fn only_a_quit_owners_marked_scratch_is_swept() {
        let root = std::env::temp_dir().join(format!("trim-win-sweep-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        // A process that has exited: its id names no running process once it is reaped (Windows may reuse the id
        // later, which would only leave the folder for another time).
        let mut gone = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        gone.wait().unwrap();
        let owned = owned_dir(&root).unwrap();
        let named = |n: u32, pid: u32| owned.join(format!("{SCRATCH_PREFIX}{pid}-{n}"));
        let (stale, unmarked, wrong_marker) = (
            named(0, gone.id()),
            named(1, gone.id()),
            named(2, gone.id()),
        );
        let mine = named(9, std::process::id());
        // The same name outside Trim's folder belongs to someone else too.
        let outside = root.join(format!("{SCRATCH_PREFIX}{}-0", gone.id()));
        for dir in [&stale, &unmarked, &wrong_marker, &mine, &outside] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("user-file.txt"), b"keep me").unwrap();
        }
        for (dir, pid) in [
            (&stale, gone.id()),
            (&mine, std::process::id()),
            (&outside, gone.id()),
        ] {
            fs::write(dir.join(OWNER_MARKER), owner_marker(pid)).unwrap();
        }
        fs::write(wrong_marker.join(OWNER_MARKER), owner_marker(gone.id() + 1)).unwrap();
        drop(gone);
        sweep_stale(&owned);
        assert!(!stale.exists(), "a quit process's marked scratch stayed");
        assert!(mine.exists(), "this process's own scratch was removed");
        for kept in [&unmarked, &wrong_marker, &outside] {
            assert!(
                kept.join("user-file.txt").exists(),
                "{} wasn't Trim's but was removed",
                kept.display()
            );
        }
        // A scratch folder is made new, never adopted, and carries its marker; dropping it removes it.
        let made = Scratch::create(&owned).unwrap();
        assert!(made.0.starts_with(&owned));
        assert_eq!(
            fs::read_to_string(made.0.join(OWNER_MARKER)).unwrap(),
            owner_marker(std::process::id())
        );
        let path = made.0.clone();
        drop(made);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
