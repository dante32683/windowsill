//! When the saved screenshot isn't there to edit (Glimpse's own save is still writing it, or failed, or the file was
//! moved or deleted before the corner card's click), the card edits Glimpse's private PNG copy instead, and nothing
//! is written until Save. A save still writing that lands takes the stand-in's place (`Host::take_over`) unless a
//! Save of the edit came first (`untouched`).
//! The card hands each Save's PNG to the host (`Edits::Handoff`), and this writes it to the intended name, encoded
//! for its extension (lossless WebP for `.webp`), and copies it, as Glimpse's Save always has. The first Save lands
//! under the intended name or the next free one (`markup::output::save_new`, never over a file); later Saves replace
//! the file the first one wrote, and the card closes. A Save that fails keeps the card open, puts the edit on the
//! clipboard, and says both in the row. The next Save tries the folder again; the edit's PNG stays where the card left
//! it, named in the log.

use crate::app::log;
use preview_card::Card;
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
};
use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND},
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    },
    core::{Error, Result},
};

/// Names a first Save tries: the intended one, then `-2` up to `-MAX_NAMES` (`naming::file_name`, as the saver
/// numbers a taken name).
const MAX_NAMES: u32 = 100;
/// What the row says while a Save is written; it replaces the card's own word for a handed-off edit.
const SAVING: &str = "Saving";
const SAVED_AS: &str = "Saved as";

/// What the row adds when a Save failed but its picture could be copied.
const ON_CLIPBOARD: &str = "Your edit is on the clipboard.";

/// A Save's result: the file written, or why it wasn't, and when the copy failed, why.
struct Published {
    saved: std::result::Result<PathBuf, String>,
    not_copied: Option<String>,
}

impl Published {
    /// What the row says: a passing word when everything worked, else a notice that stays.
    fn words(&self) -> std::result::Result<String, String> {
        match (&self.saved, &self.not_copied) {
            (Ok(saved), None) => Ok(format!("{SAVED_AS} {}", saved.file_name().unwrap_or_default().to_string_lossy())),
            (Ok(_), Some(why)) => Err(::markup::outcome::failure("copy", why)),
            (Err(why), None) => Err(format!("{}. {ON_CLIPBOARD}", ::markup::outcome::failure("save", why))),
            (Err(why), Some(_)) => Err(::markup::outcome::failure("save", why)),
        }
    }
}

pub(super) struct StandIn {
    target: PathBuf,
    published: Option<PathBuf>,
    sender: Sender<Published>,
    results: Receiver<Published>,
    running: usize,
}

impl StandIn {
    pub(super) fn new(target: PathBuf) -> StandIn {
        let (sender, results) = channel();
        StandIn { target, published: None, sender, results, running: 0 }
    }

    /// True while a Save is still being written.
    pub(super) fn busy(&self) -> bool {
        self.running > 0
    }

    /// No Save has been written or started yet; one that failed counts as none, since it wrote nothing.
    pub(super) fn untouched(&self) -> bool {
        self.published.is_none() && self.running == 0
    }

    /// Writes the card's handed-off `png` on a worker; `wake` tells the loop when it is done.
    pub(super) fn start(&mut self, png: PathBuf, card: Option<&mut Card<()>>, wake: fn()) {
        let owner = card.map_or(0, |card| {
            card.flash(SAVING);
            card.hwnd().0 as isize
        });
        let (target, previous, sender) = (self.target.clone(), self.published.clone(), self.sender.clone());
        self.running += 1;
        std::thread::spawn(move || {
            // The receiver lives as long as the loop that waits for this result.
            let _ = sender.send(publish(&png, &target, previous.as_deref(), owner));
            wake();
        });
    }

    /// Shows each finished Save's result on the card, if it is still open.
    pub(super) fn land(&mut self, mut card: Option<&mut Card<()>>) -> Result<()> {
        while let Ok(result) = self.results.try_recv() {
            self.running -= 1;
            match &result.saved {
                Ok(saved) => {
                    log(&format!("edit: saved {}", saved.display()));
                    self.published = Some(saved.clone());
                }
                Err(why) => log(&format!("edit: couldn't save {}: {why}", self.target.display())),
            }
            let Some(card) = card.as_deref_mut() else { continue };
            // The marks stay in the editor unless all went well, so the next Save tries again.
            let words = result.words();
            card.handed_save_ended(result.saved.is_ok() || result.not_copied.is_none(), words.is_ok());
            match words {
                Ok(words) => card.flash(&words),
                Err(notice) => card.set_notice(&notice)?,
            }
        }
        Ok(())
    }
}

/// Writes the edit's `png` (`write`), removes it once that worked, and copies the picture to the clipboard with `owner`
/// as its owner, whether or not the file could be written.
fn publish(png: &Path, target: &Path, previous: Option<&Path>, owner: isize) -> Published {
    // SAFETY: COM for WIC on this worker thread; failing only means it was already initialized.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let read = std::fs::read(png)
        .map_err(|error| format!("reading the edit: {error}"))
        .and_then(|bytes| Ok((decode(png).map_err(|error| error.message())?, bytes)));
    let (shot, png_bytes) = match read {
        Ok(read) => read,
        Err(why) => return Published { not_copied: Some(why.clone()), saved: Err(why) },
    };
    let saved = write(&shot, &png_bytes, target, previous);
    match &saved {
        Ok(_) => {
            if let Err(error) = std::fs::remove_file(png) {
                log(&format!("edit: couldn't remove {}: {error}", png.display()));
            }
        }
        Err(_) => log(&format!("edit: the edit is kept as {}", png.display())),
    }
    let not_copied = ::markup::output::copy_image(HWND(owner as *mut _), &shot, &png_bytes).err().map(|error| error.message());
    Published { saved, not_copied }
}

/// Encodes the picture for `target`'s extension and writes it: over `previous`, this editor's own earlier Save, or as
/// a new file.
fn write(shot: &::markup::Shot, png: &[u8], target: &Path, previous: Option<&Path>) -> std::result::Result<PathBuf, String> {
    let bytes = ::markup::output::bytes_for_path(shot, target, png)?;
    match previous {
        Some(previous) => ::markup::output::atomic_save(previous, &bytes).map(|()| previous.to_path_buf()),
        None => ::markup::output::save_new(&names(target), &bytes),
    }
    .map_err(|error| error.message())
}

/// The PNG as a `Shot` (decoded whole, with no marks: they are already in it).
fn decode(png: &Path) -> Result<::markup::Shot> {
    let bitmap = ::markup::export::decode(png)?;
    let (mut w, mut h) = (0, 0);
    // SAFETY: a plain size query on the decoded bitmap.
    unsafe { bitmap.GetSize(&mut w, &mut h)? };
    if w == 0 || h == 0 {
        return Err(Error::new(E_FAIL, "the edit is empty"));
    }
    ::markup::export::render(bitmap, &::markup::model::Model::new(w, h))
}

/// The names a first Save tries, in order.
fn names(target: &Path) -> Vec<PathBuf> {
    let folder = target.parent().unwrap_or(Path::new(""));
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let extension = target.extension().unwrap_or_default().to_string_lossy();
    (0..MAX_NAMES).map(|n| folder.join(crate::naming::file_name(&stem, n, &extension))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_first_save_tries_the_intended_name_then_numbers_it_as_the_saver_does() {
        let names = names(Path::new(r"C:\shots\2026-11-16 19-19-56 Edge.webp"));
        assert_eq!(names.len(), MAX_NAMES as usize);
        assert_eq!(names[0], Path::new(r"C:\shots\2026-11-16 19-19-56 Edge.webp"));
        assert_eq!(names[1], Path::new(r"C:\shots\2026-11-16 19-19-56 Edge-2.webp"));
    }

    #[test]
    fn a_save_that_cannot_be_written_is_an_error_and_its_notice_stays() {
        let shot = ::markup::Shot::new(1, 1, vec![0xffff_0000]).unwrap();
        // A file where the folder should be: no account can write under it.
        let file = std::env::temp_dir().join(format!("glimpse-stand-in-{}", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        let saved = write(&shot, b"png", &file.join("shot.png"), None);
        std::fs::remove_file(&file).unwrap();
        assert!(saved.is_err());
        let copied = Published { saved, not_copied: None }.words().unwrap_err();
        assert!(copied.starts_with("Couldn't save") && copied.ends_with(ON_CLIPBOARD), "{copied}");
        let neither = Published { saved: Err("no".into()), not_copied: Some("busy".into()) };
        assert_eq!(neither.words().unwrap_err(), "Couldn't save: no");
        let done = Published { saved: Ok(r"C:\shots\a.webp".into()), not_copied: None };
        assert_eq!(done.words().unwrap(), "Saved as a.webp");
    }
}
