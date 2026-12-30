//! The pointer while the card edits (split from `edit.rs`, as `edit_keys.rs` holds the keys): presses on the edit
//! row, its Style flyout, the discard question's answers, and the picture (the layer's gestures, the Dropper, and
//! panning), the hover that lights the row and sets the cursor, and the release that acts.

use crate::{
    card::Card,
    edit::{RATE_LOG_MIN, held, shape},
    edit_row::{self, FlyoutHit},
};
use markup::{
    Ask, ViewMap,
    model::{Point, Tool},
    tool_row::RowButton,
};
use peep_viewer::{cursor::Shape, style};
use std::time::Instant;
use windows::{
    Win32::UI::Input::KeyboardAndMouse::{VK_SHIFT, VK_SPACE},
    core::Result,
};

/// Pointer input while editing. Each returns true when the edit took the input.
impl<T> Card<T> {
    pub(crate) fn edit_pointer_down(&mut self, x: i32, y: i32) -> Result<bool> {
        if self.editing.is_none() {
            return Ok(false);
        }
        let (dx, dy) = self.dips_at(x, y);
        let row = self.row_at(self.rect.w as f32 / self.layout.scale);
        let at = Point::new(dx, dy);
        // The flyout first: a press on one of its buttons shows pressed and picks on the release over it, as the
        // inline row's buttons do (`edit_pointer_up`); one on its panel does nothing, as on File info's; and a press
        // anywhere else only closes it.
        let animate = self.animate;
        if let Some(editing) = self.editing.as_mut().filter(|e| e.flyout) {
            match editing.flyout_hit(&row, at) {
                FlyoutHit::Button(_, action) => {
                    editing.pressed = Some(RowButton::Act(action));
                    editing.focus = None;
                }
                FlyoutHit::Panel => {}
                FlyoutHit::Outside => editing.set_flyout(false, animate),
            }
            return self.redraw().map(|()| true);
        }
        self.clear_edit_notice();
        if dy < style::HEADER_H {
            return self.edit_row_down(&row, at);
        }
        let Some((cx, cy)) = self.content_point(x, y) else { return Ok(false) };
        // A resize edge reaches into the content's margin; the frame takes that press.
        if self.grab_kind_at(x, y).is_some() {
            return Ok(false);
        }
        // On a PDF the press picks the page it draws on; between pages it pans, as empty picture does with Select.
        let on_page = !self.editing_pdf() || self.pdf_focus_at(cx, cy);
        let image = if on_page { self.image_point(cx, cy) } else { None };
        if on_page && image.is_none() {
            return Ok(true);
        }
        if let Some((p, view)) = image {
            return self.edit_press(x, y, cx, cy, p, view);
        }
        self.start_edit_pan(x, y, cx, cy)
    }

    /// A press on the picture (or a PDF page) at image point `p`: the Dropper samples, Space pans, and every other
    /// tool goes to the layer (Select on empty picture pans instead).
    fn edit_press(&mut self, x: i32, y: i32, cx: f32, cy: f32, p: Point, view: ViewMap) -> Result<bool> {
        if self.editing.as_ref().is_some_and(|e| e.layer.tool() == Tool::Dropper) {
            self.pick_color(cx, cy)?;
            return Ok(true);
        }
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        if !held(VK_SPACE.0) {
            let ask = editing.layer.down(p, view, &editing.painter);
            // Select on empty picture grabs nothing, and pans instead; every other tool draws.
            editing.drawing = editing.layer.is_dragging() || editing.layer.tool() != Tool::Select;
            if editing.drawing {
                editing.gesture_start = Some(Instant::now());
                editing.gesture_frames.set(0);
                return self.follow(ask).map(|()| true);
            }
        }
        self.start_edit_pan(x, y, cx, cy)
    }

    /// Space held, Select on empty picture, or a press between a PDF's pages: pan, as a drag does while viewing.
    fn start_edit_pan(&mut self, x: i32, y: i32, cx: f32, cy: f32) -> Result<bool> {
        let size = self.content_size();
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        editing.panning = true;
        // The picture's closed hand shows while it pans, not the held tool cursor.
        peep_viewer::cursor::hold(None);
        self.pressed = Some((x, y));
        let _ = self.content.pointer_down(cx, cy, size);
        self.redraw().map(|()| true)
    }

    /// A press on the edit row at `at` (DIPs from the card's top left): an answer to the discard question, or a row
    /// button, which acts when released on it. False for the row's empty part, which moves the card.
    fn edit_row_down(&mut self, row: &markup::tool_row::CardRow, at: Point) -> Result<bool> {
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        let asking = editing.layer.discard_question().is_some();
        if asking && editing.answers.press(row.tools.0, at) {
            editing.focus = None;
            return self.redraw().map(|()| true);
        }
        // While the question is up, only the commands it leaves on the row take a press.
        match row.hit(at.x, at.y).filter(|b| !asking || edit_row::is_command(*b)) {
            Some(button) => {
                editing.pressed = Some(button);
                editing.focus = None;
                self.redraw().map(|()| true)
            }
            None => Ok(false),
        }
    }

    /// The pointer moved, or left (None). True when the edit took it.
    pub(crate) fn edit_hover(&mut self, at: Option<(i32, i32)>) -> Result<bool> {
        if self.editing.is_none() || self.grab.is_some() {
            return Ok(false);
        }
        let size = self.content_size();
        let point = at.and_then(|(x, y)| self.content_point(x, y));
        // The picture always hears the pointer: the wheel zooms around it, and a pan follows it.
        let content_moved = self.content.hover(point, size);
        let image = point.and_then(|(cx, cy)| self.image_point(cx, cy));
        let w = self.rect.w as f32 / self.layout.scale;
        let row = self.row_at(w);
        let dips = at.map(|(x, y)| self.dips_at(x, y));
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        if editing.drawing {
            if let Some((p, view)) = image {
                let ask = editing.layer.move_to(p, held(VK_SHIFT.0));
                if ask != Ask::None {
                    editing.dirty = true;
                }
                // The tool's cursor stays for the whole stroke, as it does before the press: held, since the picture
                // sets its own as it redraws for each move (`peep_viewer::cursor`).
                peep_viewer::cursor::hold(Some(shape(editing.layer.cursor(p, view, &editing.painter))));
            }
            return Ok(true);
        }
        if editing.panning {
            if content_moved {
                self.redraw()?;
            }
            return Ok(true);
        }
        // While the question is up its answers take the hover, and only the commands it leaves on the row light.
        let asking = editing.layer.discard_question().is_some();
        let on_row = dips.filter(|(_, dy)| *dy < style::HEADER_H);
        let answers_changed = editing.answers.hover(row.tools.0, on_row.filter(|_| asking).map(|(x, y)| Point::new(x, y)));
        let hover = on_row.and_then(|(dx, dy)| row.hit(dx, dy)).filter(|b| !asking || edit_row::is_command(*b));
        let on_flyout = dips.map_or(FlyoutHit::Outside, |(dx, dy)| editing.flyout_hit(&row, Point::new(dx, dy)));
        let flyout_hover = match on_flyout {
            FlyoutHit::Button(_, action) => Some(action),
            _ => None,
        };
        let changed = answers_changed || hover != editing.hover || flyout_hover != editing.flyout_hover;
        editing.hover = hover;
        editing.flyout_hover = flyout_hover;
        self.update_tip(at);
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        if on_row.is_some() || on_flyout != FlyoutHit::Outside {
            // The row's buttons take the arrow, also where the picture reaches under the row: the tool's cross there
            // showed over part of Discard and the tools (seen 2026-11-24). Held, since the picture still hears the
            // pointer and sets its own cursor as it draws. The open Style flyout's panel takes it too: the picture's
            // own cursor showed over its swatches (outlier review round 3, 2026-11-24).
            peep_viewer::cursor::hold(Some(Shape::Arrow));
        } else if let Some((p, view)) = image {
            let wants = if held(VK_SPACE.0) { Shape::Grab } else { shape(editing.layer.cursor(p, view, &editing.painter)) };
            peep_viewer::cursor::hold(Some(wants));
            if editing.layer.move_to(p, false) != Ask::None {
                editing.dirty = true;
            }
        } else if point.is_none() {
            peep_viewer::cursor::forget();
        } else {
            // Over the content but off the picture (between a PDF's pages): the content's own cursor.
            peep_viewer::cursor::hold(None);
        }
        if changed || content_moved {
            self.redraw()?;
        }
        Ok(true)
    }

    /// The press ended. Some when the edit took it.
    pub(crate) fn edit_pointer_up(&mut self, x: i32, y: i32) -> Result<bool> {
        if self.grab.is_some() {
            return Ok(false);
        }
        let point = self.content_point(x, y);
        let image = point.and_then(|(cx, cy)| self.image_point(cx, cy));
        let (dx, dy) = self.dips_at(x, y);
        let row = self.row_at(self.rect.w as f32 / self.layout.scale);
        let size = self.content_size();
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        if editing.answers.pressing() {
            let answer = editing.answers.release(row.tools.0, Point::new(dx, dy));
            // A key may have answered while the press was held; then the release has nothing left to answer.
            return match answer.filter(|_| editing.layer.discard_question().is_some()) {
                Some(discard) => {
                    let ask = editing.layer.answer_discard(discard);
                    self.follow(ask).map(|()| true)
                }
                None => self.redraw().map(|()| true),
            };
        }
        if let Some(pressed) = editing.pressed.take() {
            let on_row = dy < style::HEADER_H && row.hit(dx, dy) == Some(pressed);
            let on_flyout = matches!(editing.flyout_hit(&row, Point::new(dx, dy)),
                FlyoutHit::Button(_, action) if RowButton::Act(action) == pressed);
            if on_row || on_flyout {
                return self.press_row(pressed).map(|()| true);
            }
            return self.redraw().map(|()| true);
        }
        if std::mem::take(&mut editing.drawing) {
            // Released off the picture: the gesture ends where the pointer last was on it.
            let at = image.map_or(editing.layer.live().and_then(|m| m.points.last().copied()).unwrap_or_default(), |(p, _)| p);
            let ask = editing.layer.up(at, held(VK_SHIFT.0));
            if let Some(start) = editing.gesture_start.take()
                && start.elapsed() >= RATE_LOG_MIN
            {
                let (seconds, frames) = (start.elapsed().as_secs_f32(), editing.gesture_frames.get());
                (self.log)(&format!(
                    "markup: a {seconds:.1} s gesture drew {frames} frames ({:.0} per second)",
                    frames as f32 / seconds
                ));
            }
            return self.follow(ask).map(|()| true);
        }
        if std::mem::take(&mut editing.panning) {
            self.pressed = None;
            let (cx, cy) = point.unwrap_or_default();
            let _ = self.content.pointer_up(cx, cy, size);
            return self.redraw().map(|()| true);
        }
        Ok(true)
    }

    /// The press was lost: a gesture in progress is dropped.
    pub(crate) fn edit_cancel(&mut self) -> Result<bool> {
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        editing.layer.cancel_drag();
        editing.drawing = false;
        editing.panning = false;
        editing.pressed = None;
        editing.answers.cancel();
        self.content.cancel_pointer();
        self.finish_grab();
        self.redraw().map(|()| true)
    }
}
