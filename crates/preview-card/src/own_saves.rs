//! The saves a card made to its file since it opened on it, which its Undo walks back (`docs/actions.md`, Undo).
//! Flip's journal is keyed by the file a save left (its file identity), so `engine.undo(file)` takes back whatever
//! save made the file as it is now, whoever made it. Each save here keeps the identity, size, and last write of the
//! file it left; Undo first checks the file is still exactly that, so it never takes back another card's save to
//! the same file or throws away an outside write that kept the file's identity. If the file isn't, Undo refuses
//! ("Couldn't undo" and the reason) and the card forgets its saves, which no longer match the journal.

use crate::{
    jobs::{Ending, Undoable, outcome_of},
    watch::{self, Stamp},
};
use std::{fs::File, path::Path};

/// The file a save left: its identity (the key of Flip's journal record) and its stamp (size and last write).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Left {
    id: String,
    stamp: Stamp,
}

/// One save the card's Undo can take back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Save {
    pub(crate) what: Undoable,
    pub(crate) left: Left,
}

/// The file at `path` as a save left it, or None when it can't be read.
pub(crate) fn left_by(path: &Path) -> Option<Left> {
    let file = File::open(path).ok()?;
    let id = flip::undo::identity(&file).ok()?.0;
    Some(Left { id, stamp: watch::stamp_of(path)? })
}

/// Why `path` is no longer the file `left` describes, if it isn't.
fn changed_since(path: &Path, left: &Left) -> Option<&'static str> {
    match left_by(path) {
        None => Some("the file can't be read"),
        Some(now) if now.id != left.id => Some("another save replaced the file"),
        Some(now) if now.stamp != left.stamp => Some("the file changed since this card saved it"),
        Some(_) => None,
    }
}

/// Undo on the worker: takes back the save `expected` describes, only if the file is still what it left. A file
/// that isn't ends as `Ending::Stale` with the reason, and nothing on disk changes.
pub(crate) fn undo(engine: &flip::Engine, file: &Path, expected: &Left) -> Result<Ending, String> {
    // The card's player may still be letting go of the file (`start_with`), and Undo renames it.
    crate::trim_save::wait_until_renamable(file);
    if let Some(why) = changed_since(file, expected) {
        return Ok(Ending::Stale(why));
    }
    let restored = engine.undo(file).map_err(|error| format!("{error:#}"))?;
    Ok(Ending::Changed(outcome_of(engine, file, &restored)?))
}

/// What an Undo's end does to the card's saves: one the journal took back is spent; a file that is no longer what
/// the card saved ends the list, since none of it matches the journal any more; a failed Undo changed nothing, so
/// its save stays offered.
pub(crate) fn settle(saves: &mut Vec<Save>, result: &Result<Ending, String>) {
    match result {
        Ok(Ending::Changed(_)) => {
            saves.pop();
        }
        Ok(Ending::Stale(_)) => saves.clear(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flip::{Engine, rotate::Turn};

    /// A small PNG Flip can rotate, in its own folder, with an engine whose undo store sits in that folder too.
    fn picture() -> (tempfile::TempDir, std::path::PathBuf, Engine) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.png");
        image::RgbImage::from_pixel(4, 2, image::Rgb([200, 30, 30])).save(&path).unwrap();
        let engine = crate::test_engine(dir.path().join("store"));
        (dir, path, engine)
    }

    #[test]
    fn another_cards_save_to_the_same_file_is_not_taken_back() {
        let (_dir, path, engine) = picture();
        // This card rotates; another card on the same file rotates after it.
        let ours = engine.rotate(&path, Turn::Clockwise).unwrap().output;
        let left = left_by(&ours).unwrap();
        let theirs = engine.rotate(&ours, Turn::Clockwise).unwrap().output;
        let before = std::fs::read(&theirs).unwrap();
        assert_eq!(changed_since(&theirs, &left), Some("another save replaced the file"));
        // Undo refuses and leaves the other card's save in place.
        assert!(matches!(undo(&engine, &theirs, &left), Ok(Ending::Stale(_))));
        assert_eq!(std::fs::read(&theirs).unwrap(), before);
    }

    #[test]
    fn an_outside_write_that_keeps_the_identity_is_not_thrown_away() {
        let (_dir, path, engine) = picture();
        let ours = engine.rotate(&path, Turn::Clockwise).unwrap().output;
        let left = left_by(&ours).unwrap();
        assert_eq!(changed_since(&ours, &left), None);
        // Written in place: the same file, new bytes.
        let mut file = std::fs::OpenOptions::new().append(true).open(&ours).unwrap();
        std::io::Write::write_all(&mut file, b"x").unwrap();
        drop(file);
        assert_eq!(changed_since(&ours, &left), Some("the file changed since this card saved it"));
    }

    #[test]
    fn a_failed_undo_keeps_its_save_and_a_stale_one_ends_the_list() {
        let (_dir, path, engine) = picture();
        let ours = engine.rotate(&path, Turn::Clockwise).unwrap().output;
        let save = Save { what: Undoable::Rotate, left: left_by(&ours).unwrap() };
        let mut saves = vec![save.clone(), save];
        settle(&mut saves, &Err("the store is busy".to_owned()));
        assert_eq!(saves.len(), 2);
        settle(&mut saves, &Ok(Ending::Stale("another save replaced the file")));
        assert!(saves.is_empty());
    }

    #[test]
    fn the_cards_own_save_is_taken_back() {
        let (_dir, path, engine) = picture();
        let original = std::fs::read(&path).unwrap();
        let ours = engine.rotate(&path, Turn::Clockwise).unwrap().output;
        let left = left_by(&ours).unwrap();
        assert!(matches!(undo(&engine, &ours, &left), Ok(Ending::Changed(_))));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}
