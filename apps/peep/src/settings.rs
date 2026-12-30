//! Peep's options in `%APPDATA%\Peep\settings.json`, the suite's settings convention (Scout keeps its own in
//! `%APPDATA%\Scout\settings.json`). A missing or unreadable file means every default.

use std::{io, path::PathBuf};

pub fn path() -> Option<PathBuf> {
    Some(folder()?.join("settings.json"))
}

fn folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("Peep"))
}

/// The PDFs that open with their Contents pinned (`peep_viewer::pdf_pins`), beside the settings: state the app keeps
/// for itself, not an option, so it stays out of the file "Edit settings…" opens, and its rewrites, at every pin,
/// never touch the user's options.
pub fn pinned_contents_path() -> Option<PathBuf> {
    Some(folder()?.join("pinned-contents.txt"))
}

/// The settings key holding the remembered card sizes, snake_case like the rest of Peep's file.
const CARD_SIZES: &str = "card_sizes";

/// The remembered card sizes (`preview_card::sizes`); none when the file is missing or unreadable.
pub fn card_sizes() -> preview_card::sizes::CardSizes {
    path().map(|path| preview_card::sizes::read(&path, CARD_SIZES)).unwrap_or_default()
}

/// Remembers the card size for `slot` in the settings file, or forgets it (None: the user reset the size).
pub fn save_card_size(slot: preview_card::sizes::SizeSlot, size: Option<(f32, f32)>) -> io::Result<()> {
    let path = path().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "APPDATA is not set"))?;
    preview_card::sizes::save(&path, CARD_SIZES, slot, size)
}
