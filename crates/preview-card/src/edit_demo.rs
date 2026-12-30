//! The `--demo` sequence through the card's edit mode (split from `edit.rs`).

use crate::card::Card;
use markup::{model::Tool, tool_row::Preferences};
use windows::core::Result;

/// The `--demo` sequence through the card (`markup::demo`, Glimpse's `glimpse edit --demo`): each step reaches the
/// layer as the card's own input would, through the card's view of the picture, so the crop refit, the Dropper's
/// sample of what the card shows, and Save's job all run as they do for a person.
impl<T> Card<T> {
    /// The sequence for the picture being edited; None when the card isn't editing. The edit then runs on the
    /// default tool preferences and leaves the user's as they were.
    pub fn demo_steps(&mut self) -> Option<std::collections::VecDeque<markup::demo::Step>> {
        let editing = self.editing.as_mut()?;
        editing.layer.set_prefs(Preferences::default());
        editing.save_prefs = false;
        let full = editing.layer.model().full;
        Some(markup::demo::steps(full.width(), full.height()))
    }

    /// Feeds one step to the edit. The label of a check that failed, if this step was one; a step while the card
    /// isn't editing does nothing.
    pub fn demo_step(&mut self, step: markup::demo::Step) -> Result<Option<&'static str>> {
        use markup::demo::Step;
        let Some(view) = self.view_map(self.content_size()) else { return Ok(None) };
        let Some(editing) = self.editing.as_mut() else { return Ok(None) };
        let ask = match step {
            Step::Action(action) => editing.layer.action(action),
            // The Dropper samples what the card shows, as a press on the picture does (`edit_pointer_down`).
            Step::Down(p) if editing.layer.tool() == Tool::Dropper => {
                let at = view.to_view(p);
                self.pick_color(at.x, at.y)?;
                return Ok(None);
            }
            Step::Down(p) => editing.layer.down(p, view, &editing.painter),
            Step::Move(p) => editing.layer.move_to(p, false),
            Step::Up(p) => editing.layer.up(p, false),
            Step::Key(vk, ctrl, shift) => {
                self.edit_key(peep_viewer::Key { vk, ctrl, shift, repeat: false })?;
                return Ok(None);
            }
            Step::Char(ch) => editing.layer.character(ch),
            Step::Rotate(clockwise) => editing.layer.rotate(clockwise, &editing.painter),
            Step::Check(label, check) => return Ok((!check(&editing.layer)).then_some(label)),
        };
        self.follow(ask)?;
        Ok(None)
    }
}
