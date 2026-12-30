//! The `--demo` sequence (`glimpse edit --demo`): every drawing tool, text editing with its undo and redo, the
//! Dropper, Select's move and delete, a crop with its undo and redo, Rotate with its undo and redo, and the discard
//! question, with a check on the layer after each, ending in Save (of the turned picture). A host feeds the steps to its edit as if they were input (the preview card's
//! `Card::demo_step`), one per frame, so the drawing keeps up as it would with a person. Points are in image pixels.
//! It calls the layer's input methods, not the window's messages; `apps/glimpse/scripts/smoke.ps1` drives real input.

use super::layer::Layer;
use super::model::{Point, Tool};
use super::tool_row::Action;
use std::collections::VecDeque;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_DELETE, VK_END, VK_ESCAPE, VK_HOME, VK_I, VK_LEFT, VK_RETURN, VK_Y, VK_Z,
};

/// One step of the sequence, as input to the edit.
pub enum Step {
    /// A row button's action.
    Action(Action),
    /// The pointer pressed, moved, or released at an image pixel.
    Down(Point),
    Move(Point),
    Up(Point),
    /// A key with Ctrl and Shift: (virtual key, ctrl, shift).
    Key(u16, bool, bool),
    /// The row's Rotate, clockwise (true) or the other way (`Layer::rotate`).
    Rotate(bool),
    Char(char),
    /// A check on the layer, failing with its label.
    Check(&'static str, fn(&Layer) -> bool),
}

/// The sequence for a `w` by `h` pixel picture.
pub fn steps(w: f32, h: f32) -> VecDeque<Step> {
    let mut e = VecDeque::new();
    let p = |x: f32, y: f32| Point { x: x * w, y: y * h };
    e.push_back(Step::Action(Action::Tool(Tool::Crop)));
    e.push_back(Step::Down(p(0., 0.)));
    e.push_back(Step::Move(p(0.2, 0.2)));
    e.push_back(Step::Key(VK_ESCAPE.0, false, false));
    e.push_back(Step::Move(p(0.3, 0.3)));
    e.push_back(Step::Up(p(0.3, 0.3)));
    e.push_back(Step::Check("cancel crop during drag", |ed| ed.pending.is_none() && !ed.model.changed()));
    e.push_back(Step::Down(p(0., 0.)));
    e.push_back(Step::Up(p(0.2, 0.2)));
    e.push_back(Step::Down(Point::new(-1., -1.)));
    e.push_back(Step::Up(p(0.02, 0.02)));
    e.push_back(Step::Check("crop handle outside image", |ed| ed.pending.is_some_and(|r| r.left > 0. && r.top > 0.)));
    e.push_back(Step::Key(VK_ESCAPE.0, false, false));
    for (tool, a, b) in [
        (Tool::Pen, p(0.08, 0.12), p(0.3, 0.23)),
        (Tool::Highlighter, p(0.08, 0.32), p(0.42, 0.32)),
        (Tool::Arrow, p(0.48, 0.15), p(0.72, 0.3)),
        (Tool::Rect, p(0.08, 0.45), p(0.3, 0.65)),
        (Tool::Oval, p(0.4, 0.45), p(0.62, 0.65)),
        (Tool::Blackout, p(0.73, 0.48), p(0.9, 0.62)),
    ] {
        e.push_back(Step::Action(Action::Tool(tool)));
        e.push_back(Step::Down(a));
        for n in 1..=8 {
            let t = n as f32 / 8.;
            e.push_back(Step::Move(Point { x: a.x + (b.x - a.x) * t, y: a.y + (b.y - a.y) * t }));
        }
        if tool == Tool::Highlighter {
            e.push_back(Step::Move(a));
            e.push_back(Step::Move(b));
        }
        e.push_back(Step::Up(b));
    }
    e.push_back(Step::Action(Action::Tool(Tool::Text)));
    e.push_back(Step::Down(p(0.12, 0.75)));
    e.push_back(Step::Char('x'));
    e.push_back(Step::Key(VK_Z.0, true, false));
    e.push_back(Step::Check("undo active text", |ed| ed.text.is_none() && ed.model.marks.len() == 6));
    e.push_back(Step::Key(VK_Z.0, true, true));
    e.push_back(Step::Check("redo text", |ed| ed.model.marks.len() == 7));
    e.push_back(Step::Key(VK_Z.0, true, false));
    e.push_back(Step::Down(p(0.12, 0.75)));
    for c in "Glimpse markup".chars() {
        e.push_back(Step::Char(c));
    }
    e.push_back(Step::Key(VK_RETURN.0, false, true));
    e.push_back(Step::Char('x'));
    e.push_back(Step::Key(VK_BACK.0, false, false));
    e.push_back(Step::Key(VK_BACK.0, false, false));
    e.push_back(Step::Key(VK_HOME.0, false, false));
    e.push_back(Step::Char('x'));
    e.push_back(Step::Key(VK_LEFT.0, false, false));
    e.push_back(Step::Key(VK_DELETE.0, false, false));
    e.push_back(Step::Key(VK_END.0, false, false));
    e.push_back(Step::Check("text editing", |ed| {
        ed.text.as_ref().is_some_and(|t| t.edit.text == "Glimpse markup" && t.edit.cursor == t.edit.text.len())
    }));
    e.push_back(Step::Key(VK_RETURN.0, false, false));
    e.push_back(Step::Action(Action::Tool(Tool::Pen)));
    e.push_back(Step::Key(VK_I.0, false, false));
    e.push_back(Step::Down(p(0.8, 0.55)));
    e.push_back(Step::Check("dropper samples rendered blackout and returns to pen", |ed| {
        ed.tool == Tool::Pen && ed.prefs.custom == Some(0) && ed.prefs.color(Tool::Pen) == 0
    }));
    e.push_back(Step::Action(Action::Color(0)));
    e.push_back(Step::Action(Action::Tool(Tool::Select)));
    e.push_back(Step::Down(p(0.19, 0.45)));
    e.push_back(Step::Move(p(0.21, 0.47)));
    e.push_back(Step::Up(p(0.21, 0.47)));
    e.push_back(Step::Check("select and move a mark", |ed| ed.selected.is_some_and(|i| ed.model.marks[i].tool == Tool::Rect)));
    e.push_back(Step::Key(VK_DELETE.0, false, false));
    e.push_back(Step::Check("delete a mark", |ed| ed.selected.is_none() && ed.model.marks.len() == 6));
    e.push_back(Step::Key(VK_Z.0, true, false));
    e.push_back(Step::Check("undo a delete", |ed| ed.model.marks.len() == 7));
    e.push_back(Step::Action(Action::Tool(Tool::Crop)));
    e.push_back(Step::Down(p(0.04, 0.04)));
    e.push_back(Step::Move(p(0.96, 0.94)));
    e.push_back(Step::Up(p(0.96, 0.94)));
    e.push_back(Step::Key(VK_RETURN.0, false, false));
    e.push_back(Step::Key(VK_Z.0, true, false));
    e.push_back(Step::Check("undo crop", |ed| ed.model.crop == ed.model.full && ed.model.marks.len() == 7));
    e.push_back(Step::Key(VK_Y.0, true, false));
    e.push_back(Step::Check("redo crop", |ed| ed.model.crop != ed.model.full && ed.model.marks.len() == 7));
    e.push_back(Step::Rotate(true));
    e.push_back(Step::Check("rotate turns the picture with its crop and marks", |ed| {
        ed.model.turns() == 1 && ed.model.crop != ed.model.full && ed.model.marks.len() == 7
    }));
    e.push_back(Step::Key(VK_Z.0, true, false));
    e.push_back(Step::Check("undo rotate", |ed| ed.model.turns() == 0 && ed.model.crop != ed.model.full));
    e.push_back(Step::Key(VK_Y.0, true, false));
    e.push_back(Step::Check("redo rotate", |ed| ed.model.turns() == 1 && ed.model.marks.len() == 7));
    e.push_back(Step::Key(VK_ESCAPE.0, false, false));
    e.push_back(Step::Check("discard prompt", |ed| ed.discard && !ed.discard_selected));
    e.push_back(Step::Key(VK_ESCAPE.0, false, false));
    e.push_back(Step::Check("keep editing", |ed| !ed.discard));
    e.push_back(Step::Action(Action::Save));
    e
}

#[cfg(test)]
mod tests {
    use super::super::{layer::Ask, painter::Painter, tool_row::Preferences, view_map::ViewMap};
    use super::*;

    /// The sequence on a bare layer, at one view pixel per image pixel, as a host feeds it (the preview card's
    /// `Card::demo_step`): every check passes and it ends asking to save. The Dropper's press picks black, which is
    /// what the card's sample reads there (the Black out).
    #[test]
    fn every_demo_check_passes_on_a_bare_layer_and_the_run_ends_in_save() {
        const SIZE: (u32, u32) = (800, 500);
        const BLACK: u32 = 0;
        let painter = Painter::new(super::super::painter::d2d_factory().unwrap()).unwrap();
        let view = ViewMap::new((0., 0.), 1., 1.);
        let mut layer = Layer::new(SIZE.0, SIZE.1, Preferences::default());
        let mut last = Ask::None;
        for step in steps(SIZE.0 as f32, SIZE.1 as f32) {
            last = match step {
                Step::Action(action) => layer.action(action),
                Step::Down(_) if layer.tool() == Tool::Dropper => layer.pick_color(BLACK),
                Step::Down(p) => layer.down(p, view, &painter),
                Step::Move(p) => layer.move_to(p, false),
                Step::Up(p) => layer.up(p, false),
                Step::Key(vk, ctrl, shift) => layer.key(vk, ctrl, shift, &|| None),
                Step::Rotate(clockwise) => layer.rotate(clockwise, &painter),
                Step::Char(ch) => layer.character(ch),
                Step::Check(label, check) => {
                    assert!(check(&layer), "{label}");
                    Ask::None
                }
            };
        }
        assert_eq!(last, Ask::Save);
    }
}
