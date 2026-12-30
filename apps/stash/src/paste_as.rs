//! Paste as: the menu Shift+Enter opens on an entry, and the work behind its picks.
//!
//! Flip's engine (the `flip` library) converts a temporary copy that Stash then pastes; the entry and any
//! original file are never changed. This module holds the pure parts (which items a given entry gets, the
//! Markdown check, names), the worker that converts, and the cleanup of old output folders. The window
//! thread's side (the menu, the footer, the paste) is in `app.rs`.

use crate::store::Body;
use anyhow::Context;
use flip::{
    Engine,
    batch::{Canceled, Cancellation},
    heif, media,
    plan::{self, Detection, Format, Kind, Preset, SAMPLE_LIMIT},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use windows::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
};

/// Output folders older than this are deleted (at startup and before each Paste as). A day outlasts any upload the
/// target app may still be running from the last paste.
pub const MAX_FOLDER_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// A new output folder is `<entry id>-<n>`; this many tries is far more than the folders one entry can leave in a day.
const MAX_FOLDER_TRIES: u32 = 10_000;
/// Milliseconds between the FILETIME epoch (1601-01-01) and the Unix epoch (1970-01-01).
const UNIX_TO_FILETIME_EPOCH_MS: u64 = 11_644_473_600_000;
/// A FILETIME counts 100 ns ticks, which is 10,000 per millisecond.
const FILETIME_TICKS_PER_MS: u64 = 10_000;

/// What a picked item does.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// Paste the entry's text without its HTML and RTF, or a file entry's paths as text (the old Shift+Enter).
    PlainText,
    /// Paste the Markdown text with its markup stripped (`flip::text`).
    MarkdownAsText,
    /// Convert a copy with Flip's engine and paste the file or files.
    Convert(Target),
}

/// What a conversion produces.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    Format(Format),
    /// Flip's "Smaller": recompress in each input's own format at the Smaller preset (a stored image is a PNG).
    Smaller,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub choice: Choice,
    /// The menu text, shown as is: the suite's menu (`sill::dropdown`) has no `&` mnemonics; a typed letter moves to
    /// the next row starting with it.
    pub label: String,
}

/// Which native tools Flip's own lookup finds. Stash ships neither, so what is missing is left out of the menu
/// instead of failing when picked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Codecs {
    /// ffmpeg and ffprobe both (`flip::media::tools_found`).
    pub ffmpeg: bool,
    pub heif: bool,
}

/// The last encoder search's answer; `None` until the first one, started at launch (`start`), ends.
static FOUND: Mutex<Option<Codecs>> = Mutex::new(None);
/// True while a search runs on its worker, so menus opened meanwhile start no second one.
static SEARCHING: AtomicBool = AtomicBool::new(false);

impl Codecs {
    /// Nothing found: what a menu offers before the first search answers.
    const NONE: Codecs = Codecs { ffmpeg: false, heif: false };

    /// Flip's lookup: file-existence checks beside the exe, on PATH, and in WinGet's folder. A PATH entry on an
    /// unreachable network share can stall it for seconds, so it runs only on a worker (`refresh`).
    fn search() -> Codecs {
        Codecs { ffmpeg: media::tools_found(), heif: heif::library_found() }
    }

    /// What the menus offer, without touching the disk: the last search's answer. Each call also starts a new
    /// search for the next menu, so a tool installed while Stash runs shows from the menu after it lands.
    pub fn known() -> Codecs {
        refresh();
        FOUND.lock().unwrap_or_else(PoisonError::into_inner).unwrap_or(Codecs::NONE)
    }

    /// Whether a target's encoder is present (the same rule as `flip::Engine::can_encode`).
    fn can_write(self, target: Format) -> bool {
        match target {
            Format::Avif => self.heif,
            t if t.is_video() || t.is_audio() => self.ffmpeg,
            _ => true,
        }
    }

    /// Whether a source's decoder is present: video and audio need ffmpeg, HEIC and AVIF need libheif.
    fn can_read(self, source: &Detection) -> bool {
        match source.kind {
            Kind::Video | Kind::Audio => self.ffmpeg,
            Kind::Heic => self.heif,
            _ => source.source != "avif" || self.heif,
        }
    }
}

/// Starts an encoder search on a worker unless one is running; it stores its answer for `Codecs::known`.
fn refresh() {
    if SEARCHING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        let found = Codecs::search();
        *FOUND.lock().unwrap_or_else(PoisonError::into_inner) = Some(found);
        SEARCHING.store(false, Ordering::Release);
    });
}

/// At launch: deletes the last day's leftover output folders and starts the first encoder search, so the first
/// Paste as menu already knows what this machine has.
pub fn start(data_dir: &Path) {
    remove_old(&root(data_dir), SystemTime::now(), MAX_FOLDER_AGE);
    refresh();
}

/// Whether `text` has Markdown worth stripping: a heading, list item, quote, code fence, bold at the start of a line,
/// or a link or image there. Anything subtler would make the item do nothing visible.
pub fn has_markdown(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start_matches(' ');
        let hashes = line.bytes().take_while(|&b| b == b'#').count();
        let heading = (1..=MAX_HEADING_LEVEL).contains(&hashes) && line[hashes..].starts_with(' ');
        let digits = line.bytes().take_while(u8::is_ascii_digit).count();
        let numbered = digits > 0 && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "));
        let link = (line.starts_with('[') || line.starts_with("![")) && line.contains("](");
        heading || numbered || link || ["- ", "* ", "+ ", "> ", "```", "~~~", "**"].iter().any(|marker| line.starts_with(marker))
    })
}

/// CommonMark allows ATX headings from one to six `#`.
const MAX_HEADING_LEVEL: usize = 6;

/// The Paste as items for an entry, in menu order. Empty means the entry has nothing to pick (a key, or text with
/// no rich format and no Markdown), so Shift+Enter just pastes it.
pub fn menu(body: &Body, secret: bool, codecs: Codecs) -> Vec<Item> {
    if secret {
        return Vec::new();
    }
    let mut items = Vec::new();
    match body {
        Body::Text { text, html, rtf } => {
            if html.is_some() || rtf.is_some() {
                items.push(item(Choice::PlainText, "Plain text"));
            }
            if has_markdown(text) {
                items.push(item(Choice::MarkdownAsText, "Markdown as plain text"));
            }
        }
        Body::Image { .. } => {
            // A stored image is always a PNG, so it gets a PNG's targets.
            let png = Detection { kind: Kind::Image, source: "png".into(), animated: false };
            push_conversions(&mut items, plan::availability(png), codecs);
        }
        Body::Files { paths } => {
            items.push(item(Choice::PlainText, "Paths as text"));
            let sampled = || paths.iter().take(SAMPLE_LIMIT).filter_map(|path| plan::guess_detection(path));
            if sampled().all(|source| codecs.can_read(&source)) {
                push_conversions(&mut items, plan::guess(paths), codecs);
            }
        }
    }
    items
}

fn item(choice: Choice, label: &str) -> Item {
    Item { choice, label: label.to_owned() }
}

/// The format items (upper-case extensions, as in Flip's Explorer menu), then Smaller.
fn push_conversions(items: &mut Vec<Item>, available: plan::Availability, codecs: Codecs) {
    for target in available.targets.into_iter().filter(|&t| codecs.can_write(t)) {
        let label = target.extension().to_ascii_uppercase();
        items.push(item(Choice::Convert(Target::Format(target)), &label));
    }
    if available.smaller {
        items.push(item(Choice::Convert(Target::Smaller), "Smaller"));
    }
}

/// The format Smaller keeps for `input`: its own, from the extension.
pub fn smaller_target(input: &Path) -> Option<Format> {
    plan::guess_detection(input)?.source.parse::<Format>().ok()
}

/// One Paste as conversion, run on a worker thread.
pub struct Job {
    pub inputs: Vec<PathBuf>,
    pub target: Target,
    /// Created empty by `new_folder`; each input is converted into its own numbered folder inside it.
    pub folder: PathBuf,
    /// Names an image entry's output `Image <stamp>.<ext>`; file entries keep their own stems.
    pub image_stamp: Option<String>,
    pub cancellation: Cancellation,
}

#[derive(Debug)]
pub enum Failure {
    Canceled,
    /// A short reason for the footer, and the full error for the log.
    Failed {
        notice: String,
        detail: String,
    },
}

pub struct Done {
    /// Tells a result from a job that was canceled and replaced.
    pub serial: u64,
    /// The job's output folder, removed when a finished result is never pasted (canceled late, or the clipboard
    /// write failed); `run` already removed it after a failure.
    pub folder: PathBuf,
    pub result: Result<Vec<PathBuf>, Failure>,
}

/// Converts every input in turn. `started(n)` is called before the nth input (1-based). Any failure or cancel
/// removes the whole output folder, so a half-finished batch is never pasted.
pub fn run(job: &Job, started: impl Fn(usize)) -> Result<Vec<PathBuf>, Failure> {
    let result = convert_all(job, started);
    if result.is_err() {
        // Best effort: whatever is left is swept by age later.
        let _ = fs::remove_dir_all(&job.folder);
    }
    result
}

fn convert_all(job: &Job, started: impl Fn(usize)) -> Result<Vec<PathBuf>, Failure> {
    let engine = Engine::default();
    let mut outputs = Vec::new();
    for (index, input) in job.inputs.iter().enumerate() {
        started(index + 1);
        let file = job.image_stamp.is_none().then(|| file_name(input));
        let step = (|| -> anyhow::Result<PathBuf> {
            let (target, preset) = match job.target {
                Target::Format(format) => (format, Preset::Normal),
                Target::Smaller => (smaller_target(input).context("not a format Flip can shrink")?, Preset::Smaller),
            };
            let folder = job.folder.join(index.to_string());
            fs::create_dir_all(&folder)?;
            let output = engine.convert_copy(input, target, preset, &folder, &|_| {}, &job.cancellation)?;
            match &job.image_stamp {
                Some(stamp) => {
                    let named = folder.join(format!("Image {stamp}.{}", target.extension()));
                    fs::rename(&output, &named)?;
                    Ok(named)
                }
                None => Ok(output),
            }
        })();
        match step {
            Ok(output) => outputs.push(output),
            Err(_) if job.cancellation.is_canceled() => return Err(Failure::Canceled),
            Err(error) if error.chain().any(|cause| cause.is::<Canceled>()) => return Err(Failure::Canceled),
            Err(error) => {
                return Err(Failure::Failed { notice: notice_for(&error, file.as_deref()), detail: format!("{error:#}") });
            }
        }
    }
    Ok(outputs)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| "this file".to_owned(), |n| n.to_string_lossy().into_owned())
}

/// The footer text for a failed conversion of `file`, or of a copied image when there is none; the full error goes to
/// the log. The reason comes before the name, since the footer is one line and a long name would cut off what follows.
pub fn notice_for(error: &anyhow::Error, file: Option<&str>) -> String {
    let said = format!("{error:#}");
    let reason = if error.chain().any(|c| c.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound)) {
        match file {
            Some(_) => "This file is missing",
            None => "It is missing",
        }
    } else if (said.contains("ffmpeg") || said.contains("ffprobe")) && said.contains("not found") {
        "ffmpeg isn't installed"
    } else if said.contains("libheif not found") {
        "HEIC and AVIF support isn't installed"
    } else {
        return format!("Couldn't convert {}.", file.unwrap_or("this image"));
    };
    match file {
        Some(file) => format!("Couldn't convert. {reason} ({file})."),
        None => format!("Couldn't convert this image. {reason}."),
    }
}

/// The footer text while converting: just "Converting" for one input, else the position in the batch.
pub fn converting_notice(position: usize, total: usize) -> String {
    if total <= 1 { "Converting".to_owned() } else { format!("Converting {position} of {total}") }
}

/// Where every Paste as output goes: `<root>\<entry id>-<n>\`.
pub fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("paste-as")
}

/// Creates a new empty folder for one job under `root`, so no two jobs (or runs) share names.
pub fn new_folder(root: &Path, entry_id: u64) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    for n in 1..=MAX_FOLDER_TRIES {
        let folder = root.join(format!("{entry_id}-{n}"));
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free Paste as folder name"))
}

/// Deletes folders under `root` last modified more than `max_age` before `now`; files and newer folders stay.
/// Returns how many it removed. Best effort: a folder another program holds open is left for the next sweep.
pub fn remove_old(root: &Path, now: SystemTime, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(root) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .filter(|meta| meta.is_dir())
            .and_then(|meta| meta.modified().ok())
            .is_some_and(|modified| now.duration_since(modified).is_ok_and(|age| age > max_age));
        if old && fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `2026-11-13 140215`: the local time an image was copied, safe in a file name.
pub fn stamp_text(year: u16, month: u16, day: u16, hour: u16, minute: u16, second: u16) -> String {
    format!("{year:04}-{month:02}-{day:02} {hour:02}{minute:02}{second:02}")
}

/// A FILETIME as a Unix-millisecond timestamp, or None before 1970.
pub fn unix_ms(file: FILETIME) -> Option<u64> {
    let ticks = u64::from(file.dwHighDateTime) << 32 | u64::from(file.dwLowDateTime);
    (ticks / FILETIME_TICKS_PER_MS).checked_sub(UNIX_TO_FILETIME_EPOCH_MS)
}

/// The local time of a Unix-millisecond timestamp as `stamp_text`, or None if Windows can't convert it.
pub fn local_stamp(unix_ms: u64) -> Option<String> {
    let ticks = unix_ms.checked_add(UNIX_TO_FILETIME_EPOCH_MS)?.checked_mul(FILETIME_TICKS_PER_MS)?;
    let file = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: both calls read only their inputs and write only the two SYSTEMTIMEs on this stack.
    let converted =
        unsafe { FileTimeToSystemTime(&file, &mut utc).and_then(|()| SystemTimeToTzSpecificLocalTime(None, &utc, &mut local)) };
    converted.ok()?;
    Some(stamp_text(local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const ALL: Codecs = Codecs { ffmpeg: true, heif: true };
    const NONE: Codecs = Codecs { ffmpeg: false, heif: false };

    fn text(text: &str, html: bool) -> Body {
        Body::Text { text: text.into(), html: html.then(|| crate::store::Rich::Held("<b>x</b>".into())), rtf: None }
    }

    fn files(names: &[&str]) -> Body {
        Body::Files { paths: names.iter().map(PathBuf::from).collect() }
    }

    fn labels(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    #[test]
    fn rich_text_offers_plain_text_first() {
        let items = menu(&text("hello", true), false, ALL);
        assert_eq!(labels(&items), ["Plain text"]);
        assert_eq!(items[0].choice, Choice::PlainText);
    }

    #[test]
    fn plain_text_offers_markdown_only_when_it_has_markdown() {
        assert!(menu(&text("just words", false), false, ALL).is_empty());
        let items = menu(&text("# Title\n\nsome *words*", false), false, ALL);
        assert_eq!(labels(&items), ["Markdown as plain text"]);
        assert_eq!(items[0].choice, Choice::MarkdownAsText);
        // Rich Markdown gets both.
        let both = menu(&text("- one\n- two", true), false, ALL);
        assert_eq!(labels(&both), ["Plain text", "Markdown as plain text"]);
    }

    #[test]
    fn markdown_check_sees_line_start_syntax_only() {
        for yes in ["# h", "###### h", "- a", "* a", "1. a", "2) a", "> q", "```rust", "**bold** x", "[a](b)", "text\n- later"] {
            assert!(has_markdown(yes), "{yes}");
        }
        for no in ["", "plain", "#hashtag", "####### seven", "a - b", "1.5 apples", "x * y", "see [1] and (2)", "2026-11-13"] {
            assert!(!has_markdown(no), "{no}");
        }
    }

    #[test]
    fn a_key_has_no_menu() {
        assert!(menu(&text("# not really markdown", true), true, ALL).is_empty());
    }

    #[test]
    fn an_image_offers_the_png_targets_then_smaller() {
        let image = Body::Image { hash: 1, width: 4, height: 4 };
        let items = menu(&image, false, ALL);
        assert_eq!(labels(&items), ["WEBP", "JPG", "PNG", "AVIF", "GIF", "Smaller"]);
        assert_eq!(items[1].choice, Choice::Convert(Target::Format(Format::Jpg)));
        assert_eq!(items[5].choice, Choice::Convert(Target::Smaller));
    }

    #[test]
    fn a_missing_libheif_hides_avif_but_not_the_rest() {
        let image = Body::Image { hash: 1, width: 4, height: 4 };
        let items = menu(&image, false, Codecs { ffmpeg: true, heif: false });
        assert_eq!(labels(&items), ["WEBP", "JPG", "PNG", "GIF", "Smaller"]);
    }

    #[test]
    fn one_file_offers_paths_first_then_its_formats() {
        let items = menu(&files(&["C:\\x\\photo.jpg"]), false, ALL);
        assert_eq!(labels(&items), ["Paths as text", "WEBP", "JPG", "PNG", "AVIF", "GIF", "Smaller"]);
        assert_eq!(items[0].choice, Choice::PlainText);
    }

    #[test]
    fn a_video_needs_ffmpeg_and_a_mixed_selection_only_the_paths() {
        let video = files(&["D:\\clip.mov"]);
        assert_eq!(labels(&menu(&video, false, ALL)), ["Paths as text", "MP4", "MOV", "WEBM", "MKV", "Smaller"]);
        // Without ffmpeg nothing about a video can be converted, Smaller included.
        assert_eq!(labels(&menu(&video, false, NONE)), ["Paths as text"]);
        // A photo and a video share no format, but Smaller still applies to each in its own format (as in Explorer).
        assert_eq!(labels(&menu(&files(&["a.png", "b.mp4"]), false, ALL)), ["Paths as text", "Smaller"]);
        assert_eq!(labels(&menu(&files(&["a.png", "b.mp4"]), false, NONE)), ["Paths as text"]);
        assert_eq!(labels(&menu(&files(&["a.png", "b.jpg"]), false, ALL)).len(), 7);
    }

    #[test]
    fn heic_and_avif_sources_need_libheif() {
        let none = Codecs { ffmpeg: true, heif: false };
        assert_eq!(labels(&menu(&files(&["a.heic"]), false, none)), ["Paths as text"]);
        assert_eq!(labels(&menu(&files(&["a.avif"]), false, none)), ["Paths as text"]);
        assert!(menu(&files(&["a.heic"]), false, ALL).len() > 1);
    }

    #[test]
    fn unknown_files_get_only_paths() {
        assert_eq!(labels(&menu(&files(&["a.exe"]), false, ALL)), ["Paths as text"]);
    }

    #[test]
    fn smaller_keeps_each_files_own_format() {
        assert_eq!(smaller_target(Path::new("a.JPG")), Some(Format::Jpg));
        assert_eq!(smaller_target(Path::new("a.jpeg")), Some(Format::Jpg));
        assert_eq!(smaller_target(Path::new("a.mov")), Some(Format::Mov));
        assert_eq!(smaller_target(Path::new("a.exe")), None);
    }

    #[test]
    fn notices_are_short_and_say_why() {
        let missing = anyhow::Error::from(io::Error::from(io::ErrorKind::NotFound)).context("opening");
        assert_eq!(notice_for(&missing, Some("clip.mov")), "Couldn't convert. This file is missing (clip.mov).");
        assert_eq!(notice_for(&missing, None), "Couldn't convert this image. It is missing.");
        let no_ffmpeg = anyhow::anyhow!("ffmpeg.exe not found beside Flip, on PATH, or in the WinGet Gyan install");
        assert_eq!(notice_for(&no_ffmpeg, Some("clip.mov")), "Couldn't convert. ffmpeg isn't installed (clip.mov).");
        let no_ffprobe = anyhow::anyhow!("ffprobe.exe not found beside Flip, on PATH, or in the WinGet Gyan install");
        assert_eq!(notice_for(&no_ffprobe, Some("clip.mov")), "Couldn't convert. ffmpeg isn't installed (clip.mov).");
        // However long the name, the reason is in the part the footer shows.
        let long = notice_for(&no_ffmpeg, Some(&"x".repeat(200)));
        assert!(long.starts_with("Couldn't convert. ffmpeg isn't installed"), "{long}");
        assert_eq!(notice_for(&anyhow::anyhow!("boom"), None), "Couldn't convert this image.");
        assert_eq!(notice_for(&anyhow::anyhow!("boom"), Some("clip.mov")), "Couldn't convert clip.mov.");
        assert_eq!(converting_notice(1, 1), "Converting");
        assert_eq!(converting_notice(2, 5), "Converting 2 of 5");
    }

    #[test]
    fn stamps_are_zero_padded_and_file_name_safe() {
        assert_eq!(stamp_text(2026, 11, 3, 14, 2, 5), "2026-11-03 140205");
        let now = local_stamp(1_700_000_000_000).unwrap();
        assert_eq!(now.len(), "2026-11-13 140215".len());
        assert!(!now.contains(':'));
    }

    #[test]
    fn folders_never_collide_and_the_sweep_removes_only_old_ones() {
        let root = tempfile::tempdir().unwrap();
        let first = new_folder(root.path(), 7).unwrap();
        let second = new_folder(root.path(), 7).unwrap();
        assert_ne!(first, second);
        assert!(first.ends_with("7-1") && second.ends_with("7-2"));
        // File times tick at the system clock (about 16 ms), so wait longer than one tick.
        std::thread::sleep(Duration::from_millis(50));
        let newer = new_folder(root.path(), 8).unwrap();
        fs::write(root.path().join("stray.txt"), b"x").unwrap();
        let modified = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        // Choose `now` and the age so only folders older than `newer` qualify.
        let now = modified(&newer) + Duration::from_secs(10);
        let removed = remove_old(root.path(), now, Duration::from_secs(10));
        assert_eq!(removed, 2);
        assert!(!first.exists() && !second.exists());
        assert!(newer.exists());
        assert!(root.path().join("stray.txt").exists());
        // A day later even the newer one goes, and a missing root is fine.
        assert_eq!(remove_old(root.path(), SystemTime::now() + MAX_FOLDER_AGE * 2, MAX_FOLDER_AGE), 1);
        assert_eq!(remove_old(&root.path().join("missing"), SystemTime::now(), MAX_FOLDER_AGE), 0);
    }

    fn png(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        image::RgbImage::from_fn(8, 8, |x, y| image::Rgb([x as u8 * 30, y as u8 * 30, 99])).save(&path).unwrap();
        path
    }

    /// A Paste as job; every test that converts builds one, so this is where the process's conversions are pointed
    /// at a temporary encoding registry instead of the real `%LOCALAPPDATA%\Flip\encoding`.
    fn job(inputs: Vec<PathBuf>, target: Target, folder: PathBuf, stamp: Option<&str>) -> Job {
        flip::isolate_registry_for_tests();
        Job { inputs, target, folder, image_stamp: stamp.map(str::to_owned), cancellation: Cancellation::default() }
    }

    #[test]
    fn a_worker_run_converts_copies_and_names_an_image_from_its_stamp() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let input = png(source.path(), "0000000000000001.png");
        let before = fs::read(&input).unwrap();
        let folder = new_folder(root.path(), 1).unwrap();
        let seen = std::sync::Mutex::new(Vec::new());
        let target = Target::Format(Format::Jpg);
        let out =
            run(&job(vec![input.clone()], target, folder, Some("2026-11-13 140215")), |n| seen.lock().unwrap().push(n)).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].ends_with("Image 2026-11-13 140215.jpg"), "{:?}", out[0]);
        assert!(out[0].is_file());
        assert_eq!(*seen.lock().unwrap(), [1]);
        assert_eq!(fs::read(&input).unwrap(), before);
    }

    #[test]
    fn files_keep_their_stems_and_equal_stems_from_different_folders_do_not_collide() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let inputs = vec![png(a.path(), "pic.png"), png(b.path(), "pic.png")];
        let folder = new_folder(root.path(), 2).unwrap();
        let out = run(&job(inputs, Target::Format(Format::Webp), folder, None), |_| {}).unwrap();
        assert_eq!(out.len(), 2);
        assert_ne!(out[0], out[1]);
        assert!(out.iter().all(|p| p.file_name().unwrap() == "pic.webp" && p.is_file()));
    }

    #[test]
    fn a_failure_or_cancel_leaves_no_output_folder() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let good = png(source.path(), "good.png");
        let missing = source.path().join("gone.png");
        let folder = new_folder(root.path(), 3).unwrap();
        let jpg = Target::Format(Format::Jpg);
        let failed = run(&job(vec![good.clone(), missing], jpg, folder.clone(), None), |_| {});
        match failed {
            Err(Failure::Failed { notice, .. }) => {
                assert_eq!(notice, "Couldn't convert. This file is missing (gone.png).")
            }
            other => panic!("{other:?}"),
        }
        assert!(!folder.exists());
        let folder = new_folder(root.path(), 4).unwrap();
        let canceled = job(vec![good], jpg, folder.clone(), None);
        canceled.cancellation.cancel();
        assert!(matches!(run(&canceled, |_| {}), Err(Failure::Canceled)));
        assert!(!folder.exists());
    }

    #[test]
    fn smaller_on_files_converts_each_in_its_own_format() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let input = png(source.path(), "pic.png");
        let folder = new_folder(root.path(), 5).unwrap();
        let out = run(&job(vec![input], Target::Smaller, folder, None), |_| {}).unwrap();
        assert!(out[0].ends_with("pic.png"));
    }

    /// The Paste as fix: Flip's encoder search with and without an unreachable network folder first on PATH, and
    /// the menu's `Codecs::known` meanwhile. Run alone, since it changes PATH:
    /// `cargo test -p stash --release --lib health_bench_codec_search -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "timing probe that changes PATH; run alone with --test-threads=1"]
    fn health_bench_codec_search() {
        // TEST-NET-1 (RFC 5737): never routed, so an SMB connection to it waits out its timeout.
        const UNREACHABLE: &str = r"\\192.0.2.1\tools";
        let timed = |f: fn() -> Codecs| {
            let started = std::time::Instant::now();
            let found = f();
            (found, started.elapsed().as_secs_f64() * 1000.0)
        };
        let (found, local_ms) = timed(Codecs::search);
        println!("paste-as search, local PATH: {found:?} in {local_ms:.1} ms");
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut slow = std::ffi::OsString::from(format!("{UNREACHABLE};"));
        slow.push(&path);
        // SAFETY: run alone (--test-threads=1), so no other thread reads the environment while it changes.
        unsafe { std::env::set_var("PATH", &slow) };
        let worker = std::thread::spawn(move || timed(Codecs::search));
        let (_, menu_ms) = timed(Codecs::known);
        let (found, stalled_ms) = worker.join().unwrap();
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", &path) };
        println!(
            "paste-as search, {UNREACHABLE} first on PATH: {found:?} in {stalled_ms:.1} ms; Codecs::known meanwhile {menu_ms:.3} ms"
        );
    }
}
