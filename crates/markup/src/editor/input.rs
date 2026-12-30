//! Pointer gestures, keyboard commands, and text input for the mark layer, all in image pixels. The host owns the
//! pointer capture and the tool row's keyboard focus (Tab, the arrows, Enter and Space on a focused button).

use super::layer::{Ask, Drag, HANDLE_HIT_RADIUS, Layer, MarkDrag, Text};
use super::model::{self, Mark, Point, Rect, TextEdit, Tool};
use super::painter::Painter;
use super::question;
use super::tool_row::{Action, Preferences};
use super::view_map::ViewMap;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

impl Layer {
    /// Drops the gesture in progress; a mark being dragged goes back to where it was.
    pub fn cancel_drag(&mut self) {
        self.live = None;
        self.raw.clear();
        self.drag = None;
        if let Some(d) = self.mark_drag.take() {
            self.model.marks[d.index] = d.before;
        }
    }
    /// A press at image point `p`. `view` sizes the handles' reach; `painter` measures text marks.
    pub fn down(&mut self, p: Point, view: ViewMap, painter: &Painter) -> Ask {
        if self.busy.is_some() || self.discard {
            return Ask::Redraw;
        }
        self.commit_text();
        self.stroke_scale = view.image_length(1.0);
        if self.tool == Tool::Select {
            match self.select_target(p, view, painter) {
                Some((index, handle)) => {
                    self.selected = Some(index);
                    self.mark_drag = Some(MarkDrag { index, start: p, before: self.model.marks[index].clone(), handle });
                }
                None => self.selected = None,
            }
            return Ask::Redraw;
        }
        let handle = if self.tool == Tool::Crop {
            self.pending.and_then(|r| model::crop_hit_test(r, p, view.image_length(HANDLE_HIT_RADIUS)))
        } else {
            None
        };
        if !self.model.crop.contains(p) && handle.is_none() {
            return Ask::Redraw;
        }
        self.error.clear();
        if self.tool == Tool::Dropper {
            if let Some(c) = self.sample(p) {
                self.prefs.custom = Some(c);
                self.prefs.colors[Preferences::index(self.previous)] = c;
                self.tool = self.previous;
                self.dropper = None;
            }
            return Ask::Redraw;
        }
        if self.tool == Tool::Text {
            self.text = Some(Text {
                at: p,
                edit: TextEdit::new(""),
                color: self.prefs.color(Tool::Text),
                size: self.prefs.thickness(Tool::Text) * self.stroke_scale,
            });
            return Ask::Redraw;
        }
        if self.tool == Tool::Crop {
            self.drag = Some(Drag { start: p, rect: self.pending, handle });
            if handle.is_none() {
                self.pending = Some(Rect::between(p, p));
            }
            return Ask::Redraw;
        }
        self.raw = vec![p];
        self.live = Some(Mark {
            tool: self.tool,
            points: vec![p],
            color: self.prefs.color(self.tool),
            thickness: self.prefs.thickness(self.tool) * self.stroke_scale,
            text: String::new(),
        });
        Ask::Redraw
    }
    /// The pointer moved to image point `p`; `shift` straightens a stroke or squares a shape. Asks for a frame only
    /// when something drawn moved: a gesture, or the Dropper's color sample.
    pub fn move_to(&mut self, p: Point, shift: bool) -> Ask {
        if self.busy.is_some() {
            return Ask::None;
        }
        self.pointer = p;
        if let Some(d) = &self.mark_drag {
            let delta = Point { x: p.x - d.start.x, y: p.y - d.start.y };
            self.model.marks[d.index] = model::dragged_mark(&d.before, d.handle, delta, self.model.full);
        }
        if let Some(d) = &self.drag {
            let delta = Point { x: p.x - d.start.x, y: p.y - d.start.y };
            self.pending = Some(if let (Some(r), Some(handle)) = (d.rect, d.handle) {
                model::drag_crop(r, handle, delta, self.model.crop, 1.)
            } else {
                Rect::between(d.start, p.clamp(self.model.crop))
            });
        }
        if let Some(live) = &mut self.live {
            self.raw.push(p);
            model::update_stroke_points(&mut live.points, self.tool, &self.raw, shift);
        }
        if self.is_dragging() || self.tool == Tool::Dropper { Ask::Redraw } else { Ask::None }
    }
    /// The press ended at image point `p`.
    pub fn up(&mut self, p: Point, shift: bool) -> Ask {
        if self.busy.is_some() {
            return Ask::Redraw;
        }
        let _ = self.move_to(p, shift);
        self.drag = None;
        if let Some(d) = self.mark_drag.take() {
            self.model.commit_edit(d.index, d.before);
        }
        // A click without a drag draws nothing for these tools, so it shouldn't count as an edit.
        if let Some(m) = self.live.take()
            && (matches!(m.tool, Tool::Pen | Tool::Highlighter) || m.points.first() != m.points.last())
        {
            self.model.add(m);
        }
        self.raw.clear();
        Ask::Redraw
    }
    /// A key the host didn't use for the tool row. `paste` reads the clipboard's text, for Ctrl+V in open text.
    pub fn key(&mut self, key: u16, ctrl: bool, shift: bool, paste: &dyn Fn() -> Option<String>) -> Ask {
        if self.busy.is_some() {
            return Ask::None;
        }
        let key = VIRTUAL_KEY(key);
        if self.discard {
            match question::key(key.0, self.discard_selected, self.discard_keyed) {
                question::Step::Toggle => {
                    self.discard_selected = !self.discard_selected;
                    self.discard_keyed = true;
                }
                question::Step::Answer(discard) => return self.answer_discard(discard),
                question::Step::Ignored => {}
            }
            return Ask::Redraw;
        }
        if ctrl && matches!(key, VK_Y | VK_Z) {
            return self.action(if key == VK_Y || shift { Action::Redo } else { Action::Undo });
        }
        if let Some(t) = &mut self.text {
            match key {
                VK_ESCAPE => self.text = None,
                VK_RETURN if shift => t.edit.newline(),
                VK_RETURN => self.commit_text(),
                // Ctrl works on words and Ctrl+A selects all, as in the suite's other text fields
                // (`sill::chips::ChipField`) and Windows' own text boxes.
                VK_BACK => t.edit.backspace(ctrl),
                VK_DELETE => t.edit.delete(ctrl),
                VK_LEFT => t.edit.left(ctrl),
                VK_RIGHT => t.edit.right(ctrl),
                VK_HOME => t.edit.home(),
                VK_END => t.edit.end(),
                VK_A if ctrl => t.edit.select_all(),
                VK_V if ctrl => {
                    if let Some(s) = paste() {
                        t.edit.insert(&s.replace("\r\n", "\n").replace('\r', "\n"));
                    }
                }
                // A typed letter arrives again as its character (`character`), which draws it: drawing here too
                // made every keystroke cost two frames.
                _ => return Ask::None,
            }
            return Ask::Redraw;
        }
        if ctrl {
            return Ask::None;
        }
        match key {
            VK_ESCAPE if self.selected.is_some() => {
                self.selected = None;
                return Ask::Redraw;
            }
            VK_BACK | VK_DELETE => {
                if let Some(index) = self.selected.take() {
                    self.cancel_drag();
                    self.model.remove(index);
                    return self.refresh_dropper();
                }
                return Ask::None;
            }
            VK_ESCAPE => {
                if self.pending.take().is_some() || self.live.is_some() {
                    self.cancel_drag();
                } else {
                    return self.close();
                }
            }
            VK_RETURN => {
                if let Some(r) = self.pending.take() {
                    self.cancel_drag();
                    self.model.set_crop(r);
                } else {
                    return self.finish(true);
                }
            }
            VK_V => return self.select(Tool::Select),
            VK_P => return self.select(Tool::Pen),
            VK_H => return self.select(Tool::Highlighter),
            VK_C => return self.select(Tool::Crop),
            VK_A => return self.select(Tool::Arrow),
            VK_R => return self.select(Tool::Rect),
            VK_O => return self.select(Tool::Oval),
            VK_T => return self.select(Tool::Text),
            VK_B => return self.select(Tool::Blackout),
            VK_I => return self.select(Tool::Dropper),
            _ => {}
        }
        Ask::Redraw
    }
    /// A typed character, for the open text.
    pub fn character(&mut self, c: char) -> Ask {
        if self.busy.is_some() {
            return Ask::None;
        }
        if !self.discard
            && !c.is_control()
            && let Some(t) = &mut self.text
        {
            t.edit.insert(&c.to_string());
        }
        Ask::Redraw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typing() -> Layer {
        let mut layer = Layer::new(100, 100, Preferences::default());
        layer.text = Some(Text { at: Point::default(), edit: TextEdit::new(""), color: 0, size: 18. });
        layer
    }

    #[test]
    fn a_letter_draws_once_as_its_character_not_also_as_its_key() {
        let mut layer = typing();
        let none = || None;
        assert_eq!(layer.key(VK_A.0, false, false, &none), Ask::None, "the key down changes nothing");
        assert_eq!(layer.character('a'), Ask::Redraw);
        assert_eq!(layer.key(VK_BACK.0, false, false, &none), Ask::Redraw, "editing keys still draw");
        assert_eq!(layer.key(VK_LEFT.0, false, false, &none), Ask::Redraw);
        assert_eq!(layer.text.as_ref().map(|t| t.edit.text.as_str()), Some(""));
    }

    #[test]
    fn a_new_mark_is_as_thick_on_screen_at_any_zoom() {
        use crate::editor::painter::{Painter, d2d_factory};
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let preset = Preferences::default().thickness(Tool::Pen);
        // A big photo at fit: one DIP spans four image pixels, so the stroke is four times the preset in the image.
        let mut layer = Layer::new(4000, 3000, Preferences::default());
        let _ = layer.down(Point::new(100., 100.), ViewMap::new((0., 0.), 0.25, 1.), &painter);
        assert_eq!(layer.live.as_ref().map(|m| m.thickness), Some(preset * 4.));
        // Zoomed in to 2x: half the preset in the image, the same on screen.
        let mut layer = Layer::new(400, 300, Preferences::default());
        let _ = layer.down(Point::new(10., 10.), ViewMap::new((0., 0.), 2., 1.), &painter);
        assert_eq!(layer.live.as_ref().map(|m| m.thickness), Some(preset / 2.));
        // A text mark's size follows the same scale.
        let mut layer = Layer::new(4000, 3000, Preferences::default());
        let _ = layer.action(crate::editor::tool_row::Action::Tool(Tool::Text));
        let _ = layer.down(Point::new(100., 100.), ViewMap::new((0., 0.), 0.25, 1.), &painter);
        assert_eq!(layer.text.as_ref().map(|t| t.size), Some(Preferences::default().thickness(Tool::Text) * 4.));
    }
}
