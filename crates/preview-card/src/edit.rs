//! Edit mode: the card itself is the markup editor (`docs/canvas.md`). The picture stays Peep's `Image`, with its
//! zoom and pan; the marks (`markup::Layer`) are drawn over it in the same pass, in image pixels under the picture's
//! own transform, so they stay sharp at any zoom; the title row becomes the edit row (`edit_row.rs`). Save and Copy
//! render the marks into a full-size upright decode on a job's worker (`markup_save.rs`), and Save publishes through
//! Flip's journal as every other card edit does.
//!
//! The host keeps the card on top first (`Reaction::Action(Action::Markup)`), so stepping, hiding, and the host's
//! Esc leave it alone. A card that never takes the keyboard (Scout's, Stash's, Peep's in a file dialog) takes it for
//! the edit: `begin_edit` lets its window activate and brings it to the front, and the end of the edit makes it
//! no-activate again and gives the foreground back to the window that had it (`release_keyboard`). A clip's edit
//! (`Edits::Handoff`, Stash) is saved as a new item through the host instead of over a file.

use crate::{
    Edits,
    card::Card,
    edit_row::{self, Formats},
    jobs::{Ending, Job},
};
use flip::undo::SourceStamp;
use markup::{
    Ask, Busy, Cursor, Layer, Painter, ViewMap,
    model::{Point, Tool},
    tool_row::{Action, Preferences, RowButton},
};
use peep_viewer::{Size, cursor::Shape, style};
use std::{
    cell::Cell,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Direct2D::{
            Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
            D2D1_MAP_OPTIONS_READ, ID2D1DeviceContext, ID2D1Factory1,
        },
        Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        UI::{
            Input::KeyboardAndMouse::GetAsyncKeyState,
            WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible, SetForegroundWindow},
        },
    },
    core::{Interface, Result},
};
use windows_numerics::Matrix3x2;

/// Said when the content isn't one still picture the marks can sit on.
const NOT_A_PICTURE: &str = "a single picture";
/// Windows expresses logical dimensions at 96 DPI.
const LOGICAL_DPI: f32 = 96.0;
/// The one item of the menu under Save's arrow.
const SAVE_AS_COPY: &str = "Save as copy";
/// A gesture at least this long logs how many frames it drew, so a run can check drawing keeps up with the screen
/// (the canvas design's draw-rate check); shorter ones, taps and clicks, aren't worth a line.
pub(crate) const RATE_LOG_MIN: Duration = Duration::from_secs(1);

/// The edit under way on a card: the layer, its painter, the file's stamp from when it began, and the row's state.
pub(crate) struct Editing {
    pub(crate) layer: Layer,
    pub(crate) painter: Painter,
    /// Taken when edit mode began, so a save over a file that changed meanwhile keeps the edit beside it instead.
    pub(crate) stamp: Arc<SourceStamp>,
    /// The edit is on a PDF's pages (`edit_pdf.rs`).
    pub(crate) pdf: Option<crate::edit_pdf::PdfEdit>,
    pub(crate) hover: Option<RowButton>,
    pub(crate) pressed: Option<RowButton>,
    pub(crate) focus: Option<RowButton>,
    /// The pointer on the discard question's answers while it is up.
    pub(crate) answers: crate::question::Pointer,
    /// The Style flyout is open (a folded row; `set_flyout` opens and closes it), the button under the pointer in it,
    /// and its fade in or out (`fade.rs`).
    pub(crate) flyout: bool,
    pub(crate) flyout_hover: Option<Action>,
    pub(crate) flyout_fade: Option<crate::fade::Fade>,
    /// A press on the picture went to the layer (a stroke, a shape, a crop, a mark being moved).
    pub(crate) drawing: bool,
    /// When the gesture under way began, and the frames drawn since (`RATE_LOG_MIN`).
    pub(crate) gesture_start: Option<Instant>,
    pub(crate) gesture_frames: Cell<u32>,
    /// A press on the picture pans it instead (Space held, or Select on empty picture).
    pub(crate) panning: bool,
    /// Something drawn moved; `tick` draws once however many pointer moves arrived.
    pub(crate) dirty: bool,
    /// The content stopped animating for the edit (`Content::hold_still`): an unsaved end reloads it.
    stilled: bool,
    pub(crate) formats: Option<Formats>,
    /// The card never takes the keyboard (`Config::activates` false) and was let activate for the edit.
    lent_keyboard: bool,
    /// The app window the keyboard goes back to when the edit ends (`window::previous_app`, taken as it began).
    return_to: Option<HWND>,
    /// The tool preferences are saved when the edit ends; a `--demo` run's are not (`demo_steps`).
    pub(crate) save_prefs: bool,
    /// The picture's enlargement before the edit enlarged a small one (`edit_zoom.rs`), given back when it ends.
    zoom_before: Option<f32>,
    /// Quarter turns clockwise the picture on screen has been turned for the edit (`edit_rotate.rs`): the model's
    /// turns once `follow_turns` has caught up. An edit that ends turned reloads the file.
    pub(crate) turned: u8,
}

/// The layer's cursor as the viewer's shape.
pub(crate) fn shape(cursor: Cursor) -> Shape {
    match cursor {
        Cursor::Arrow => Shape::Arrow,
        Cursor::Cross => Shape::Cross,
        Cursor::Move => Shape::Move,
        Cursor::SizeNwse => Shape::SizeNwse,
        Cursor::SizeNesw => Shape::SizeNesw,
        Cursor::SizeNs => Shape::SizeNs,
        Cursor::SizeWe => Shape::SizeWe,
    }
}

/// Whether a key is down now: the physical state, since Peep's kept card hears keys through its window but Shift
/// and Space may have gone down before it had the focus.
pub(crate) fn held(vk: u16) -> bool {
    // SAFETY: GetAsyncKeyState only reads the keyboard's current state.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

/// The layer's map through a picture's (or a PDF page's) placement: target units are content DIPs.
fn map_of(placement: &peep_viewer::Placement) -> ViewMap {
    ViewMap::new((placement.rect[0], placement.rect[1]), placement.per_pixel(), 1.0)
}

/// The accent as 0xRRGGBB, for the overlays.
fn accent_rgb() -> u32 {
    let c = style::accent();
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    (byte(c.r) << 16) | (byte(c.g) << 8) | byte(c.b)
}

impl<T> Card<T> {
    /// Whether the card is the markup editor now.
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// Makes a markup Save also copy the saved picture to the clipboard, as Glimpse's Save always has
    /// (`docs/canvas.md`, section 4: "Save does not copy, except where the host asks"). Off by default.
    pub fn set_copy_on_save(&mut self, on: bool) {
        self.copy_on_save = on;
    }

    /// Turns the card into the markup editor on its picture (`docs/canvas.md`): the edit row replaces the title row
    /// and the pointer draws marks. The card is kept on top. A content that isn't one picture, or one too large to
    /// decode whole for the save, says why in the row instead.
    pub fn begin_edit(&mut self) -> Result<()> {
        if self.editing.is_some() {
            return Ok(());
        }
        // Markup edits the picture as the file is now: a reload still waiting for its decode swaps in first.
        self.settle_reload()?;
        let Some(file) = self.subject.file.clone() else { return Ok(()) };
        markup::set_log(self.log);
        let stilled = self.content.hold_still();
        let (layer, pdf, (w, h)) = if self.content.kind() == peep_viewer::Kind::Pdf {
            match self.pdf_layer(&file) {
                Ok((layer, pdf)) => {
                    let size = layer.model().full;
                    (layer, Some(pdf), (size.width() as u32, size.height() as u32))
                }
                Err(why) => return self.set_notice(&markup::outcome::failure("mark up", why)),
            }
        } else {
            let placements = self.content.placements(self.content_size());
            let [placement] = placements.as_slice() else {
                return self.set_notice(&markup::outcome::failure("mark up", NOT_A_PICTURE));
            };
            let (w, h) = placement.pixels;
            if !peep_viewer::fits_whole_decode(w, h) {
                return self.set_notice(&markup::outcome::failure("mark up", "image too large"));
            }
            (Layer::new(w, h, Preferences::load()), None, (w, h))
        };
        let stamp = match flip::undo::stamp_path(&file) {
            Ok(stamp) => stamp,
            Err(error) => {
                (self.log)(&format!("card {}: markup: {error:#}", self.title.name()));
                return self.set_notice(&markup::outcome::failure("mark up", &format!("{error:#}")));
            }
        };
        let painter = Painter::new(self.factory()?)?;
        let lent_keyboard = !self.activates;
        let return_to = if lent_keyboard { crate::window::previous_app() } else { None };
        if lent_keyboard {
            crate::window::set_activates(self.hwnd, true);
        }
        self.keep_on_top()?;
        self.drop_info();
        self.forget_tip();
        self.title.notice.clear();
        let on_pdf = pdf.is_some();
        self.editing = Some(Box::new(Editing {
            layer,
            painter,
            stamp: Arc::new(stamp),
            pdf,
            hover: None,
            pressed: None,
            answers: Default::default(),
            focus: None,
            flyout: false,
            flyout_hover: None,
            flyout_fade: None,
            drawing: false,
            gesture_start: None,
            gesture_frames: Cell::new(0),
            panning: false,
            dirty: false,
            stilled,
            formats: None,
            lent_keyboard,
            return_to,
            save_prefs: true,
            zoom_before: None,
            turned: 0,
        }));
        (self.log)(&format!("card {}: markup in the card, {w} x {h}", self.title.name()));
        if !on_pdf {
            self.enlarge_for_edit((w, h))?;
        }
        self.widen_for_edit(crate::frame::Keep::Top)?;
        // The press on the pencil is this process's own input, so Windows lets the card take the foreground, also
        // for a card that never takes it otherwise (verified on a desktop PC from the uiAccess residents, Scout's and
        // Stash's `docs/validation.md`). Only a card on screen takes it: Glimpse's standby begins the edit on a card
        // it hasn't shown yet, and that hidden card in front took every key meant for the user's app while the
        // corner card was up (a remapped Alt+1 sent its Ctrl+1 to it; seen 2026-11-23). Glimpse takes the
        // foreground itself when the click shows the card (`apps/glimpse/src/edit.rs`, `show`).
        // SAFETY: plain requests about the card's own window; failing only leaves the focus where it is.
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        self.redraw()
    }

    /// Makes leaving edit mode for good (Close or Esc, once nothing is undelivered or Discard is chosen; a Save that
    /// landed) ask the host to close the card (`close_requested`) instead of returning to the preview, as in Glimpse,
    /// where the card is the editor and nothing follows it. Off by default: Peep's card shows the file again.
    pub fn set_close_after_edit(&mut self, on: bool) {
        self.close_after_edit = on;
    }

    /// The host's save of an edit this card handed it (`Edits::Handoff`, with `set_close_after_edit`) ended, and the
    /// editor takes input again. `delivered`: the picture is in a file or on the clipboard, so closing needs no
    /// question until the marks change. `close`: nothing is left to say, so the card closes as after a save of its own.
    pub fn handed_save_ended(&mut self, delivered: bool, close: bool) {
        if let Some(editing) = self.editing.as_mut() {
            if delivered {
                editing.layer.delivered();
            }
            editing.layer.done();
        }
        if close {
            self.leave_edit();
            self.close_requested = self.close_after_edit;
        }
    }

    /// The card asks to be closed: its edit ended and `set_close_after_edit` is on. The host closes it
    /// (`Deck::close`); a Save still writing finishes on its worker either way.
    pub fn close_requested(&self) -> bool {
        self.close_requested
    }

    /// Ends edit mode without saving: the marks are dropped and the card shows its file again.
    pub fn end_edit(&mut self) -> Result<()> {
        if self.leave_edit() { self.reload() } else { self.redraw() }
    }

    /// Leaves edit mode, keeping the tool preferences. True when the content had stopped animating for the edit and
    /// should be reloaded to move again (the caller reloads or redraws).
    pub(crate) fn leave_edit(&mut self) -> bool {
        let Some(editing) = self.editing.take() else { return false };
        // Typing's and drawing's key-to-frame summaries so far (`sill::latency`).
        sill::latency::flush();
        self.save_prefs(&editing);
        peep_viewer::cursor::forget();
        self.release_keyboard(&editing);
        // A crop shown only in the card ends with the edit: the reload lays the card out for the file as it is now.
        let cropped = self.content.set_window(None);
        // So does an enlarged small picture: it goes back to the host's own enlargement and the card to its size.
        if let Some(zoom) = editing.zoom_before {
            self.content.set_max_zoom(zoom);
            self.content.set_crisp(false);
        }
        editing.stilled || cropped || editing.zoom_before.is_some() || editing.turned != 0
    }

    /// A small picture opens enlarged for markup, by a whole zoom with square pixels (`edit_zoom::zoom_for`), and the
    /// card lays out again around it. A picture already big enough, or a card full screen, stays as it is.
    fn enlarge_for_edit(&mut self, pixels: (u32, u32)) -> Result<()> {
        let room = self.layout.room;
        let room = Size { w: room.w.max(1.0), h: (room.h - style::HEADER_H).max(1.0) };
        let zoom = crate::edit_zoom::zoom_for(pixels, self.layout.scale, room) as f32;
        let before = self.content.max_zoom();
        if self.full || zoom <= before {
            return Ok(());
        }
        if let Some(editing) = self.editing.as_mut() {
            editing.zoom_before = Some(before);
        }
        self.content.set_max_zoom(zoom);
        self.content.set_crisp(true);
        (self.log)(&format!("card {}: markup shows the picture at {zoom}x", self.title.name()));
        self.relayout()
    }

    /// The card fits the applied crop (`docs/canvas.md`, step 6): the picture shows only the cropped part, laid out
    /// as if it were the whole picture, and the card relayouts when a crop is applied or undone. Marks keep mapping
    /// through the whole picture's placement, which reaches past the shown part.
    fn follow_crop(&mut self) -> Result<()> {
        let Some(editing) = self.editing.as_ref() else { return Ok(()) };
        let model = editing.layer.model();
        let crop = model.crop;
        let window = (crop != model.full).then_some([crop.left, crop.top, crop.right, crop.bottom]);
        if !self.content.set_window(window) {
            return Ok(());
        }
        (self.log)(&format!("card {}: markup crop shown, {} x {}", self.title.name(), crop.width(), crop.height()));
        self.relayout()?;
        self.widen_for_edit(crate::frame::Keep::Top)
    }

    /// A card that borrowed the keyboard for the edit gives it back: its window never activates again, and the app
    /// the edit took it from (`Editing::return_to`) comes back to the front, if the card still has it. Otherwise
    /// Windows picks the next window as the card closes.
    fn release_keyboard(&self, editing: &Editing) {
        if !editing.lent_keyboard {
            return;
        }
        crate::window::set_activates(self.hwnd, false);
        // SAFETY: plain window queries and a request about another app's window, which may fail harmlessly.
        unsafe {
            if GetForegroundWindow() == self.hwnd
                && let Some(back) = editing.return_to.filter(|&w| IsWindowVisible(w).as_bool())
            {
                let _ = SetForegroundWindow(back);
            }
        }
    }

    /// Remembers the tools' colors and weights for the next edit, unless this one is a `--demo` run.
    fn save_prefs(&self, editing: &Editing) {
        if editing.save_prefs
            && let Err(error) = editing.layer.prefs().save()
        {
            (self.log)(&format!("markup preferences: {error}"));
        }
    }

    /// The Direct2D factory of the card's device, which the painter's geometry and strokes must come from.
    fn factory(&self) -> Result<ID2D1Factory1> {
        // SAFETY: a plain query on the card's device.
        unsafe { self.gfx.d2d.GetFactory()?.cast() }
    }

    /// The card's device changed (`move_to_hardware`): the painter and the row's formats are made again for it.
    pub(crate) fn edit_forget_device(&mut self) {
        if self.editing.is_none() {
            return;
        }
        let painter = self.factory().and_then(Painter::new);
        let Some(editing) = self.editing.as_mut() else { return };
        editing.formats = None;
        match painter {
            Ok(painter) => editing.painter = painter,
            Err(error) => (self.log)(&format!("markup: no painter on the new device: {error}")),
        }
    }

    /// The smallest card a resize may make: the card's own minimum, and while editing at least the folded edit row's
    /// width, so the row's buttons never run into each other (`docs/canvas.md`, section 12). Never more than `bounds`.
    pub(crate) fn min_size(&self, bounds: crate::geometry::Px) -> (i32, i32) {
        let (w, h) = crate::frame::min_size(self.layout.scale, bounds);
        if self.editing.is_none() {
            return (w, h);
        }
        (w.max(self.edit_min_width()).min(bounds.w), h)
    }

    /// The folded edit row's width in pixels (`markup::tool_row::card_min_width`).
    fn edit_min_width(&self) -> i32 {
        (markup::tool_row::card_min_width(edit_row::METRICS) * self.layout.scale).ceil() as i32
    }

    /// A card narrower than the folded edit row widens to it, holding what `keep` names: its top and center line as
    /// edit mode starts (`frame::Keep`).
    pub(crate) fn widen_for_edit(&mut self, keep: crate::frame::Keep) -> Result<()> {
        let s = self.layout.scale;
        let min = self.edit_min_width();
        if self.full || self.rect.w >= min {
            return Ok(());
        }
        let bounds = self.bounds();
        let w = min.min(bounds.w);
        self.rect = crate::frame::kept(keep, self.rect, crate::geometry::Px { w, ..self.rect }, bounds);
        self.anchor = Some(self.anchor_of(self.rect));
        self.content.fit(self.content_size(), s);
        self.tree.resize_surface(self.rect)?;
        self.redraw()?;
        self.place()
    }

    /// Where the picture's pixels sit in the content area now, as the layer's map (target units are DIPs): on a PDF,
    /// the pixels (points) of the page being drawn on, None while it is out of view.
    pub(crate) fn view_map(&self, area: Size) -> Option<ViewMap> {
        let page = self.editing.as_ref().and_then(|e| e.layer.page());
        let placements = self.content.placements(area);
        let placement = match page {
            Some(part) => placements.into_iter().find(|p| p.part == part)?,
            None => *placements.first()?,
        };
        Some(map_of(&placement))
    }

    /// The edit row on a card `w` DIPs wide, for what the edit is on (a PDF's has no Crop or Copy).
    pub(crate) fn row_at(&self, w: f32) -> markup::tool_row::CardRow {
        edit_row::row(w, self.editing_pdf())
    }

    /// The image pixel under content point (x, y).
    pub(crate) fn image_point(&self, x: f32, y: f32) -> Option<(Point, ViewMap)> {
        let view = self.view_map(self.content_size())?;
        Some((view.to_image(Point::new(x, y)), view))
    }

    /// The title row's place while editing: the edit row, with the notice slot saying what the row says now.
    /// Returns false when not editing, so the caller draws the title row and strip.
    pub(crate) fn paint_edit_row(&mut self, dc: &ID2D1DeviceContext, w: f32) -> Result<bool> {
        let Some(editing) = self.editing.as_mut() else { return Ok(false) };
        let notice = if !self.title.notice.is_empty() {
            Some(self.title.notice.clone())
        } else if !editing.layer.error().is_empty() {
            Some(editing.layer.error().to_owned())
        } else {
            None
        };
        editing.dirty = false;
        editing.draw_row(&self.gfx, dc, w, notice.as_deref())?;
        Ok(true)
    }

    /// Draws the marks over the picture, inside the content clip, with `content` as the content area's transform:
    /// the marks under the picture's own transform, then the handles and caret at fixed DIP sizes.
    pub(crate) fn paint_marks(&self, dc: &ID2D1DeviceContext, content: &Matrix3x2) -> Result<()> {
        let Some(editing) = self.editing.as_ref() else { return Ok(()) };
        editing.gesture_frames.set(editing.gesture_frames.get().saturating_add(1));
        self.paint_other_pages(dc, content)?;
        let Some(view) = self.view_map(self.content_size()) else { return Ok(()) };
        // SAFETY: transforms on the open drawing session's context; the content transform goes back after.
        unsafe {
            dc.SetTransform(&(view.transform() * *content));
            let live = editing.layer.live();
            let drawn = editing.painter.draw_marks(dc, editing.layer.model(), live.as_deref());
            dc.SetTransform(content);
            drawn?;
        }
        editing.painter.draw_overlays(dc, &editing.layer, view, accent_rgb())
    }

    /// On a PDF, the marks of every page in view but the one being drawn on, each under its own page's placement
    /// and clipped to it. Nothing for a picture.
    fn paint_other_pages(&self, dc: &ID2D1DeviceContext, content: &Matrix3x2) -> Result<()> {
        let Some(editing) = self.editing.as_ref() else { return Ok(()) };
        let Some(active) = editing.layer.page() else { return Ok(()) };
        for placement in self.content.placements(self.content_size()).iter().filter(|p| p.part != active) {
            let Some(model) = editing.layer.page_model(placement.part) else { continue };
            // SAFETY: transforms on the open drawing session's context; the content transform goes back after.
            unsafe {
                dc.SetTransform(&(map_of(placement).transform() * *content));
                let drawn = editing.painter.draw_marks(dc, model, None);
                dc.SetTransform(content);
                drawn?;
            }
        }
        Ok(())
    }

    /// Draws the Style flyout over everything, at the card's transform, while it is open.
    pub(crate) fn paint_edit_flyout(&self, dc: &ID2D1DeviceContext, w: f32) -> Result<()> {
        match &self.editing {
            Some(editing) => editing.draw_flyout(dc, w),
            None => Ok(()),
        }
    }

    /// The hovered row button's rectangle in screen pixels and what it does, for its tooltip (`sill::tip`, as the
    /// strip's buttons have). While the Style flyout is open only its own buttons have one: a row button's would sit
    /// over the flyout.
    pub(crate) fn edit_tip(&self) -> Option<(crate::geometry::Px, &'static str)> {
        let editing = self.editing.as_ref().filter(|e| e.pressed.is_none())?;
        let row = self.row_at(self.rect.w as f32 / self.layout.scale);
        let (button, r) = if editing.flyout {
            let action = editing.flyout_hover?;
            (RowButton::Act(action), edit_row::flyout_bounds(&row, action)?)
        } else {
            let button = editing.hover?;
            (button, row.bounds(button)?)
        };
        let s = self.layout.scale;
        let px = |dips: f32| (dips * s).round() as i32;
        let rect = crate::geometry::Px {
            x: self.rect.x + px(r.left),
            y: self.rect.y + px(r.top),
            w: px(r.right) - px(r.left),
            h: px(r.bottom) - px(r.top),
        };
        let tip = match (button, &editing.pdf) {
            (RowButton::Act(Action::Tool(Tool::Blackout)), Some(pdf)) => pdf.black_out_tip(),
            (RowButton::Act(Action::Save), Some(pdf)) if pdf.signed() => crate::edit_pdf::SIGNED_SAVE_TIP,
            // Ctrl+R works while editing on every card (`edit_key`: the host hands the edit every key).
            (RowButton::Rotate, _) => crate::Action::Rotate.tooltip(true),
            _ => markup::tool_row::card_tooltip(button, editing.layer.styled_tool()),
        };
        Some((rect, tip))
    }

    /// A frame finished drawing in `took`: typed characters waiting for it count as shown.
    /// Whether a markup stroke is being drawn: the pointer's moves are the pen's.
    pub(crate) fn edit_drawing(&self) -> bool {
        self.editing.as_ref().is_some_and(|e| e.drawing)
    }

    /// Whether an edit needs a frame (a stroke moved since the last one).
    pub(crate) fn edit_dirty(&self) -> bool {
        self.editing.as_ref().is_some_and(|e| e.dirty)
    }

    /// Does what the layer asked.
    pub(crate) fn follow(&mut self, ask: Ask) -> Result<()> {
        self.yield_to_question();
        self.follow_turns()?;
        self.follow_crop()?;
        match ask {
            Ask::None => Ok(()),
            // The card samples its own picture when the Dropper is pressed (`pick_color`), so a sample needs nothing.
            Ask::Redraw | Ask::Sample => self.redraw(),
            Ask::Save => self.save_edit(),
            Ask::SaveCopy => self.save_copy_edit(),
            Ask::Copy => self.copy_edit(),
            Ask::Close => {
                self.close_requested = self.close_after_edit;
                self.end_edit()
            }
        }
    }

    /// While the discard question is up it owns the keys, as Trim's does: the row's focus ring goes, so only the
    /// answers can show one (after it, Tab starts from the first button again), and the Style flyout closes.
    fn yield_to_question(&mut self) {
        let animate = self.animate;
        let Some(editing) = self.editing.as_mut().filter(|e| e.layer.discard_question().is_some()) else { return };
        editing.focus = None;
        editing.set_flyout(false, animate);
    }

    /// A row button's press, released on it.
    pub(crate) fn press_row(&mut self, button: RowButton) -> Result<()> {
        let animate = self.animate;
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        match button {
            RowButton::Style => {
                editing.set_flyout(!editing.flyout, animate);
                self.redraw()
            }
            RowButton::Close => {
                let ask = editing.layer.close();
                self.follow(ask)
            }
            RowButton::Rotate => self.rotate_edit(),
            RowButton::SaveMenu => {
                editing.set_flyout(false, animate);
                self.save_menu()
            }
            RowButton::Act(action) => {
                editing.set_flyout(false, animate);
                let ask = editing.layer.action(action);
                self.follow(ask)
            }
        }
    }

    /// The marks go into the file: the open text and a pending crop are committed, and a worker renders the marks
    /// into the full-size picture and publishes it over the file through the journal (`markup_save::save_marked`).
    fn save_edit(&mut self) -> Result<()> {
        if self.editing_pdf() {
            return self.save_pdf_edit(false);
        }
        let handoff = self.subject.edits == Edits::Handoff;
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let (model, stamp, blacked_out) = (editing.layer.model().clone(), editing.stamp.clone(), editing.layer.blacks_out());
        editing.layer.start(Busy::Saving);
        if handoff {
            return self.start_with(Job::MarkupSave, move |file, _, _, _| crate::markup_save::hand_off_marked(file, &model));
        }
        let copy = self.copy_on_save;
        self.start_with(Job::MarkupSave, move |file, _, window, _| {
            let copy_to = copy.then_some(window);
            crate::markup_save::save_marked(file, &model, &stamp, blacked_out, &flip::Engine::default(), copy_to)
        })
    }

    /// Save's arrow: a menu of one item, Save as copy, its top-right corner at the arrow's bottom-right one so it
    /// stays over the card (the arrow is at the row's right end), on the card's own window (the card has the
    /// foreground while it edits).
    fn save_menu(&mut self) -> Result<()> {
        let w = self.rect.w as f32 / self.layout.scale;
        let Some(arrow) = self.row_at(w).bounds(RowButton::SaveMenu) else { return Ok(()) };
        let s = self.layout.scale;
        let at = (self.rect.x + (arrow.right * s).round() as i32, self.rect.y + (arrow.bottom * s).round() as i32);
        self.forget_tip();
        let picked = crate::window::popup_menu(self.hwnd, at, sill::dropdown::Align::Right, &[(SAVE_AS_COPY, true)]);
        // The menu took the pointer: nothing is hovered until it moves again.
        if let Some(editing) = self.editing.as_mut() {
            editing.hover = None;
        }
        let Some(editing) = self.editing.as_mut().filter(|_| picked.is_some()) else { return self.redraw() };
        let ask = editing.layer.save_copy();
        self.follow(ask)
    }

    /// Save as copy: as Save, but the worker publishes the marked-up picture beside the file as
    /// `<stem> (markup).png` through the journal (`markup_save::save_copy_marked`), and the card then shows it.
    fn save_copy_edit(&mut self) -> Result<()> {
        // A clip has nothing to be a copy beside: its Save is already a new item.
        if self.subject.edits == Edits::Handoff {
            return self.save_edit();
        }
        if self.editing_pdf() {
            return self.save_pdf_edit(true);
        }
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let model = editing.layer.model().clone();
        editing.layer.start(Busy::Saving);
        self.start_with(Job::MarkupCopy, move |file, _, _, _| {
            crate::markup_save::save_copy_marked(file, &model, &flip::Engine::default())
        })
    }

    /// The card is closing, or going away, while it edits (the host quits, Alt+F4, a display change): marks that
    /// would be lost are saved as a copy beside the file with no question (`docs/canvas.md`, section 4, forced
    /// close), on a worker that outlives the card; a host quitting waits for it (`wait_for_work`). A Save or Save as
    /// copy already under way lands by itself. A clip (`Edits::Handoff`) has no folder of its own to keep a copy in,
    /// and the host is going away, so its marked-up PNG stays in the temp folder and the log names it.
    pub(crate) fn rescue_edit(&mut self) {
        let saving = self.work.as_ref().is_some_and(|work| matches!(work.job, Job::MarkupSave | Job::MarkupCopy));
        let Some(mut editing) = self.editing.take() else { return };
        self.save_prefs(&editing);
        self.release_keyboard(&editing);
        let Some(file) = self.subject.file.clone().filter(|_| !saving && editing.layer.unsaved()) else { return };
        editing.layer.commit();
        let model = editing.layer.model().clone();
        let pdf_pages = editing.pdf.is_some().then(|| crate::edit_pdf::page_models(&editing.layer));
        let handoff = self.subject.edits == Edits::Handoff;
        let log = self.log;
        log(&format!("card {}: closed with unsaved marks; saving them as a copy", self.title.name()));
        crate::jobs::remember_log(log);
        let running = crate::jobs::Running::start();
        std::thread::spawn(move || {
            let kept = if let Some(pages) = pdf_pages {
                crate::markup_save::save_copy_pdf(&file, &pages, &flip::Engine::default())
            } else if handoff {
                crate::markup_save::hand_off_marked(&file, &model)
            } else {
                crate::markup_save::save_copy_marked(&file, &model, &flip::Engine::default())
            };
            match kept {
                Ok(Ending::Handed(png)) => log(&format!("markup: the clip's marks are kept as {}", png.display())),
                Ok(Ending::Changed(outcome)) => log(&format!("markup: the marks are kept as {}", outcome.file().display())),
                Ok(Ending::Kept { copy, failure, .. }) => {
                    log(&format!("markup: the marks are kept as {} ({})", copy.display(), failure.unwrap_or_default()))
                }
                Ok(_) => {}
                Err(error) => log(&format!("markup: couldn't keep the marks of {}: {error}", file.display())),
            }
            drop(running);
        });
    }

    /// The marked-up picture goes on the clipboard, rendered on a worker; edit mode stays on.
    fn copy_edit(&mut self) -> Result<()> {
        // A PDF has no one picture to copy (`docs/canvas.md`, section 13.3), so its row has no Copy and Ctrl+C does
        // nothing while it edits.
        if self.editing_pdf() {
            return Ok(());
        }
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let model = editing.layer.model().clone();
        editing.layer.start(Busy::Copying);
        self.start_with(Job::MarkupClipboard, move |file, _, window, _| crate::markup_save::copy_marked(file, &model, window))
    }

    /// The row's next press, or a key, clears what the notice slot says.
    pub(crate) fn clear_edit_notice(&mut self) {
        if self.work.is_none() {
            self.title.notice.clear();
        }
        if let Some(editing) = self.editing.as_mut() {
            editing.layer.clear_error();
        }
    }

    /// The Dropper's press: the color under the pointer in what the card shows (picture and marks), read back from
    /// a one-pixel drawing of the content area at that spot, so it costs no card-sized copy.
    pub(crate) fn pick_color(&mut self, cx: f32, cy: f32) -> Result<()> {
        let color = match self.sample_at(cx, cy) {
            Ok(color) => color,
            Err(error) => {
                (self.log)(&format!("markup dropper: {error}"));
                if let Some(editing) = self.editing.as_mut() {
                    editing.layer.report_error("pick a color", &error);
                }
                return self.redraw();
            }
        };
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let ask = editing.layer.pick_color(color);
        self.follow(ask)
    }

    fn sample_at(&mut self, cx: f32, cy: f32) -> Result<u32> {
        let s = self.layout.scale;
        let area = self.content_size();
        let props = |options| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: LOGICAL_DPI * s,
            dpiY: LOGICAL_DPI * s,
            bitmapOptions: options,
            ..Default::default()
        };
        let one = D2D_SIZE_U { width: 1, height: 1 };
        // SAFETY: an offscreen drawing on the card's own device, outside its surface's drawing session; the context
        // is a new one, so nothing of the card's own drawing state changes.
        unsafe {
            let dc = self.gfx.d2d.CreateDeviceContext(Default::default())?;
            let target = dc.CreateBitmap(one, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW))?;
            dc.SetTarget(&target);
            dc.SetDpi(LOGICAL_DPI * s, LOGICAL_DPI * s);
            // The pixel under the pointer becomes the target's one pixel.
            let content = Matrix3x2::translation(-cx, -cy);
            dc.BeginDraw();
            dc.SetTransform(&content);
            dc.Clear(Some(&style::CARD));
            let drawn = self.content.draw(&self.gfx, &dc, area).and_then(|()| self.paint_marks_only(&dc, &content));
            let ended = dc.EndDraw(None, None);
            drawn?;
            ended?;
            let readable =
                dc.CreateBitmap(one, None, 0, &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW))?;
            readable.CopyFromBitmap(None, &target, None)?;
            let mapped = readable.Map(D2D1_MAP_OPTIONS_READ)?;
            // Premultiplied BGRA over the opaque card color, so the channels are the color itself.
            let pixel = std::slice::from_raw_parts(mapped.bits, 4).to_vec();
            readable.Unmap()?;
            Ok((u32::from(pixel[2]) << 16) | (u32::from(pixel[1]) << 8) | u32::from(pixel[0]))
        }
    }

    /// The job that saved or copied the edit ended: the layer takes input again. A save that landed (over the file,
    /// or kept beside it) ends edit mode; the caller reloads the file. True when the content should be reloaded
    /// though the job reported no change.
    pub(crate) fn edit_job_done(&mut self, job: Job, landed: bool, result: &std::result::Result<Ending, String>) -> bool {
        // Marks handed to a host that closes the card after its save stay in the editor, busy, until the host says how
        // its save went (`handed_save_ended`).
        if self.close_after_edit && matches!(result, Ok(Ending::Handed(_))) {
            return false;
        }
        // A copy that reached the clipboard, or a save that landed, is the marks delivered (`Layer::unsaved`).
        let delivered = matches!(job, Job::MarkupSave | Job::MarkupCopy | Job::MarkupClipboard) && result.is_ok();
        let Some(editing) = self.editing.as_mut() else { return false };
        if delivered {
            editing.layer.delivered();
        }
        editing.layer.done();
        if matches!(job, Job::MarkupSave | Job::MarkupCopy) && landed {
            return self.leave_edit();
        }
        false
    }

    /// The marks alone (no handles or caret) at the content transform `content`, for the Dropper's sample.
    fn paint_marks_only(&self, dc: &ID2D1DeviceContext, content: &Matrix3x2) -> Result<()> {
        self.paint_other_pages(dc, content)?;
        let (Some(editing), Some(view)) = (self.editing.as_ref(), self.view_map(self.content_size())) else { return Ok(()) };
        // SAFETY: a transform on the sample's own context.
        unsafe { dc.SetTransform(&(view.transform() * *content)) };
        editing.painter.draw_marks(dc, editing.layer.model(), None)
    }
}
