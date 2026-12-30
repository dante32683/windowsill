//! The mark layer: everything the editor knows that isn't a window. Its marks, crop, and undo history (`Model`),
//! the tool and its remembered styles, the gesture in progress, the selection, the open text, and the discard
//! question. It owns no window and no device: input arrives as calls in image pixels (`input.rs`), and anything only
//! the host can do comes back as an `Ask`.

use super::model::{self, CropHandle, Mark, MarkHandle, Model, Point, Rect, TextEdit, Tool};
use super::painter::Painter;
use super::tool_row::{Action, Preferences};
use super::view_map::ViewMap;
use crate::Shot;
use std::borrow::Cow;
use windows::core::Error;

/// How far from a handle, in DIPs, a press still grabs it.
pub(crate) const HANDLE_HIT_RADIUS: f32 = 7.0;

/// What the host should do after a call into the layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Ask {
    /// Nothing changed on screen.
    None,
    /// Draw a new frame.
    Redraw,
    /// The Dropper needs a picture of the image with its marks: call `Layer::set_sample`, then draw.
    Sample,
    /// Save the marked-up image (`Layer::model`). The open text and a pending crop are already committed.
    Save,
    /// Copy the marked-up image, as Save does but without writing a file.
    Copy,
    /// Save the marked-up image as a new file beside the original (`Layer::save_copy`), which stays untouched.
    SaveCopy,
    /// Close: there was nothing to lose, or the user confirmed discarding it.
    Close,
}

/// A Save or Copy the host is running; input is ignored until it calls `Layer::done`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    Saving,
    Copying,
}

/// The pointer shape the layer wants at a point; the host maps it to its own cursors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Arrow,
    Cross,
    Move,
    /// Resizing from a top-left or bottom-right corner.
    SizeNwse,
    /// Resizing from a top-right or bottom-left corner.
    SizeNesw,
    SizeNs,
    SizeWe,
}

/// Text being typed, before it becomes a mark.
pub(crate) struct Text {
    pub(crate) at: Point,
    pub(crate) edit: TextEdit,
    pub(crate) color: u32,
    pub(crate) size: f32,
}
/// A Select-tool drag of mark `index`, which looked like `before` when it began.
pub(crate) struct MarkDrag {
    pub(crate) index: usize,
    pub(crate) start: Point,
    pub(crate) before: Mark,
    pub(crate) handle: MarkHandle,
}
/// A Crop-tool drag: a new rectangle from `start`, or `rect`'s `handle` moved.
pub(crate) struct Drag {
    pub(crate) start: Point,
    pub(crate) rect: Option<Rect>,
    pub(crate) handle: Option<CropHandle>,
}

pub struct Layer {
    pub(crate) model: Model,
    pub(crate) tool: Tool,
    /// The drawing tool to return to after the Dropper or Select, whose color and weight the row shows meanwhile.
    pub(crate) previous: Tool,
    pub(crate) prefs: Preferences,
    pub(crate) live: Option<Mark>,
    /// Every pointer sample of the stroke in progress, before Shift straightens it.
    pub(crate) raw: Vec<Point>,
    pub(crate) drag: Option<Drag>,
    pub(crate) selected: Option<usize>,
    pub(crate) mark_drag: Option<MarkDrag>,
    pub(crate) pending: Option<Rect>,
    pub(crate) text: Option<Text>,
    /// The last failure, worded for the user; empty when there is none.
    pub(crate) error: String,
    /// The "Discard your changes?" question is up, and whether Discard (rather than Keep editing) is selected.
    pub(crate) discard: bool,
    pub(crate) discard_selected: bool,
    /// The keyboard has moved between the answers (Tab or an arrow) since the question came up, so the selected one
    /// shows the focus ring (`discard_keyed`).
    pub(crate) discard_keyed: bool,
    /// The picture the Dropper samples, from the crop's top left, while the Dropper is the tool.
    pub(crate) dropper: Option<Shot>,
    /// The tool to go back to if the Dropper's first picture can't be made.
    sample_from: Option<Tool>,
    /// The last pointer position, for the Dropper's color sample.
    pub(crate) pointer: Point,
    pub(crate) busy: Option<Busy>,
    /// `revision` as it was when the running Save or Copy began (the picture it sends).
    sending: Option<u64>,
    /// `revision` of the last picture a Save or Copy delivered; `unsaved` is false while the marks are still that.
    delivered: Option<u64>,
    /// The other pages and the undo order across them, for a document marked up page by page (`pages.rs`).
    pub(crate) pages: Option<super::pages::Pages>,
    /// Image pixels per DIP at the last press (`ViewMap::image_length(1.0)`). A new mark's weight and a text mark's
    /// size are the row's DIPs at the zoom it is drawn at, so a Thick pen on a 20 MP photo shown at fit is as thick on
    /// screen as on a screenshot (it was 8 image pixels, about one screen pixel on such a photo).
    pub(crate) stroke_scale: f32,
}

impl Layer {
    /// A layer over a `width` by `height` image with no marks, the Pen selected, and `prefs`' styles.
    pub fn new(width: u32, height: u32, prefs: Preferences) -> Self {
        Self {
            model: Model::new(width, height),
            tool: Tool::Pen,
            previous: Tool::Pen,
            prefs,
            live: None,
            raw: Vec::new(),
            drag: None,
            selected: None,
            mark_drag: None,
            pending: None,
            text: None,
            error: String::new(),
            discard: false,
            discard_selected: false,
            discard_keyed: false,
            dropper: None,
            sample_from: None,
            pointer: Point::default(),
            busy: None,
            pages: None,
            sending: None,
            delivered: None,
            stroke_scale: 1.0,
        }
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Replaces the tool preferences (the `--demo` run starts from the defaults, so it neither reads nor changes the
    /// user's).
    pub fn set_prefs(&mut self, prefs: Preferences) {
        self.prefs = prefs;
    }

    pub fn prefs(&self) -> &Preferences {
        &self.prefs
    }

    /// The failure to show, if any.
    pub fn error(&self) -> &str {
        &self.error
    }

    /// Clears the failure shown, as the next press does.
    pub fn clear_error(&mut self) {
        self.error.clear();
    }

    /// The tool in use.
    pub fn tool(&self) -> Tool {
        self.tool
    }

    /// The tool whose color and weight the row shows: the drawing tool to return to while Select or the Dropper
    /// is in use.
    pub fn styled_tool(&self) -> Tool {
        self.styled()
    }

    /// Whether the discard question is up, and whether Discard (rather than Keep editing) is selected.
    pub fn discard_question(&self) -> Option<bool> {
        self.discard.then_some(self.discard_selected)
    }

    /// Whether the selected answer shows the focus ring: only once the keyboard has moved between the answers. Until
    /// then the default answer's accent fill alone marks it, as in a WinUI or AppKit dialog, where the focus ring
    /// is a keyboard-navigation cue (seen 2026-11-24: a ring from the start read as too explicit).
    pub fn discard_keyed(&self) -> bool {
        self.discard && self.discard_keyed
    }

    /// A Save or Copy is running (`start`), during which input is ignored.
    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// Whether any mark is a Black out: its save keeps the unredacted original for a day only.
    pub fn blacks_out(&self) -> bool {
        self.page_models().iter().any(|(_, model)| model.marks.iter().any(|mark| mark.tool == Tool::Blackout))
    }

    /// The Dropper picked `color` (0xRRGGBB) from what the host shows: the drawing tool comes back with that
    /// color, which also becomes the custom swatch. For a host that samples its own picture instead of handing the
    /// layer one (`set_sample`).
    pub fn pick_color(&mut self, color: u32) -> Ask {
        if self.tool != Tool::Dropper {
            return Ask::None;
        }
        self.prefs.custom = Some(color);
        self.prefs.colors[Preferences::index(self.previous)] = color;
        self.tool = self.previous;
        self.sample_from = None;
        self.dropper = None;
        Ask::Redraw
    }

    /// The mark being drawn, or the open text as a mark, for `Painter::draw_marks`.
    pub fn live(&self) -> Option<Cow<'_, Mark>> {
        if let Some(live) = &self.live {
            return Some(Cow::Borrowed(live));
        }
        let t = self.text.as_ref()?;
        Some(Cow::Owned(Mark {
            tool: Tool::Text,
            points: vec![t.at],
            color: t.color,
            thickness: t.size,
            text: t.edit.text.clone(),
        }))
    }

    /// A press is being dragged: a stroke, a crop, or a mark.
    pub fn is_dragging(&self) -> bool {
        self.live.is_some() || self.drag.is_some() || self.mark_drag.is_some()
    }

    pub(crate) fn commit_text(&mut self) {
        if let Some(t) = self.text.take()
            && !t.edit.text.is_empty()
        {
            self.model.add(Mark { tool: Tool::Text, points: vec![t.at], color: t.color, thickness: t.size, text: t.edit.text });
        }
    }

    pub(crate) fn select(&mut self, tool: Tool) -> Ask {
        // A document of pages has no Crop (a PDF crop only hides content), and a form has no Black out
        // (`crates/preview-card/docs/canvas.md`, sections 13.3 and 13.4).
        if let Some(pages) = &self.pages
            && (tool == Tool::Crop || (tool == Tool::Blackout && pages.no_black_out))
        {
            return Ask::None;
        }
        self.commit_text();
        self.cancel_drag();
        self.selected = None;
        if tool != Tool::Crop {
            self.pending = None;
        }
        if matches!(tool, Tool::Dropper | Tool::Select) && !matches!(self.tool, Tool::Dropper | Tool::Select) {
            self.previous = self.tool;
        }
        self.dropper = None;
        if tool == Tool::Dropper {
            self.sample_from = Some(self.tool);
            self.tool = tool;
            return Ask::Sample;
        }
        self.tool = tool;
        Ask::Redraw
    }

    /// Takes the picture `Ask::Sample` asked for. When it couldn't be made, the failure is shown and, if the
    /// Dropper was only just chosen, the previous tool comes back.
    pub fn set_sample(&mut self, picture: windows::core::Result<Shot>) {
        let chosen_from = self.sample_from.take();
        match picture {
            Ok(shot) => self.dropper = Some(shot),
            Err(e) => {
                self.dropper = None;
                if let Some(tool) = chosen_from {
                    self.tool = tool;
                }
                self.report_error("sample image", &e);
            }
        }
    }

    /// The Dropper samples the image with its marks, so a change to them needs a new picture.
    pub(crate) fn refresh_dropper(&self) -> Ask {
        if self.tool == Tool::Dropper { Ask::Sample } else { Ask::Redraw }
    }

    /// The tool whose color and thickness the row shows and changes.
    pub(crate) fn styled(&self) -> Tool {
        if matches!(self.tool, Tool::Dropper | Tool::Select) { self.previous } else { self.tool }
    }

    pub(crate) fn mark_box(&self, index: usize, painter: &Painter) -> Rect {
        let mark = &self.model.marks[index];
        if mark.tool == Tool::Text {
            painter.text_bounds(mark).unwrap_or_else(|_| model::mark_bounds(mark))
        } else {
            model::mark_bounds(mark)
        }
    }

    /// What a press at `p` would grab with the Select tool: the selected mark's handles first, then the topmost mark.
    pub(crate) fn select_target(&self, p: Point, view: ViewMap, painter: &Painter) -> Option<(usize, MarkHandle)> {
        let tolerance = view.image_length(HANDLE_HIT_RADIUS);
        let selected = self.selected.map(|i| (i, self.mark_box(i, painter)));
        if let Some((i, bounds)) = selected
            && let Some(handle) = model::mark_handle_at(&self.model.marks[i], bounds, p, tolerance)
        {
            return Some((i, handle));
        }
        let moving = MarkHandle::Box(CropHandle::Move);
        (0..self.model.marks.len())
            .rev()
            .find(|&i| model::mark_hit(&self.model.marks[i], self.mark_box(i, painter), p, tolerance))
            .map(|i| (i, moving))
            .or_else(|| selected.filter(|(_, b)| model::inflate(*b, tolerance).contains(p)).map(|(i, _)| (i, moving)))
    }

    /// The pointer shape over image point `p`.
    pub fn cursor(&self, p: Point, view: ViewMap, painter: &Painter) -> Cursor {
        if self.discard {
            return Cursor::Arrow;
        }
        if self.tool == Tool::Select {
            let target =
                self.mark_drag.as_ref().map(|d| d.handle).or_else(|| self.select_target(p, view, painter).map(|(_, h)| h));
            return match target {
                Some(MarkHandle::Box(handle)) => handle_cursor(handle),
                // Arrow endpoints move freely in two dimensions.
                Some(MarkHandle::Start | MarkHandle::End) => Cursor::Move,
                None => Cursor::Arrow,
            };
        }
        if self.tool == Tool::Crop {
            let handle = self
                .drag
                .as_ref()
                .and_then(|d| d.handle)
                .or_else(|| self.pending.and_then(|r| model::crop_hit_test(r, p, view.image_length(HANDLE_HIT_RADIUS))));
            if let Some(handle) = handle {
                return handle_cursor(handle);
            }
        }
        Cursor::Cross
    }

    /// The color under image point `p` in the Dropper's picture.
    pub(crate) fn sample(&self, p: Point) -> Option<u32> {
        let shot = self.dropper.as_ref()?;
        if !self.model.crop.contains(p) {
            return None;
        }
        let x = (p.x - self.model.crop.left) as usize;
        let y = (p.y - self.model.crop.top) as usize;
        if x >= shot.width as usize || y >= shot.height as usize {
            return None;
        }
        shot.pixels.get(y * shot.width as usize + x).map(|p| p & 0xffffff)
    }

    /// A press on a row button (or its key).
    pub fn action(&mut self, a: Action) -> Ask {
        if self.discard || self.busy.is_some() {
            return Ask::None;
        }
        self.error.clear();
        match a {
            Action::Tool(t) => return self.select(t),
            Action::Color(n) => {
                if self.tool != Tool::Blackout
                    && let Some(c) = self.prefs.swatch(n)
                {
                    let t = self.styled();
                    self.prefs.colors[Preferences::index(t)] = c;
                    if let Some(text) = &mut self.text {
                        text.color = c;
                    }
                }
            }
            Action::Thickness(n) => {
                let t = self.styled();
                self.prefs.sizes[Preferences::index(t)] = n;
                let size = self.prefs.thickness(Tool::Text) * self.stroke_scale;
                if let Some(text) = &mut self.text {
                    text.size = size;
                }
            }
            Action::Undo | Action::Redo => {
                self.commit_text();
                self.cancel_drag();
                self.pending = None;
                self.selected = None;
                self.step_history(a == Action::Undo);
                return self.refresh_dropper();
            }
            Action::Copy => return self.finish(false),
            Action::Save => return self.finish(true),
        }
        Ask::Redraw
    }

    /// Rotate (the row's button): the picture turns a quarter turn, clockwise or the other way, with every mark, the
    /// crop, and a pending crop, as one step Undo takes back (`Model::turn`). The open text is committed first, so it
    /// turns too, and the selection and a drag in progress end. Not on a document of pages, where turning a page is
    /// another feature (`crates/preview-card/docs/canvas.md`, section 14).
    pub fn rotate(&mut self, clockwise: bool, painter: &Painter) -> Ask {
        if self.discard || self.busy.is_some() || self.pages.is_some() {
            return Ask::None;
        }
        self.error.clear();
        self.commit_text();
        self.cancel_drag();
        self.selected = None;
        let full = self.model.full;
        self.pending = self.pending.map(|r| model::turn_rect(r, full, clockwise));
        self.model.turn(clockwise, |mark| painter.text_bounds(mark).unwrap_or_else(|_| model::mark_bounds(mark)));
        self.refresh_dropper()
    }

    /// The user asked to close (Esc, the window's close button): close at once when there is nothing to lose,
    /// else ask whether to discard.
    pub fn close(&mut self) -> Ask {
        if self.busy.is_some() {
            return Ask::None;
        }
        self.cancel_drag();
        if self.unsaved() {
            self.discard = true;
            self.discard_selected = false;
            self.discard_keyed = false;
            Ask::Redraw
        } else {
            Ask::Close
        }
    }

    /// The answer to the discard question: Discard closes, Keep editing takes the question down.
    pub fn answer_discard(&mut self, discard: bool) -> Ask {
        if discard {
            return Ask::Close;
        }
        self.discard = false;
        Ask::Redraw
    }

    /// Commits the open text and a pending crop, then asks the host to save or copy.
    pub(crate) fn finish(&mut self, save: bool) -> Ask {
        if self.busy.is_some() {
            return Ask::None;
        }
        self.commit();
        if save { Ask::Save } else { Ask::Copy }
    }

    /// Save as copy (the card's Save arrow): as Save, but the host writes a new file beside the original.
    pub fn save_copy(&mut self) -> Ask {
        if self.discard || self.busy.is_some() {
            return Ask::None;
        }
        self.error.clear();
        self.commit();
        Ask::SaveCopy
    }

    /// Whether closing now would lose anything: a mark, a crop (applied or pending), a turn, or typed text that no
    /// Save or Copy has delivered. A delivered picture counts as kept until the marks change again (a new mark, typed
    /// text, a crop, a turn, Undo, or Redo), as ShareX clears "modified" on a copy (its issue 6377).
    pub fn unsaved(&self) -> bool {
        if self.pending.is_some() || self.text.as_ref().is_some_and(|t| !t.edit.text.is_empty()) {
            return true;
        }
        self.changed() && self.delivered != Some(self.revision())
    }

    /// Every change to any page's marks or crop so far. Switching pages moves models around but loses none.
    fn revision(&self) -> u64 {
        let others = self.pages.as_ref().map_or(0, |p| p.revisions());
        self.model.revision() + others
    }

    /// Ends a drag and commits the open text and a pending crop, so `model` holds everything on screen: what a host
    /// saves without being asked (a card forced closed mid-edit).
    pub fn commit(&mut self) {
        self.commit_text();
        self.cancel_drag();
        if let Some(r) = self.pending.take() {
            self.model.set_crop(r);
        }
    }

    /// The host started the Save or Copy it was asked for.
    pub fn start(&mut self, work: Busy) {
        self.busy = Some(work);
        self.sending = Some(self.revision());
    }

    /// The host's Save or Copy ended (a failure goes to `report_error`).
    pub fn done(&mut self) {
        self.busy = None;
        self.sending = None;
    }

    /// The Save or Copy the host started delivered its picture (the clipboard has it, or the file was written):
    /// closing needs no question until the marks change. Call it before `done`.
    pub fn delivered(&mut self) {
        self.delivered = self.sending;
    }

    /// Shows a failure of `action` ("save", "sample image") and logs it.
    pub fn report_error(&mut self, action: &str, error: &Error) {
        crate::log(&format!("markup {action}: {error}"));
        self.error = crate::outcome::failure(action, &error.to_string());
    }
}

fn handle_cursor(handle: CropHandle) -> Cursor {
    match handle {
        CropHandle::TopLeft | CropHandle::BottomRight => Cursor::SizeNwse,
        CropHandle::TopRight | CropHandle::BottomLeft => Cursor::SizeNesw,
        CropHandle::Top | CropHandle::Bottom => Cursor::SizeNs,
        CropHandle::Left | CropHandle::Right => Cursor::SizeWe,
        CropHandle::Move => Cursor::Move,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::painter::d2d_factory;

    fn stroke(layer: &mut Layer, painter: &Painter) {
        let view = ViewMap::new((0., 0.), 1., 1.);
        let _ = layer.down(Point::new(10., 10.), view, painter);
        let _ = layer.move_to(Point::new(30., 30.), false);
        let _ = layer.up(Point::new(30., 30.), false);
    }

    /// A Copy the host ran to its end, as `Card::edit_job_done` reports it.
    fn copied(layer: &mut Layer, delivered: bool) {
        assert_eq!(layer.action(Action::Copy), Ask::Copy);
        layer.start(Busy::Copying);
        if delivered {
            layer.delivered();
        }
        layer.done();
    }

    fn marked() -> (Layer, Painter) {
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::new(100, 100, Preferences::default());
        stroke(&mut layer, &painter);
        (layer, painter)
    }

    #[test]
    fn closing_after_a_copy_asks_nothing() {
        let (mut layer, _) = marked();
        assert!(layer.unsaved());
        copied(&mut layer, true);
        assert!(!layer.unsaved());
        assert_eq!(layer.close(), Ask::Close);
    }

    #[test]
    fn a_mark_after_a_copy_makes_closing_ask_again() {
        let (mut layer, painter) = marked();
        copied(&mut layer, true);
        stroke(&mut layer, &painter);
        assert!(layer.unsaved());
        assert_eq!(layer.close(), Ask::Redraw);
        assert_eq!(layer.discard_question(), Some(false));
    }

    #[test]
    fn the_question_rings_its_answer_only_after_the_keyboard_moves() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_TAB};
        let (mut layer, _) = marked();
        assert_eq!(layer.close(), Ask::Redraw);
        assert!(!layer.discard_keyed(), "Keep editing's fill alone marks the default");
        let _ = layer.key(VK_TAB.0, false, false, &|| None);
        assert_eq!(layer.discard_question(), Some(true));
        assert!(layer.discard_keyed());
        let _ = layer.key(VK_ESCAPE.0, false, false, &|| None);
        assert_eq!(layer.close(), Ask::Redraw);
        assert!(!layer.discard_keyed(), "a new question starts without the ring");
    }

    #[test]
    fn space_gives_the_ringed_answer_and_nothing_before_the_ring() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_SPACE, VK_TAB};
        let (mut layer, _) = marked();
        assert_eq!(layer.close(), Ask::Redraw);
        assert_eq!(layer.key(VK_SPACE.0, false, false, &|| None), Ask::Redraw);
        assert_eq!(layer.discard_question(), Some(false), "Space before Tab leaves the question up");
        let _ = layer.key(VK_TAB.0, false, false, &|| None);
        assert_eq!(layer.key(VK_SPACE.0, false, false, &|| None), Ask::Close, "Space on the ringed Discard discards");
    }

    #[test]
    fn undo_and_redo_after_a_copy_count_as_changes() {
        let (mut layer, painter) = marked();
        stroke(&mut layer, &painter);
        copied(&mut layer, true);
        let _ = layer.action(Action::Undo);
        assert!(layer.unsaved(), "the picture on the clipboard is no longer the one shown");
        let _ = layer.action(Action::Redo);
        assert!(layer.unsaved(), "Redo is a change too");
    }

    #[test]
    fn typed_text_after_a_copy_makes_closing_ask_again() {
        let (mut layer, painter) = marked();
        copied(&mut layer, true);
        let _ = layer.action(Action::Tool(Tool::Text));
        let _ = layer.down(Point::new(50., 50.), ViewMap::new((0., 0.), 1., 1.), &painter);
        let _ = layer.character('x');
        assert!(layer.unsaved());
    }

    #[test]
    fn a_failed_copy_delivers_nothing() {
        let (mut layer, _) = marked();
        copied(&mut layer, false);
        assert!(layer.unsaved());
        assert_eq!(layer.close(), Ask::Redraw);
    }

    #[test]
    fn a_delivered_picture_with_no_marks_left_is_not_unsaved() {
        let (mut layer, _) = marked();
        copied(&mut layer, true);
        let _ = layer.action(Action::Undo);
        assert!(!layer.unsaved(), "nothing is marked");
    }

    #[test]
    fn a_turn_after_a_copy_makes_closing_ask_and_one_alone_is_unsaved() {
        let (mut layer, painter) = marked();
        copied(&mut layer, true);
        assert_eq!(layer.rotate(true, &painter), Ask::Redraw);
        assert!(layer.unsaved(), "a turn is a change");
        let mut plain = Layer::new(100, 60, Preferences::default());
        let _ = plain.rotate(false, &painter);
        assert!(plain.unsaved(), "a turn with no marks is still a change");
        assert_eq!(plain.model().full, Rect::new(0., 0., 60., 100.));
    }

    #[test]
    fn rotate_commits_open_text_turns_a_pending_crop_and_undoes_in_one_step() {
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::new(200, 100, Preferences::default());
        let view = ViewMap::new((0., 0.), 1., 1.);
        let _ = layer.action(Action::Tool(Tool::Text));
        let _ = layer.down(Point::new(20., 20.), view, &painter);
        let _ = layer.character('x');
        layer.pending = Some(Rect::new(10., 10., 50., 30.));
        let _ = layer.rotate(true, &painter);
        assert!(layer.text.is_none() && layer.model().marks.len() == 1, "the open text became a mark and turned");
        assert_eq!(layer.pending, Some(Rect::new(70., 10., 90., 50.)), "the pending crop turned with the picture");
        let _ = layer.action(Action::Undo);
        assert_eq!((layer.model().turns(), layer.model().marks.len()), (0, 1), "Undo takes back the turn alone");
        assert_eq!(layer.model().marks[0].points[0], Point::new(20., 20.));
    }

    /// The card's row Save (`press_row` -> `action(Save)`) with a crop dragged but not applied: the save the host
    /// starts clones `model()`, so the crop has to be in it by then.
    #[test]
    fn save_with_a_pending_crop_applies_it() {
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::new(160, 100, Preferences::default());
        let view = ViewMap::new((0., 0.), 1., 1.);
        let _ = layer.action(Action::Tool(Tool::Crop));
        let _ = layer.down(Point::new(30., 25.), view, &painter);
        let _ = layer.move_to(Point::new(110., 70.), false);
        let _ = layer.up(Point::new(110., 70.), false);
        assert!(layer.pending.is_some(), "the drag leaves a pending crop");
        assert_eq!(layer.action(Action::Save), Ask::Save);
        assert_eq!(layer.pending, None);
        assert_eq!(layer.model().crop, Rect::new(30., 25., 110., 70.), "the saved model holds the crop");
    }

    #[test]
    fn rotate_waits_while_busy_or_asking() {
        let (mut layer, painter) = marked();
        layer.start(Busy::Saving);
        assert_eq!(layer.rotate(true, &painter), Ask::None);
        layer.done();
        let _ = layer.close();
        assert_eq!(layer.rotate(true, &painter), Ask::None, "not while the discard question is up");
        assert_eq!(layer.model().turns(), 0);
    }
}
