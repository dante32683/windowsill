//! Ctrl+C on a card: what it copies and when. While the card edits, Ctrl+C copies the picture with its marks drawn
//! in (Copy, `docs/canvas.md` section 3), with the open text too, which goes into the marks first. A copy asked for
//! while a Save or another job runs waits for it and runs once it ends, instead of being dropped, so Ctrl+S then
//! Ctrl+C copies the saved picture. Outside an edit a kept card asks its host (`DeckHost::copy`): Glimpse copies the
//! picture as an image, Peep the file, as its present card's Ctrl+C does.

use crate::{card::Card, jobs::Job};
use markup::{model::Model, tool_row::Action};
use peep_viewer::Key;
use std::path::Path;
use windows::{Win32::UI::Input::KeyboardAndMouse::VK_C, Win32::UI::Input::KeyboardAndMouse::VK_S, core::Result};

/// The row action a key is a shortcut for while editing: Ctrl+C copies and Ctrl+S saves, also with text open (it is
/// committed first). Not in the middle of a stroke or a drag, where the press still owns the marks.
pub(crate) fn edit_shortcut(key: Key, dragging: bool) -> Option<Action> {
    if !key.ctrl || dragging {
        return None;
    }
    match key.vk {
        vk if vk == VK_C.0 => Some(Action::Copy),
        vk if vk == VK_S.0 => Some(Action::Save),
        _ => None,
    }
}

/// A host's copy of the card's file (`Card::copy_with`): runs on a worker with the file and the card's window.
type HostCopy = Box<dyn FnOnce(&Path, isize) -> std::result::Result<(), String> + Send>;

/// A Ctrl+C asked for while a job runs, done once it ends (`Card::copy_after_job`).
pub(crate) enum LaterCopy {
    /// The picture, as `copy_picture` copies it (with the marks while editing).
    Picture,
    /// The file, the host's way (`copy_with`).
    Host(HostCopy),
}

impl<T> Card<T> {
    /// Ctrl+C on the card: the picture on the clipboard as an image, rendered on a worker from the file (with the
    /// marks while editing), and "Copied" passes under the name. A copy while a job runs waits for it. False when the
    /// card shows no single still picture, so there is nothing to copy as an image.
    pub fn copy_picture(&mut self) -> Result<bool> {
        if self.editing.is_some() {
            self.copy_edit_soon()?;
            return Ok(true);
        }
        let placements = self.content.placements(self.content_size());
        let [placement] = placements.as_slice() else { return Ok(false) };
        if self.subject.file.is_none() {
            return Ok(false);
        }
        let (w, h) = placement.pixels;
        if self.work.is_some() {
            self.copy_after_job = Some(LaterCopy::Picture);
            return Ok(true);
        }
        let blank = Model::new(w, h);
        self.start_with(Job::MarkupClipboard, move |file, _, window, _| crate::markup_save::copy_marked(file, &blank, window))?;
        Ok(true)
    }

    /// Ctrl+C the host's way on the card's file (Peep copies the file itself): `copy` runs on a worker with the file
    /// and the card's window (the clipboard's owner), and "Copied" passes under the name, or the row says why not.
    /// A copy while a job runs waits for it, like `copy_picture`'s. False when the card has no file.
    pub fn copy_with(
        &mut self,
        copy: impl FnOnce(&Path, isize) -> std::result::Result<(), String> + Send + 'static,
    ) -> Result<bool> {
        if self.subject.file.is_none() {
            return Ok(false);
        }
        if self.work.is_some() {
            self.copy_after_job = Some(LaterCopy::Host(Box::new(copy)));
            return Ok(true);
        }
        self.start_with(Job::MarkupClipboard, move |file, _, window, _| copy(file, window).map(|()| crate::jobs::Ending::Done))?;
        Ok(true)
    }

    /// The edit's Copy, now, or once the job under way ends (a Save the copy then follows, or another Copy).
    pub(crate) fn copy_edit_soon(&mut self) -> Result<()> {
        if self.work.is_some() {
            self.copy_after_job = Some(LaterCopy::Picture);
            return Ok(());
        }
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let ask = editing.layer.action(Action::Copy);
        self.follow(ask)
    }

    /// A job ended: the copy asked for meanwhile runs now, on the picture as the job left it (the edit still under
    /// way, or the saved file once a Save ended it).
    pub(crate) fn copy_after_job(&mut self) -> Result<()> {
        if self.work.is_some() {
            return Ok(());
        }
        match self.copy_after_job.take() {
            None => Ok(()),
            Some(LaterCopy::Picture) => self.copy_picture().map(|_| ()),
            Some(LaterCopy::Host(copy)) => self.copy_with(copy).map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(vk: u16, ctrl: bool) -> Key {
        Key { vk, ctrl, shift: false, repeat: false }
    }

    #[test]
    fn ctrl_c_copies_and_ctrl_s_saves_while_editing_even_with_text_open() {
        assert_eq!(edit_shortcut(key(VK_C.0, true), false), Some(Action::Copy));
        assert_eq!(edit_shortcut(key(VK_S.0, true), false), Some(Action::Save));
        assert_eq!(edit_shortcut(key(VK_C.0, false), false), None, "plain C picks Crop, the layer's key");
        assert_eq!(edit_shortcut(key(VK_C.0, true), true), None, "not in the middle of a stroke");
    }
}
