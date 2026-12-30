//! Markup's saves (`docs/actions.md`, Markup; `docs/canvas.md`, section 4), on a job's worker: the in-card editor's
//! marks are drawn into the file's full-size upright picture, written as a PNG to a file this job created for itself,
//! empty and unique, in the temp folder (so no one else's file can be overwritten, published, or deleted in its
//! place), and that is published over the file through Flip's journal.
//!
//! The file is stamped when edit mode begins (`flip::undo::stamp_path`) and saved only if it is still that file
//! (`Engine::replace_with_since`). If it changed, was replaced, or went away meanwhile, the edit is kept beside it
//! as `<stem> (markup).png` (numbered if taken), and the card says so. Any other failure after Save (encoding, the
//! undo store, publishing) keeps the edit the same way and shows the failure; if even that copy can't be written,
//! the editor's own file is left in the temp folder and the log names it. A saved edit is never deleted unsaved.
//!
//! Save as copy (the in-card editor's Save arrow, and a card closed with unsaved marks) publishes the edit beside the
//! file under that same name through the journal (`undo::commit_added`), so Undo takes the copy away again; the file
//! itself is untouched. A clip's edit (`Edits::Handoff`, Stash) is never published: its PNG goes to the host, which
//! adds it as a new item (`hand_off_marked`).
//!
//! A lossless WebP (Glimpse's screenshots) comes back lossless: Flip's encoder picks lossless by what the pixels
//! look like, which would make a photo-like screenshot lossy, so Save writes the edit as lossless WebP itself when
//! the file was (`is_lossless_webp`). A host that copies on Save (`Card::set_copy_on_save`, Glimpse) also gets the
//! saved picture on the clipboard.

use crate::jobs::{Ending, outcome_of};
use anyhow::Context;
use flip::{
    plan::{Format, MAX_NAME_NUMBER, Preset, numbered_name},
    undo::{Retention, SourceChanged, SourceStamp, StoreOptions},
};
use markup::{
    Shot,
    model::{Model, Tool},
};
use std::{
    fs::OpenOptions,
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use windows::Win32::{
    Foundation::HWND,
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
};

/// How many names `Reserved` tries before giving up; another file at one of them is someone else's, never reused.
const RESERVE_TRIES: u64 = 100;
/// What a kept edit adds to the file's stem: `photo (markup).png`.
const COPY_SUFFIX: &str = " (markup)";
/// A picture's kept edit is always the editor's own PNG, whatever the file's format; a PDF's is a PDF. The edit's own
/// file carries its extension, and a kept or copied edit takes it from there (`extension_of`).
const PNG: &str = "png";
const PDF: &str = "pdf";
/// The name a Save as copy takes while it is written beside the file, before the journal publishes it.
const COPY_TEMP_PREFIX: &str = ".markup-";
/// A WebP's RIFF header: "RIFF", the file's size, "WEBP" (Google, "WebP Container Specification"), then its chunks.
const RIFF_HEADER_LEN: usize = 12;
/// A chunk's header: its four-letter id and its size, little-endian.
const CHUNK_HEADER_LEN: usize = 8;
/// How many chunks before the image's own the WebP scan reads: the extended format's header, a color profile, EXIF,
/// and XMP come first (the spec's order), so a few are enough, and a damaged file can't keep it reading.
const MAX_CHUNKS_BEFORE_IMAGE: usize = 16;

/// The in-card editor's Save (`edit.rs`), on the job's worker: the file is decoded whole and upright as the card
/// shows it (`peep_viewer::decode_upright`), the marks are drawn into it (`markup::export::render`), and the PNG is
/// published over the file through the journal, or kept beside it when the file changed (`save`).
///
/// A lossless WebP is written as lossless WebP (`is_lossless_webp`). A turn with nothing else (no marks, no crop) is
/// saved as the card's own Rotate saves, without loss (`flip::Engine::rotate_since`: a JPEG through its orientation
/// tag, the rest turned pixel for pixel), when Flip can turn the format; if that fails, the turned picture is saved
/// as any edit is. With `copy_to` (the card's window, when the host copies on Save) the picture also goes on the
/// clipboard once the save landed; a failed copy is reported in the outcome (`Outcome::not_copied`) without undoing
/// the save.
pub(crate) fn save_marked(
    file: &Path,
    model: &Model,
    stamp: &SourceStamp,
    blacked_out: bool,
    engine: &flip::Engine,
    copy_to: Option<isize>,
) -> Result<Ending, String> {
    let lossless_turn = turn_alone(model).filter(|_| flip::rotate::supports(file));
    // The clipboard needs the rendered picture either way; a lossless turn alone doesn't.
    let mut rendered = if lossless_turn.is_none() || copy_to.is_some() { Some(render_png(file, model)?) } else { None };
    if let Some(turn) = lossless_turn {
        match engine.rotate_since(file, stamp, turn) {
            Ok(saved) => {
                let mut ended = Ending::Changed(outcome_of(engine, file, &saved.output)?);
                if let (Some(window), Some((shot, png))) = (copy_to, &rendered) {
                    copy_saved(&mut ended, window, shot, png);
                }
                return Ok(ended);
            }
            Err(error) => crate::jobs::log_line(&format!(
                "markup: the turn alone didn't save without loss ({error:#}); saving the turned picture instead"
            )),
        }
    }
    let (shot, png) = match rendered.take() {
        Some(rendered) => rendered,
        None => render_png(file, model)?,
    };
    let lossless = if is_lossless_webp(file) {
        Some(markup::output::encode_webp(&shot).map_err(|error| format!("encoding the edit: {error}"))?)
    } else {
        None
    };
    let edited = Reserved::new(PNG).map_err(|error| format!("reserving the edit's file: {error}"))?;
    std::fs::write(edited.path(), &png).map_err(|error| format!("writing the edit: {error}"))?;
    let mut ended = save(file, stamp, edited, blacked_out, lossless.as_deref(), engine)?;
    if let Some(window) = copy_to {
        copy_saved(&mut ended, window, &shot, &png);
    }
    Ok(ended)
}

/// The quarter turns of a model that only turned the picture (no marks, no crop), as the turn Flip saves; None for
/// any other model.
fn turn_alone(model: &Model) -> Option<flip::rotate::Turn> {
    use flip::rotate::Turn;
    if !model.marks.is_empty() || model.crop != model.full {
        return None;
    }
    match model.turns() {
        1 => Some(Turn::Clockwise),
        2 => Some(Turn::Half),
        3 => Some(Turn::CounterClockwise),
        _ => None,
    }
}

/// After a Save that copies (`copy_to`): the saved picture goes on the clipboard, owned by `window`. A failed copy is
/// said in the outcome; the save stands.
fn copy_saved(ended: &mut Ending, window: isize, shot: &Shot, png: &[u8]) {
    let copied = markup::output::copy_image(HWND(window as *mut _), shot, png);
    match (ended, copied) {
        (_, Ok(())) => {}
        (Ending::Changed(outcome), Err(error)) => outcome.not_copied = Some(error.to_string()),
        (Ending::Kept { not_copied, .. }, Err(error)) => *not_copied = Some(error.to_string()),
        (_, Err(error)) => crate::jobs::log_line(&format!("markup: saved but couldn't copy: {error}")),
    }
}

/// Whether `file` is a WebP whose image chunk is VP8L, the lossless kind (Google, "WebP Container Specification":
/// a simple file's one chunk is `VP8 ` or `VP8L`; an extended one's `VP8X` header and its metadata chunks come
/// first). False for anything it can't read as one.
pub(crate) fn is_lossless_webp(file: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut reader) = std::fs::File::open(file) else { return false };
    let mut riff = [0u8; RIFF_HEADER_LEN];
    if reader.read_exact(&mut riff).is_err() || &riff[..4] != b"RIFF" || &riff[8..] != b"WEBP" {
        return false;
    }
    for _ in 0..MAX_CHUNKS_BEFORE_IMAGE {
        let mut chunk = [0u8; CHUNK_HEADER_LEN];
        if reader.read_exact(&mut chunk).is_err() {
            return false;
        }
        match &chunk[..4] {
            b"VP8L" => return true,
            b"VP8 " => return false,
            _ => {}
        }
        let size = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        // Chunks are padded to an even size.
        let skip = i64::from(size) + i64::from(size & 1);
        if reader.seek(SeekFrom::Current(skip)).is_err() {
            return false;
        }
    }
    false
}

/// A clip's Save (`Edits::Handoff`), on the job's worker: the same render as Save, in a PNG of its own that this job
/// leaves for the host, which adds it as a new item and removes it (`News::Edited`). Nothing is published.
pub(crate) fn hand_off_marked(file: &Path, model: &Model) -> Result<Ending, String> {
    let (_, png) = render_png(file, model)?;
    let edited = Reserved::new(PNG).map_err(|error| format!("reserving the edit's file: {error}"))?;
    std::fs::write(edited.path(), &png).map_err(|error| format!("writing the edit: {error}"))?;
    Ok(Ending::Handed(edited.keep()))
}

/// A PDF's Save (`docs/canvas.md`, section 13.7), on the job's worker: every page's marks go into the file as
/// annotations (`markup::pdf::save`, an incremental update), and the new PDF is published over the file through the
/// journal, or kept beside it as `<stem> (markup).pdf` when the file changed, as a picture's edit is. With a Black
/// out, its pages become pictures, the file is rewritten whole, and the unredacted original is kept a day, not 30.
pub(crate) fn save_pdf(
    file: &Path,
    pages: &[(u32, Model)],
    stamp: &SourceStamp,
    engine: &flip::Engine,
) -> Result<Ending, String> {
    let edited = write_pdf(file, pages)?;
    let blacked_out = pages.iter().any(|(_, model)| model.marks.iter().any(|mark| mark.tool == Tool::Blackout));
    save(file, stamp, edited, blacked_out, None, engine)
}

/// A PDF's Save as copy, on the job's worker or a forced close's: the same PDF as Save, published beside the file
/// as a new one (`save_copy`). A signed PDF always saves this way, so its signed revision stays as it was.
pub(crate) fn save_copy_pdf(file: &Path, pages: &[(u32, Model)], engine: &flip::Engine) -> Result<Ending, String> {
    let edited = write_pdf(file, pages)?;
    let ended = save_copy(file, edited.path(), engine);
    if ended.is_err() {
        edited.keep();
    }
    ended
}

/// `file` with `pages`' marks written in (as annotations, or a Black out's page as a picture drawn by Peep's PDF
/// renderer from `file`), in a PDF of this job's own.
fn write_pdf(file: &Path, pages: &[(u32, Model)]) -> Result<Reserved, String> {
    use std::io::Read;
    let mut original = Vec::new();
    let opened = std::fs::File::open(file).map_err(|error| format!("reading the PDF: {error}"))?;
    // One byte past the cap is enough to tell a file is too large, without reading a huge one whole.
    opened.take(markup::pdf::MAX_BYTES + 1).read_to_end(&mut original).map_err(|error| format!("reading the PDF: {error}"))?;
    let pages: Vec<(u32, &Model)> = pages.iter().map(|(part, model)| (*part, model)).collect();
    // A text mark's picture is drawn with Direct2D and WIC, which need COM on this worker; S_FALSE (already
    // initialized) needs the same uninitialize.
    // SAFETY: paired below on this same thread.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let written = markup::pdf::save(original, &pages, &|index, width, height| black_out_page(file, index, width, height));
    if com {
        // SAFETY: pairs the initialize above; the writer's Direct2D and WIC objects are gone with `save`.
        unsafe { CoUninitialize() };
    }
    let bytes = written?;
    let edited = Reserved::new(PDF).map_err(|error| format!("reserving the edit's file: {error}"))?;
    std::fs::write(edited.path(), &bytes).map_err(|error| format!("writing the edit: {error}"))?;
    Ok(edited)
}

/// Page `index` of the PDF at `file`, `width` pixels wide (about `height` tall), drawn by the renderer the card shows
/// pages with, for a Black out's page picture. A page past the whole-decode limits fails the save (`docs/canvas.md`,
/// section 13.4).
fn black_out_page(file: &Path, index: u32, width: u32, height: u32) -> Result<markup::pdf::PagePixels, String> {
    if !peep_viewer::fits_whole_decode(width, height) {
        return Err(markup::pdf::reason::PAGE_TOO_LARGE.to_owned());
    }
    let page =
        peep_viewer::render_pdf_page(file, index, width).map_err(|error| format!("drawing page {}: {error}", index + 1))?;
    Ok(markup::pdf::PagePixels { width: page.width, height: page.height, bgra: page.bgra })
}

/// The in-card editor's Save as copy, on the job's worker or a forced close's: the same render as Save, published
/// beside the file as a new one (`save_copy`).
pub(crate) fn save_copy_marked(file: &Path, model: &Model, engine: &flip::Engine) -> Result<Ending, String> {
    let (_, png) = render_png(file, model)?;
    let edited = Reserved::new(PNG).map_err(|error| format!("reserving the edit's file: {error}"))?;
    std::fs::write(edited.path(), &png).map_err(|error| format!("writing the edit: {error}"))?;
    let ended = save_copy(file, edited.path(), engine);
    if ended.is_err() {
        edited.keep();
    }
    ended
}

/// The in-card editor's Copy, on the job's worker: the same render as Save, put on the clipboard with the card's
/// window as its owner. The file is untouched.
pub(crate) fn copy_marked(file: &Path, model: &Model, window: isize) -> Result<Ending, String> {
    let (shot, png) = render_png(file, model)?;
    markup::output::copy_image(HWND(window as *mut _), &shot, &png).map_err(|error| error.to_string())?;
    Ok(Ending::Done)
}

/// `file` with `model`'s marks drawn in, cropped, as a shot and its PNG.
fn render_png(file: &Path, model: &Model) -> Result<(Shot, Vec<u8>), String> {
    // WIC and Direct2D need COM on this worker; S_FALSE (already initialized) needs the same uninitialize.
    // SAFETY: paired below on this same thread.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let shot = peep_viewer::decode_upright(file).and_then(|source| markup::export::render(source, model));
    if com {
        // SAFETY: pairs the initialize above; the WIC and Direct2D objects are gone with `render`.
        unsafe { CoUninitialize() };
    }
    let shot = shot.map_err(|error| format!("drawing the marks: {error}"))?;
    let png = markup::output::encode_png(&shot).map_err(|error| format!("encoding the edit: {error}"))?;
    Ok((shot, png))
}

/// After a Save wrote the PNG `edited`: publishes it over `file` (`save_edit`). On an error the edit is only in
/// `edited`, which is then left where the error says.
fn save(
    file: &Path,
    opened: &SourceStamp,
    edited: Reserved,
    blacked_out: bool,
    lossless: Option<&[u8]>,
    engine: &flip::Engine,
) -> Result<Ending, String> {
    let ended = save_edit(file, opened, edited.path(), lossless, engine, blacked_out);
    if ended.is_err() {
        edited.keep();
    }
    ended
}

/// Save as copy: publishes the edit `edited` beside `file` as `<stem> (markup).png` (numbered if taken; `.pdf` for a
/// PDF's edit) through the
/// journal, so Undo on the copy takes it away. If the journal can't take it, the edit is still kept beside the file
/// (`keep_copy`) and the card says saving failed. An error means the edit is only in `edited`.
fn save_copy(file: &Path, edited: &Path, engine: &flip::Engine) -> Result<Ending, String> {
    let error = match publish_copy(file, edited, engine) {
        Ok(copy) => return Ok(Ending::Changed(outcome_of(engine, file, &copy)?)),
        Err(error) => error,
    };
    match keep_copy(edited, file) {
        Ok(copy) => Ok(Ending::Kept { copy, failure: Some(format!("{error:#}")), not_copied: None }),
        Err(kept) => {
            Err(format!("{error:#}; the edit couldn't be kept beside the file either ({kept}) and stays at {}", edited.display()))
        }
    }
}

/// Writes `edited` to a temporary file beside `file` and publishes it under the first free markup name through the
/// journal (`undo::commit_added`). The path it was published at.
fn publish_copy(file: &Path, edited: &Path, engine: &flip::Engine) -> anyhow::Result<PathBuf> {
    let folder = file.parent().context("the file has no folder")?;
    let extension = extension_of(edited);
    let mut temp = tempfile::Builder::new().prefix(COPY_TEMP_PREFIX).suffix(&format!(".{extension}")).tempfile_in(folder)?;
    io::copy(&mut std::fs::File::open(edited)?, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    let saved = flip::undo::commit_added(file, &copy_name(file, extension), temp.into_temp_path(), &engine.store)?;
    Ok(saved.output)
}

/// `<stem> (markup).<extension>` beside `file`, the first name a kept or copied edit tries.
fn copy_name(file: &Path, extension: &str) -> PathBuf {
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    file.with_file_name(format!("{stem}{COPY_SUFFIX}.{extension}"))
}

/// The kind of file the editor wrote, by its own file's extension: a PDF's edit is a PDF, anything else a PNG.
fn extension_of(edited: &Path) -> &'static str {
    if edited.extension().is_some_and(|e| e.eq_ignore_ascii_case(PDF)) { PDF } else { PNG }
}

/// After the editor's Save: publishes the editor's PNG `edited` over `file` (`publish`; `lossless` is the edit as
/// lossless WebP, for a file that was one), or, when that fails for any reason (`file` no longer what was `opened`
/// among them), keeps the edit beside it (`keep_copy`). An error means the edit is only in `edited`, whose path it
/// names.
fn save_edit(
    file: &Path,
    opened: &SourceStamp,
    edited: &Path,
    lossless: Option<&[u8]>,
    engine: &flip::Engine,
    blacked_out: bool,
) -> Result<Ending, String> {
    // The original a Black out leaves in the undo store is the unredacted file: it is kept a day, not 30.
    let redacting;
    let engine = if blacked_out {
        redacting = flip::Engine { store: StoreOptions { retention: Retention::Redaction, ..engine.store.clone() } };
        &redacting
    } else {
        engine
    };
    let error = match publish(file, opened, edited, lossless, engine) {
        Ok(saved) => {
            let mut outcome = outcome_of(engine, file, &saved)?;
            outcome.original_kept = blacked_out && outcome.undoable;
            return Ok(Ending::Changed(outcome));
        }
        Err(error) => error,
    };
    let changed = error.downcast_ref::<SourceChanged>().is_some();
    match keep_copy(edited, file) {
        Ok(copy) => Ok(Ending::Kept { copy, failure: (!changed).then(|| format!("{error:#}")), not_copied: None }),
        Err(kept) => {
            Err(format!("{error:#}; the edit couldn't be kept beside the file either ({kept}) and stays at {}", edited.display()))
        }
    }
}

/// Encodes the editor's PNG `edited` into `file`'s own format (a copy for PNG, `lossless` as it is for a lossless
/// WebP) and publishes it over `file` through the journal, if `file` is still what was `opened`. The path the
/// journal published.
fn publish(
    file: &Path,
    opened: &SourceStamp,
    edited: &Path,
    lossless: Option<&[u8]>,
    engine: &flip::Engine,
) -> anyhow::Result<PathBuf> {
    if extension_of(edited) == PDF {
        // The PDF writer already made the whole file: it goes over the original byte for byte.
        let saved = engine.replace_with_since(file, opened, |_, output| {
            std::fs::copy(edited, output)?;
            Ok(())
        })?;
        return Ok(saved.output);
    }
    let target = flip::plan::guess_detection(file)
        .and_then(|detection| detection.source.parse::<Format>().ok())
        .ok_or_else(|| anyhow::anyhow!("the file's format isn't one Flip writes"))?;
    let saved = engine.replace_with_since(file, opened, |_, output| {
        if let Some(webp) = lossless.filter(|_| target == Format::Webp) {
            std::fs::write(output, webp)?;
            return Ok(());
        }
        if target == Format::Png {
            std::fs::copy(edited, output)?;
            return Ok(());
        }
        let plan = flip::plan::plan(edited, target, Preset::Normal)?;
        flip::images::convert(&plan, output)
    })?;
    Ok(saved.output)
}

/// Copies the editor's PNG `edited` beside `file` as `<stem> (markup).png`, or `<stem> (markup) (2).png` and on
/// when that is taken, never over an existing file. The copy's path.
fn keep_copy(edited: &Path, file: &Path) -> io::Result<PathBuf> {
    let first = copy_name(file, extension_of(edited));
    let mut source = std::fs::File::open(edited)?;
    for number in 1..=MAX_NAME_NUMBER {
        let copy = numbered_name(&first, number);
        let mut target = match OpenOptions::new().write(true).create_new(true).open(&copy) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        if let Err(error) = io::copy(&mut source, &mut target).and_then(|_| target.sync_all()) {
            drop(target);
            // A half-written copy is no use to anyone; the edit itself is still in `edited`.
            let _ = std::fs::remove_file(&copy);
            return Err(error);
        }
        return Ok(copy);
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{MAX_NAME_NUMBER} copies are already beside it")))
}

/// An empty file this job created exclusively, removed when the job is done with it unless `keep` said otherwise.
pub(crate) struct Reserved {
    path: PathBuf,
    kept: bool,
}

impl Reserved {
    /// A new `windowsill-markup-<pid>-<n>.<extension>` in the temp folder.
    fn new(extension: &str) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        Self::first_free(|| dir.join(format!("windowsill-markup-{pid}-{}.{extension}", NEXT.fetch_add(1, Ordering::Relaxed))))
    }

    /// Creates the first of `candidate`'s names that doesn't exist yet (`create_new`, so a file that appears at the
    /// same moment is never taken over).
    fn first_free(mut candidate: impl FnMut() -> PathBuf) -> io::Result<Self> {
        for _ in 0..RESERVE_TRIES {
            let path = candidate();
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self { path, kept: false }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(io::ErrorKind::AlreadyExists, "every candidate name was taken"))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Leaves the file in place when the job ends (it holds a saved edit that couldn't go anywhere else, or one for
    /// the host to take); its path.
    fn keep(mut self) -> PathBuf {
        self.kept = true;
        std::mem::take(&mut self.path)
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reservation_skips_a_name_that_exists_and_never_touches_that_file() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("photo.markup.png");
        std::fs::write(&taken, b"someone else's").unwrap();
        let mut names = [taken.clone(), dir.path().join("free.png")].into_iter();
        let reserved = Reserved::first_free(|| names.next().unwrap()).unwrap();
        assert_eq!(reserved.path(), dir.path().join("free.png"));
        assert_eq!(std::fs::metadata(reserved.path()).unwrap().len(), 0);
        let path = reserved.path().to_path_buf();
        drop(reserved);
        assert!(!path.exists());
        assert_eq!(std::fs::read(&taken).unwrap(), b"someone else's");
    }

    #[test]
    fn a_kept_edit_lands_beside_the_file_under_a_free_markup_name() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.jpg");
        std::fs::write(&file, b"the photo").unwrap();
        let edited = dir.path().join("edited.png");
        std::fs::write(&edited, b"the edit").unwrap();
        let first = keep_copy(&edited, &file).unwrap();
        assert_eq!(first, dir.path().join("photo (markup).png"));
        let second = keep_copy(&edited, &file).unwrap();
        assert_eq!(second, dir.path().join("photo (markup) (2).png"));
        assert_eq!(std::fs::read(&first).unwrap(), b"the edit");
        assert_eq!(std::fs::read(&second).unwrap(), b"the edit");
        assert_eq!(std::fs::read(&file).unwrap(), b"the photo");
        assert!(edited.exists(), "the editor's own file is the caller's to remove");
    }

    /// An engine whose undo store is in `dir`, and a PNG `photo.png` there with an edited version `edited.png`.
    fn photo_and_edit(dir: &Path) -> (flip::Engine, PathBuf, PathBuf) {
        let engine = crate::test_engine(dir.join("undo"));
        let (file, edited) = (dir.join("photo.png"), dir.join("edited.png"));
        image::RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30])).save(&file).unwrap();
        image::RgbImage::from_pixel(4, 4, image::Rgb([200, 0, 0])).save(&edited).unwrap();
        (engine, file, edited)
    }

    /// The text of the journals in the test store beside `dir`'s files.
    fn journal_text(dir: &Path) -> String {
        std::fs::read_dir(dir.join("undo"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|x| x == "json"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect()
    }

    #[test]
    fn an_edit_saves_over_an_unchanged_file_and_is_kept_beside_a_changed_one() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file, edited) = photo_and_edit(dir.path());
        let opened = flip::undo::stamp_path(&file).unwrap();
        let Ok(Ending::Changed(outcome)) = save_edit(&file, &opened, &edited, None, &engine, true) else {
            panic!("an unchanged file must take the edit");
        };
        assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(&edited).unwrap());
        assert!(outcome.original_kept, "a Black out saved over an undoable file says the original is kept");
        assert!(journal_text(dir.path()).contains(r#""retention":"redaction""#), "its original is kept a day");

        let dir = tempfile::tempdir().unwrap();
        let (engine, file, edited) = photo_and_edit(dir.path());
        let opened = flip::undo::stamp_path(&file).unwrap();
        // Someone else saves a newer version while the editor is open.
        image::RgbImage::from_pixel(8, 8, image::Rgb([0, 0, 255])).save(&file).unwrap();
        let newer = std::fs::read(&file).unwrap();
        let Ok(Ending::Kept { copy, failure: None, .. }) = save_edit(&file, &opened, &edited, None, &engine, false) else {
            panic!("a changed file must keep the edit as a copy, saying the file changed");
        };
        assert_eq!(copy, dir.path().join("photo (markup).png"));
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&edited).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), newer, "the newer version stays");
    }

    #[test]
    fn a_failed_save_keeps_the_edit_beside_the_file_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, png, edited) = photo_and_edit(dir.path());
        // A name Flip has no writer for, so publishing fails after Save.
        let file = dir.path().join("photo.unknown");
        std::fs::rename(&png, &file).unwrap();
        let before = std::fs::read(&file).unwrap();
        let opened = flip::undo::stamp_path(&file).unwrap();
        let Ok(Ending::Kept { copy, failure: Some(why), .. }) = save_edit(&file, &opened, &edited, None, &engine, false) else {
            panic!("a failed save must keep the edit as a copy and say why");
        };
        assert!(why.contains("isn't one Flip writes"), "{why}");
        assert_eq!(copy, dir.path().join("photo (markup).png"));
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&edited).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[test]
    fn a_marked_up_png_saves_over_the_file_and_undo_gives_the_original_bytes_back() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file, _) = photo_and_edit(dir.path());
        let before = std::fs::read(&file).unwrap();
        let stamp = flip::undo::stamp_path(&file).unwrap();
        // A Black out over the left half of the 4 x 4 picture.
        let mut model = Model::new(4, 4);
        model.add(markup::model::Mark {
            tool: markup::model::Tool::Blackout,
            points: vec![markup::model::Point::new(0., 0.), markup::model::Point::new(2., 4.)],
            color: 0,
            thickness: 1.,
            text: String::new(),
        });
        let Ok(Ending::Changed(outcome)) = save_marked(&file, &model, &stamp, true, &engine, None) else {
            panic!("the marked-up picture must save over the file");
        };
        assert!(outcome.original_kept);
        let saved = image::open(&file).unwrap().to_rgb8();
        assert_eq!(saved.dimensions(), (4, 4));
        assert_eq!(saved.get_pixel(0, 0).0, [0, 0, 0], "the Black out is in the file");
        assert_eq!(saved.get_pixel(3, 3).0, [10, 20, 30], "the rest is the picture's own");
        engine.undo(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before, "Undo gives the original bytes back");
    }

    /// An engine whose undo store is in `dir`, and `name` there: a 6 x 4 picture, red in its left column and gray
    /// elsewhere, so a turn shows where the left column went.
    fn wide_picture(dir: &Path, name: &str) -> (flip::Engine, PathBuf) {
        let engine = crate::test_engine(dir.join("undo"));
        let file = dir.join(name);
        image::RgbImage::from_fn(6, 4, |x, _| if x == 0 { image::Rgb([255, 0, 0]) } else { image::Rgb([128, 128, 128]) })
            .save(&file)
            .unwrap();
        (engine, file)
    }

    /// `file` decoded upright as the card shows it (its orientation tag applied), as (width, height).
    fn upright_size(file: &Path) -> (i32, i32) {
        // SAFETY: a plain COM start on the test's own thread, left for the process's end; S_FALSE is as good.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let shot = peep_viewer::decode_upright(file).and_then(|bitmap| {
            let (mut w, mut h) = (0, 0);
            // SAFETY: a plain size query on the bitmap just decoded.
            unsafe { bitmap.GetSize(&mut w, &mut h)? };
            markup::export::render(bitmap, &Model::new(w, h))
        });
        let shot = shot.unwrap();
        (shot.width, shot.height)
    }

    #[test]
    fn a_turn_alone_saves_a_jpeg_through_its_orientation_tag_and_undo_takes_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = wide_picture(dir.path(), "photo.jpg");
        let before = std::fs::read(&file).unwrap();
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let mut model = Model::new(6, 4);
        model.turn(true, markup::model::mark_bounds);
        assert_eq!(turn_alone(&model), Some(flip::rotate::Turn::Clockwise));
        let Ok(Ending::Changed(outcome)) = save_marked(&file, &model, &stamp, false, &engine, None) else {
            panic!("a turn alone must save over the file");
        };
        assert!(outcome.undoable);
        let after = std::fs::read(&file).unwrap();
        // The JPEG's picture data is untouched: only its EXIF block, with the orientation tag, is new. A re-encode
        // would have rewritten the scan, so the bytes from the start of the scan (SOS, FF DA) on stay the same.
        let scan = |bytes: &[u8]| bytes.windows(2).position(|w| w == [0xFF, 0xDA]).map(|at| bytes[at..].to_vec());
        assert_eq!(scan(&after), scan(&before), "the picture data is the original's");
        assert_eq!(upright_size(&file), (4, 6), "it reads turned");
        engine.undo(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before, "Undo gives the original bytes back");
    }

    #[test]
    fn a_turn_with_a_mark_saves_the_turned_picture_with_the_mark_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = wide_picture(dir.path(), "shot.png");
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let mut model = Model::new(6, 4);
        model.turn(true, markup::model::mark_bounds);
        // A Black out over the bottom row of the turned 4 x 6 picture.
        model.add(markup::model::Mark {
            tool: markup::model::Tool::Blackout,
            points: vec![markup::model::Point::new(0., 5.), markup::model::Point::new(4., 6.)],
            color: 0,
            thickness: 1.,
            text: String::new(),
        });
        assert_eq!(turn_alone(&model), None, "a mark makes it an edit");
        let Ok(Ending::Changed(_)) = save_marked(&file, &model, &stamp, true, &engine, None) else {
            panic!("the turned picture must save over the file");
        };
        let saved = image::open(&file).unwrap().to_rgb8();
        assert_eq!(saved.dimensions(), (4, 6));
        // Turned clockwise, the red left column is the top row.
        assert_eq!(saved.get_pixel(2, 0).0, [255, 0, 0]);
        assert_eq!(saved.get_pixel(2, 2).0, [128, 128, 128]);
        assert_eq!(saved.get_pixel(2, 5).0, [0, 0, 0], "the Black out drawn after the turn");
    }

    #[test]
    fn a_turn_alone_never_writes_over_a_file_that_changed() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = wide_picture(dir.path(), "photo.jpg");
        let stamp = flip::undo::stamp_path(&file).unwrap();
        image::RgbImage::from_pixel(8, 8, image::Rgb([0, 0, 255])).save(&file).unwrap();
        let newer = std::fs::read(&file).unwrap();
        let mut model = Model::new(6, 4);
        model.turn(false, markup::model::mark_bounds);
        // The lossless turn refuses the changed file, and the turned picture is rendered from what is there now,
        // which is no longer 6 x 4: nothing is written over the newer file either way.
        let ended = save_marked(&file, &model, &stamp, false, &engine, None);
        assert!(!matches!(ended, Ok(Ending::Changed(_))), "{:?}", ended.as_ref().err());
        assert_eq!(std::fs::read(&file).unwrap(), newer, "the newer version stays");
    }

    /// A one-page Letter PDF `paper.pdf` in `dir`, with an engine whose undo store is there too.
    fn paper(dir: &Path) -> (flip::Engine, PathBuf) {
        use lopdf::{Document, Object, Stream, dictionary};
        let engine = crate::test_engine(dir.join("undo"));
        let mut doc = Document::with_version("1.7");
        let pages = doc.new_object_id();
        let content = doc.add_object(Stream::new(dictionary! {}, Vec::new()));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        doc.objects
            .insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let file = dir.join("paper.pdf");
        doc.save(&file).unwrap();
        (engine, file)
    }

    fn pen_page() -> Vec<(u32, Model)> {
        let mut model = Model::new(612, 792);
        model.add(markup::model::Mark {
            tool: markup::model::Tool::Pen,
            points: vec![markup::model::Point::new(100., 100.), markup::model::Point::new(200., 150.)],
            color: 0xee3333,
            thickness: 4.,
            text: String::new(),
        });
        vec![(0, model)]
    }

    #[test]
    fn a_marked_up_pdf_saves_its_marks_over_the_file_and_undo_gives_the_original_bytes_back() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = paper(dir.path());
        let before = std::fs::read(&file).unwrap();
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let Ok(Ending::Changed(outcome)) = save_pdf(&file, &pen_page(), &stamp, &engine) else {
            panic!("the marked-up PDF must save over the file");
        };
        assert!(!outcome.original_kept);
        let saved = std::fs::read(&file).unwrap();
        assert!(saved.starts_with(&before), "the marks are an update appended to the original");
        let doc = lopdf::Document::load_mem(&saved).unwrap();
        let page = doc.get_pages()[&1];
        assert_eq!(doc.get_page_annotations(page).unwrap().len(), 1);
        engine.undo(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before, "Undo gives the original bytes back");
    }

    #[test]
    fn a_black_out_on_a_pdf_rewrites_the_file_with_the_page_as_a_picture_and_keeps_the_original_a_day() {
        // SAFETY: COM for this test thread, as the job's worker has it; S_FALSE when it already does.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = paper(dir.path());
        let before = std::fs::read(&file).unwrap();
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let mut pages = pen_page();
        pages[0].1.add(markup::model::Mark {
            tool: Tool::Blackout,
            points: vec![markup::model::Point::new(50., 50.), markup::model::Point::new(250., 150.)],
            color: 0,
            thickness: 4.,
            text: String::new(),
        });
        let Ok(Ending::Changed(outcome)) = save_pdf(&file, &pages, &stamp, &engine) else {
            panic!("a blacked-out PDF must save over the file");
        };
        assert!(outcome.original_kept, "the unredacted original sits in the undo store for a day");
        let saved = std::fs::read(&file).unwrap();
        assert!(!saved.starts_with(&before), "the file is rewritten, not appended to");
        let doc = lopdf::Document::load_mem(&saved).unwrap();
        let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
        assert!(!page.has(b"Annots"), "the page's marks are in its picture");
        engine.undo(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), before, "Undo gives the original bytes back");
    }

    #[test]
    fn a_pdf_changed_since_the_edit_began_keeps_the_edit_beside_it_and_a_copy_lands_beside_it_too() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = paper(dir.path());
        let stamp = flip::undo::stamp_path(&file).unwrap();
        // Someone else saves the PDF while the editor is open (a byte appended still reads as a PDF).
        let mut newer = std::fs::read(&file).unwrap();
        newer.extend_from_slice(b"\n");
        std::fs::write(&file, &newer).unwrap();
        let Ok(Ending::Kept { copy, failure: None, .. }) = save_pdf(&file, &pen_page(), &stamp, &engine) else {
            panic!("a changed PDF must keep the edit as a copy");
        };
        assert_eq!(copy, dir.path().join("paper (markup).pdf"));
        assert!(std::fs::read(&copy).unwrap().starts_with(&newer));
        assert_eq!(std::fs::read(&file).unwrap(), newer, "the newer version stays");

        let Ok(Ending::Changed(outcome)) = save_copy_pdf(&file, &pen_page(), &engine) else {
            panic!("Save as copy publishes beside the file");
        };
        assert_eq!(outcome.file(), dir.path().join("paper (markup) (2).pdf").as_path());
        assert_eq!(std::fs::read(&file).unwrap(), newer, "the original is untouched");
    }

    #[test]
    fn a_protected_pdf_fails_to_save_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file) = paper(dir.path());
        let mut doc = lopdf::Document::load(&file).unwrap();
        let encrypt = doc.add_object(lopdf::dictionary! { "Filter" => "Standard", "V" => 2, "R" => 3, "P" => -4 });
        doc.trailer.set("Encrypt", encrypt);
        doc.save(&file).unwrap();
        let before = std::fs::read(&file).unwrap();
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let error = save_pdf(&file, &pen_page(), &stamp, &engine).err().expect("a protected PDF can't be saved");
        assert_eq!(error, markup::pdf::reason::PROTECTED);
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    /// The pixel of a noisy, photo-like test picture at (x, y): enough distinct colors and soft edges that Flip's
    /// encoder, left to choose, would call it a photo and write lossy WebP (`flip::plan::is_graphics`).
    fn noise(x: u32, y: u32) -> u32 {
        let n = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
        0xFF00_0000 | (n & 0x00FF_FFFF)
    }

    #[test]
    fn a_marked_up_lossless_webp_stays_lossless_and_keeps_every_pixel_off_the_marks() {
        const SIDE: u32 = 64;
        let dir = tempfile::tempdir().unwrap();
        let engine = crate::test_engine(dir.path().join("undo"));
        let file = dir.path().join("shot.webp");
        let pixels = (0..SIDE * SIDE).map(|i| noise(i % SIDE, i / SIDE)).collect();
        let shot = Shot::new(SIDE as i32, SIDE as i32, pixels).unwrap();
        // Glimpse's own encoder, as its saver writes a screenshot.
        std::fs::write(&file, markup::output::encode_webp(&shot).unwrap()).unwrap();
        assert!(is_lossless_webp(&file), "the sample is VP8L to begin with");
        let stamp = flip::undo::stamp_path(&file).unwrap();
        let mut model = Model::new(SIDE, SIDE);
        model.add(markup::model::Mark {
            tool: markup::model::Tool::Blackout,
            points: vec![markup::model::Point::new(0., 0.), markup::model::Point::new(8., 8.)],
            color: 0,
            thickness: 1.,
            text: String::new(),
        });
        let Ok(Ending::Changed(_)) = save_marked(&file, &model, &stamp, true, &engine, None) else {
            panic!("the marked-up shot must save over the file");
        };
        assert!(is_lossless_webp(&file), "a marked-up lossless WebP is still VP8L");
        // WIC needs COM on this thread to read the file back; S_FALSE (already on) is as good.
        // SAFETY: a plain COM start on the test's own thread, left for the process's end.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let saved = peep_viewer::decode_upright(&file).and_then(|bitmap| markup::export::render(bitmap, &Model::new(SIDE, SIDE)));
        let saved = saved.unwrap();
        assert_eq!(saved.pixels[0] & 0x00FF_FFFF, 0, "the Black out is in the file");
        let (x, y) = (SIDE - 1, SIDE - 1);
        assert_eq!(saved.pixels[(y * SIDE + x) as usize], noise(x, y), "pixels off the marks are exactly the original's");
    }

    #[test]
    fn the_webp_scan_finds_the_image_chunk_after_the_extended_header() {
        let dir = tempfile::tempdir().unwrap();
        let riff = |chunks: &[(&[u8; 4], usize)]| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            for (id, size) in chunks {
                bytes.extend_from_slice(*id);
                bytes.extend_from_slice(&(*size as u32).to_le_bytes());
                bytes.resize(bytes.len() + size + size % 2, 0);
            }
            bytes
        };
        let cases: [(&str, Vec<u8>, bool); 5] = [
            ("simple-lossless", riff(&[(b"VP8L", 5)]), true),
            ("simple-lossy", riff(&[(b"VP8 ", 10)]), false),
            ("extended-lossless", riff(&[(b"VP8X", 10), (b"ICCP", 3), (b"VP8L", 4)]), true),
            ("extended-lossy-alpha", riff(&[(b"VP8X", 10), (b"ALPH", 7), (b"VP8 ", 4)]), false),
            ("not-webp", b"\x89PNG\r\n\x1a\n........".to_vec(), false),
        ];
        for (name, bytes, lossless) in cases {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(is_lossless_webp(&path), lossless, "{name}");
        }
        assert!(!is_lossless_webp(&dir.path().join("missing.webp")));
    }

    #[test]
    fn save_as_copy_publishes_beside_the_file_and_undo_takes_it_away() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file, edited) = photo_and_edit(dir.path());
        let before = std::fs::read(&file).unwrap();
        std::fs::write(dir.path().join("photo (markup).png"), b"someone else's").unwrap();
        let Ok(Ending::Changed(outcome)) = save_copy(&file, &edited, &engine) else {
            panic!("a copy must publish through the journal");
        };
        let copy = dir.path().join("photo (markup) (2).png");
        assert_eq!(outcome.file(), copy.as_path(), "a taken name is never reused");
        assert!(outcome.undoable);
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&edited).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), before, "the original is untouched");
        assert_eq!(std::fs::read(dir.path().join("photo (markup).png")).unwrap(), b"someone else's");
        let restored = engine.undo(&copy).unwrap();
        assert!(!copy.exists());
        assert_eq!(restored.file_name(), file.file_name());
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[test]
    fn a_failed_copy_leaves_the_edit_in_the_editors_file() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _, _) = photo_and_edit(dir.path());
        let edited = dir.path().join("the edit.png");
        std::fs::write(&edited, b"the edit").unwrap();
        // A file in a folder that isn't there: nothing can be published or kept beside it.
        let file = dir.path().join("gone").join("photo.png");
        assert!(save_copy(&file, &edited, &engine).is_err());
        assert_eq!(std::fs::read(&edited).unwrap(), b"the edit", "the edit stays where the error says");
    }

    #[test]
    fn a_marked_up_copy_lands_beside_the_file_with_the_marks() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, file, _) = photo_and_edit(dir.path());
        let before = std::fs::read(&file).unwrap();
        let mut model = Model::new(4, 4);
        model.add(markup::model::Mark {
            tool: markup::model::Tool::Blackout,
            points: vec![markup::model::Point::new(0., 0.), markup::model::Point::new(2., 4.)],
            color: 0,
            thickness: 1.,
            text: String::new(),
        });
        let Ok(Ending::Changed(outcome)) = save_copy_marked(&file, &model, &engine) else {
            panic!("the marked-up copy must publish beside the file");
        };
        assert_eq!(outcome.file(), dir.path().join("photo (markup).png").as_path());
        assert_eq!(image::open(outcome.file()).unwrap().to_rgb8().get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(std::fs::read(&file).unwrap(), before, "the original is untouched");
    }

    #[test]
    fn a_kept_reservation_outlives_its_job() {
        let reserved = Reserved::new(PNG).unwrap();
        let path = reserved.path().to_path_buf();
        reserved.keep();
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn two_reservations_in_one_process_never_share_a_file() {
        let (first, second) = (Reserved::new(PNG).unwrap(), Reserved::new(PDF).unwrap());
        assert_ne!(first.path(), second.path());
        assert!(first.path().exists() && second.path().exists());
    }
}
