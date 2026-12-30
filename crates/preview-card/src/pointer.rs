//! The card's pointer and keyboard handling: grabs on its edges, title row, and file icon (resize, move, drag the
//! file out), clicks and hovers for the content, and the keys the content takes. Pointer positions are in screen
//! pixels, as the input window reports them.

use crate::{CardInput, Reaction, across, card::Card, drag, frame, place::Monitor, window};
use peep_viewer::{Click, Key, NavKey, style};
use std::{path::Path, sync::Mutex, time::Instant};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::{
            Input::KeyboardAndMouse::VK_F,
            WindowsAndMessaging::{PostMessageW, WM_NULL},
        },
    },
    core::Result,
};

/// Where `Card::menu_items` puts each item.
const MENU_OPEN_WITH: usize = 0;
const MENU_RESET_SIZE: usize = 1;

/// What the card's title row says when Explorer couldn't open a link Ctrl+clicked in the content, as its Open says
/// "Couldn't open" (cohesion rule 7: brief, where the user is looking; the log keeps the details).
const LINK_FAILED: &str = "Couldn't open this link";

/// The input windows (as integers) of cards whose link launch failed, posted from the launch thread and taken by
/// the card's next `ContentReady` (the wake that thread posts). A card that closed first leaves its entry, so the
/// oldest go once there are this many: far more failed links than anyone clicks before closing the cards.
const LINK_FAILURES_KEPT: usize = 16;
static LINK_FAILURES: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// Notes on a launch thread that the link `window`'s card opened failed, and wakes that card.
fn link_failed(window: isize) {
    let mut failed = LINK_FAILURES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !failed.contains(&window) {
        if failed.len() >= LINK_FAILURES_KEPT {
            failed.remove(0);
        }
        failed.push(window);
    }
    drop(failed);
    // SAFETY: no pointers cross threads; a destroyed or reused window gets only a harmless wake (`start_loading`).
    let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_NULL, WPARAM(0), LPARAM(0)) };
}

/// Takes the note `link_failed` left for the card whose input window is `window`, if there is one.
fn take_link_failure(window: isize) -> bool {
    let mut failed = LINK_FAILURES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let had = failed.contains(&window);
    failed.retain(|&other| other != window);
    had
}

/// What a press on the card is doing, once it has landed on an edge, the title row, or the file icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrabKind {
    Resize(frame::Edges),
    Move,
    DragOut,
}

pub(crate) struct Grab {
    pub kind: GrabKind,
    /// Where the button went down, in screen pixels.
    pub down: (i32, i32),
    /// The card when the button went down, and the monitor it was on.
    pub start: crate::geometry::Px,
    pub from: Monitor,
    /// The desktop's monitors, which stay as they are for the grab: a display change closes the card.
    pub monitors: Vec<Monitor>,
    /// The latest pointer position not yet used. The pointer moves far more often than the card can be redrawn,
    /// so `tick` uses the latest one once per turn of the host's loop.
    pub target: Option<(i32, i32)>,
    /// The card is actually changing (a resize that moved, or a move past the drag threshold).
    pub live: bool,
}

impl<T> Card<T> {
    /// Hands the pointer and keyboard input the card handles itself to it (`CardInput` minus `Key`, `Char`, and
    /// `Close`, which are the host's). Returns what the host should do: open the file, or act on a button.
    pub fn input(&mut self, input: CardInput) -> Result<Reaction> {
        self.input_hides_tip(input);
        match input {
            // A stroke's moves draw on the card's next turn (`edit_dirty`), so their measure stays open for it.
            CardInput::Hover(at) if self.edit_drawing() => {
                sill::latency::expect(crate::timed::MARKUP_DRAW);
                self.hover(at).map(|()| Reaction::None)
            }
            // A move, notch, or press is timed when it redraws in its handling, and dropped when it drew nothing.
            CardInput::Hover(at) => timed_input(crate::timed::HOVER, || self.hover(at)).map(|()| Reaction::None),
            CardInput::Wheel(notches) => timed_input(crate::timed::WHEEL, || self.wheel(notches)).map(|()| Reaction::None),
            CardInput::PointerDown(x, y) => timed_input(crate::timed::PRESS, || self.pointer_down(x, y)).map(|()| Reaction::None),
            CardInput::PointerUp(x, y) => self.pointer_up(x, y),
            CardInput::PointerCancel => self.cancel_pointer().map(|()| Reaction::None),
            CardInput::DoubleClick(x, y) => self.double_click(x, y).map(|()| Reaction::None),
            CardInput::Ctrl(down) => self.ctrl_changed(down).map(|()| Reaction::None),
            // The wake a loading content or a failed link launch posts (`link_failed`).
            CardInput::ContentReady => {
                if take_link_failure(self.hwnd.0 as isize) {
                    self.set_notice(LINK_FAILED)?;
                }
                Ok(Reaction::None)
            }
            CardInput::Key { .. } | CardInput::Char(_) | CardInput::Close | CardInput::Menu(..) => Ok(Reaction::None),
        }
    }

    /// Converts screen pixels to content coordinates (DIPs below the title row), if they're inside the content.
    pub(crate) fn content_point(&self, x: i32, y: i32) -> Option<(f32, f32)> {
        let r = self.rect;
        let s = self.layout.scale;
        let cx = (x - r.x) as f32 / s;
        let cy = (y - r.y) as f32 / s - style::HEADER_H;
        let size = self.content_size();
        (cx >= 0.0 && cy >= 0.0 && cx < size.w && cy < size.h).then_some((cx, cy))
    }

    /// What a press at screen pixel (x, y) takes hold of, if it lands on the frame: an edge or corner the host lets
    /// resize, the file icon (drag the file out), or the rest of the title row (move, on a card that moves). Full
    /// screen has no resize or move.
    pub(crate) fn grab_kind_at(&self, x: i32, y: i32) -> Option<GrabKind> {
        // While the card is still moving into place the pointer would be grabbing something that isn't there yet.
        if self.settle_at.is_some() {
            return None;
        }
        let r = self.rect;
        let s = self.layout.scale;
        let edges = frame::edges_at(r, x, y, s).only(self.resize_edges());
        if edges.any() {
            return Some(GrabKind::Resize(edges));
        }
        let (cx, cy) = ((x - r.x) as f32 / s, (y - r.y) as f32 / s);
        let on_row = (r.x..r.right()).contains(&x) && (0.0..style::HEADER_H).contains(&cy);
        if !on_row || self.strip_hit(x, y).is_some() {
            return None;
        }
        // While editing or trimming, that row has no file icon: the whole row moves the card.
        let row_has_icon = self.editing.is_none() && self.trimming.is_none();
        if self.subject.drag.is_some() && row_has_icon && self.title.layout(r.w as f32 / s).on_icon(cx, cy) {
            Some(GrabKind::DragOut)
        } else if self.layout.movable && !self.full {
            Some(GrabKind::Move)
        } else {
            None
        }
    }

    /// Uses the latest pointer position of a grab. Called once per turn of the host's loop, however many moves
    /// arrived.
    pub(crate) fn apply_grab(&mut self) -> Result<()> {
        let Some(grab) = self.grab.as_mut() else { return Ok(()) };
        let Some(point) = grab.target.take() else { return Ok(()) };
        let (kind, down, start, live) = (grab.kind, grab.down, grab.start, grab.live);
        let threshold = window::drag_threshold();
        let next = match kind {
            GrabKind::DragOut => {
                if !frame::within_drag(down, point, threshold) {
                    self.grab = None;
                    self.publish_zones();
                    return self.drag_out();
                }
                return Ok(());
            }
            GrabKind::Move if !live && frame::within_drag(down, point, threshold) => return Ok(()),
            // Partly past the screen's edge, or onto another monitor.
            GrabKind::Move => return self.move_grabbed(point),
            GrabKind::Resize(edges) => {
                let bounds = self.grab.as_ref().map_or(self.bounds(), |grab| self.resize_bounds(start, &grab.monitors));
                let min = self.min_size(self.bounds());
                frame::resized(start, edges, point.0 - down.0, point.1 - down.1, min, bounds)
            }
        };
        if next == self.rect {
            return Ok(());
        }
        if let Some(grab) = self.grab.as_mut() {
            grab.live = true;
        }
        self.rect = next;
        // The content lays itself out for the room it now has, then draws into it.
        self.content.fit(self.content_size(), self.layout.scale);
        self.tree.resize_surface(self.rect)?;
        self.redraw()?;
        self.place()
    }

    /// Ends a move or resize (the button went up, or the capture was lost): the card keeps where the pointer left
    /// it, and a resize is remembered for this kind of content.
    pub(crate) fn finish_grab(&mut self) {
        let Some(grab) = self.grab.take() else { return };
        self.publish_zones();
        if !grab.live {
            return;
        }
        if grab.kind == GrabKind::Move
            && let Err(error) = self.settle_drop(&grab)
        {
            (self.log)(&format!("card {}: couldn't settle after a move: {error}", self.title.name()));
        }
        self.anchor = Some(self.anchor_of(self.rect));
        if let GrabKind::Resize(_) = grab.kind {
            // The user's width is the new base: unpinning takes the list's whole width from it.
            self.list_gain = None;
            self.remember_size();
        }
    }

    /// Keeps the card's size as the one for this kind of content (a file that failed to preview counts as the icon
    /// card) and hands it to the host to save. The next preview of the kind opens at it.
    fn remember_size(&mut self) {
        let slot = crate::sizes::SizeSlot::of(self.content.kind());
        let s = self.layout.scale;
        // Without the height trim mode adds for itself (`trim_room`), and the width of a pinned side list
        // (`windowed_rect` adds it back for content that has one).
        let w = self.rect.w as f32 / s - self.content.dock(self.content_size());
        self.sizes.set(slot, (w, self.rect.h as f32 / s - self.trim_added_h()));
        if let Some(size) = self.sizes.get(slot) {
            (self.sized)(slot, Some(size));
        }
    }

    /// Whether "Reset size" has anything to do: the user gave this kind of content a size.
    pub fn can_reset_size(&self) -> bool {
        self.sizes.get(crate::sizes::SizeSlot::of(self.content.kind())).is_some()
    }

    /// The menu's "Reset size": forgets the size saved for this kind of content (the host hears through
    /// `Config::sized`) and morphs the card to the size the content asks for, where the user left it. A full-screen
    /// card takes the new size when it leaves full screen.
    pub fn reset_size(&mut self) -> Result<()> {
        if !self.can_reset_size() {
            return Ok(());
        }
        let slot = crate::sizes::SizeSlot::of(self.content.kind());
        self.sizes.clear(slot);
        (self.sized)(slot, None);
        self.finish_grab();
        if self.full { Ok(()) } else { self.relayout() }
    }

    /// The right-click menu's items (label, enabled), the same on every card and in every host: "Open with…" for a
    /// file (a folder or a clip has no app to pick), then "Reset size".
    pub fn menu_items(&self) -> [(&'static str, bool); 2] {
        let file = self.subject.file.as_deref().is_some_and(|file| !file.is_dir());
        [(crate::OPEN_WITH, file), (crate::RESET_SIZE, self.can_reset_size())]
    }

    /// Whether `picked` (an index into `menu_items`) is "Open with…" on a card whose file can take it. For a host
    /// that opens files its own way (Scout's current card goes through its row's Open with), which then does it
    /// instead of calling `menu_picked`.
    pub fn picks_open_with(&self, picked: Option<usize>) -> bool {
        picked == Some(MENU_OPEN_WITH) && self.menu_items()[MENU_OPEN_WITH].1
    }

    /// Does the right-click menu's item `picked` (an index into `menu_items`; None when the menu was dismissed).
    /// Returns true when the file went to Windows' "Open with" dialog (`sill::launch::open_with`), so the host
    /// closes the card as it does after Open: a topmost card would otherwise cover the dialog. If Explorer then
    /// can't take it (at once, with every launch slot busy, or later), the card logs why and hands `failed` the
    /// sentence for the host's own late-failure path (Peep's and Stash's tray balloon), since the card has closed
    /// by then. A name Windows would shorten to a sibling's (`sill::launch::win32_unsafe_name`) is refused on the
    /// card's title row, and the card stays.
    pub fn menu_picked(&mut self, picked: Option<usize>, failed: impl FnOnce(&'static str) + Send + 'static) -> Result<bool> {
        let [(_, open_with), (_, reset)] = self.menu_items();
        match picked {
            Some(MENU_OPEN_WITH) if open_with => {
                let Some(file) = self.subject.file.clone() else { return Ok(false) };
                if sill::launch::win32_unsafe_name(&file) {
                    (self.log)(&format!("open with {}: refused, Win32 would shorten the name", file.display()));
                    return self.set_notice(sill::launch::UNSAFE_NAME_REFUSED).map(|()| false);
                }
                let (log, shown) = (self.log, file.display().to_string());
                sill::launch::open_with(&file, move |error| {
                    log(&format!("open with {shown}: {error}"));
                    failed(sill::launch::OPEN_FAILED);
                });
                Ok(true)
            }
            Some(MENU_RESET_SIZE) if reset => self.reset_size().map(|()| false),
            _ => Ok(false),
        }
    }

    /// Shows the card's right-click menu at screen pixel (x, y), owned by the card's own window, and does what was
    /// picked (`menu_picked`, whose answer it returns, with `failed` for a late Open with failure). For a card that
    /// takes the foreground (`Config::activates`); a menu on a window that isn't in front doesn't close when the
    /// user clicks elsewhere.
    pub fn show_menu(&mut self, x: i32, y: i32, failed: impl FnOnce(&'static str) + Send + 'static) -> Result<bool> {
        self.pending_click = None;
        self.cancel_pointer()?;
        let picked = window::popup_menu(self.hwnd, (x, y), sill::dropdown::Align::Left, &self.menu_items());
        self.menu_picked(picked, failed)
    }

    /// Opens a link the content handed over (`Content::take_link`, a Ctrl+click in the text viewer) through the
    /// desktop's Explorer. If Explorer can't take it, the launch thread notes it and wakes the card, which says
    /// `LINK_FAILED` on its title row; the log keeps the details.
    fn open_link(&self, url: &str) {
        let (log, window) = (self.log, self.hwnd.0 as isize);
        let shown = url.to_owned();
        sill::launch::open(Path::new(url), move |error| {
            log(&format!("open link {shown}: {error}"));
            link_failed(window);
        });
    }

    /// Drags the subject out of the card as a real shell drag; runs until the button is released.
    fn drag_out(&mut self) -> Result<()> {
        let Some(out) = self.subject.drag.clone() else { return Ok(()) };
        self.pressed = None;
        self.pending_click = None;
        self.content.cancel_pointer();
        // The shell's drag loop takes the mouse itself; this fails only if the capture was already gone.
        if let Err(error) = window::release_pointer() {
            (self.log)(&format!("pointer: couldn't release mouse capture for the drag: {error}"));
        }
        (self.around_drag)(true);
        let dropped = drag::drag(&out);
        (self.around_drag)(false);
        match dropped {
            Ok(_) => Ok(()),
            Err(error) => {
                (self.log)(&format!("drag {}: {error}", self.title.name()));
                self.set_notice("Couldn't drag")
            }
        }
    }

    pub(crate) fn pointer_down(&mut self, x: i32, y: i32) -> Result<()> {
        // A second independent click supersedes an uncommitted media-body click.
        self.pending_click = None;
        if self.note_pointer() {
            self.redraw()?;
        }
        if self.edit_pointer_down(x, y)? || self.trim_pointer_down(x, y)? {
            return Ok(());
        }
        let (dx, dy) = self.dips_at(x, y);
        if self.strip_pointer_down(x, y)? || self.info_pointer_down(dx, dy)? {
            return Ok(());
        }
        if let Some(kind) = self.grab_kind_at(x, y) {
            self.pressed = None;
            let (start, from, monitors) = (self.rect, self.home(), across::monitors());
            self.grab = Some(Grab { kind, down: (x, y), start, from, monitors, target: None, live: false });
            self.publish_zones();
            return Ok(());
        }
        self.pressed = self.content_point(x, y).map(|_| (x, y));
        let size = self.content_size();
        if let Some((cx, cy)) = self.content_point(x, y)
            && self.content.pointer_down(cx, cy, size)
        {
            self.redraw()?;
        }
        Ok(())
    }

    pub(crate) fn pointer_up(&mut self, x: i32, y: i32) -> Result<Reaction> {
        if self.editing.is_some() && self.edit_pointer_up(x, y)? || self.trim_pointer_up(x, y)? {
            return Ok(Reaction::None);
        }
        if let Some(reaction) = self.strip_pointer_up(x, y)? {
            return Ok(reaction);
        }
        let (dx, dy) = self.dips_at(x, y);
        if self.info_pointer_up(dx, dy)? {
            return Ok(Reaction::None);
        }
        if let Some(grab) = self.grab.as_mut() {
            // A move or resize takes the position it was released at; a file drag that hasn't started is just a click.
            if grab.kind != GrabKind::DragOut {
                grab.target = Some((x, y));
            }
            self.apply_grab()?;
            self.finish_grab();
            return Ok(Reaction::None);
        }
        let Some(pressed) = self.pressed.take() else { return Ok(Reaction::None) };
        let size = self.content_size();
        let Some((cx, cy)) = self.content_point(x, y) else {
            self.cancel_pointer()?;
            return Ok(Reaction::None);
        };
        let click = if self.full_screen && self.content.defer_click(cx, cy, size) {
            // A media click waits out the double-click time, so a double-click toggles full screen instead. A card
            // without full screen has no double-click meaning to wait for, so its clicks act at once.
            let down = self.content_point(pressed.0, pressed.1);
            let matched = down.is_some_and(|(dx, dy)| self.content.defer_click(dx, dy, size))
                && frame::within_drag(pressed, (x, y), window::drag_threshold());
            let changed = self.content.cancel_pointer();
            if matched {
                self.pending_click = Some(((cx, cy), Instant::now() + window::double_click_time()));
            }
            if changed { Click::Redraw } else { Click::None }
        } else {
            self.content.pointer_up(cx, cy, size)
        };
        if let Some(url) = self.content.take_link() {
            self.open_link(&url);
        }
        if click == Click::Redraw {
            self.redraw()?;
        }
        Ok(if click == Click::Open { Reaction::Open } else { Reaction::None })
    }

    pub(crate) fn cancel_pointer(&mut self) -> Result<()> {
        if self.edit_cancel()? || self.trim_cancel()? {
            return Ok(());
        }
        self.pressed = None;
        self.strip_cancel()?;
        self.info_cancel()?;
        self.finish_grab();
        // ReleaseCapture also sends this after a completed release; keep that release's delayed click.
        if self.content.cancel_pointer() {
            self.redraw()?;
        }
        Ok(())
    }

    pub(crate) fn double_click(&mut self, x: i32, y: i32) -> Result<()> {
        // While editing or trimming a double-click is two presses: it never fills the screen. Nor on File info's
        // flyout, whose Path row counts each press as a button does.
        let on_button = self.strip_hit(x, y).is_some() || self.on_info(x, y);
        if on_button || !self.full_screen || self.editing.is_some() || self.trimming.is_some() {
            // Buttons count every press, including Windows' second press of a double-click.
            return self.pointer_down(x, y);
        }
        self.pending_click = None;
        self.cancel_pointer()?;
        if !self.rect.contains(x, y) {
            return Ok(());
        }
        if let Some((cx, cy)) = self.content_point(x, y)
            && !self.content.double_click(cx, cy, self.content_size())
        {
            return Ok(());
        }
        self.toggle_full()
    }

    /// Takes the tooltip away, and the rest that would show it.
    pub(crate) fn forget_tip(&mut self) {
        self.tip = None;
        self.tip_rest = None;
    }

    /// Anything the user does with the card but move the pointer takes the tooltip away. A press also spends the
    /// tooltip of what it landed on: it stays away until the pointer leaves that target, as Windows' own tooltips
    /// do. Without that, the move Windows sends when the tooltip window goes (or the smallest jiggle) started the
    /// hover time again, and the tooltip came back over what the press opened (File info's flyout).
    pub(crate) fn input_hides_tip(&mut self, input: CardInput) {
        use CardInput::{DoubleClick, Hover, PointerDown};
        match input {
            Hover(_) => return,
            PointerDown(x, y) | DoubleClick(x, y) => {
                self.tip_spent = self.tip_target().map(|(target, _)| target).filter(|target| target.contains(x, y));
            }
            _ => {}
        }
        self.forget_tip();
    }

    /// Notes whether the pointer (at screen pixel `at`, None off the card) rests on something with a tooltip: an
    /// action button, or the title icon of a file that drags out. The tooltip shows once it has rested there for
    /// the system's hover time (`show_tip_if_due`) and goes when the pointer leaves. A target a press spent
    /// (`input_hides_tip`) shows none until the pointer has left it.
    pub(crate) fn update_tip(&mut self, at: Option<(i32, i32)>) {
        let under =
            at.zip(self.tip_target()).filter(|((x, y), (target, _))| target.contains(*x, *y)).map(|(_, (target, _))| target);
        if self.tip_spent.is_some() && self.tip_spent != under {
            self.tip_spent = None;
        }
        let resting = self.grab.is_none() && self.settle_at.is_none() && under.is_some() && self.tip_spent.is_none();
        if !resting {
            self.forget_tip();
        } else if self.tip_rest.is_none() {
            self.tip_rest = Some(Instant::now());
        }
    }

    /// What the tooltip would describe where the pointer is: a strip button (its name), a target of the content's own
    /// (the Contents list's pin), or the title icon of a file that drags out, as its rectangle in screen pixels and its
    /// words. File info has none while its flyout is open: the tooltip would sit over the flyout it names.
    fn tip_target(&self) -> Option<(crate::geometry::Px, &'static str)> {
        if self.editing.is_some() {
            return self.edit_tip();
        }
        if self.trimming.is_some() {
            return self.trim_tip();
        }
        if let Some(button) = self.strip_hover_px() {
            let flyout_open = self.info.is_some() && self.strip.hover == Some(crate::Action::Info);
            return (!flyout_open).then_some(button);
        }
        // The content's tip is there only while the pointer rests on its target; the title icon's always is.
        self.content_tip().or_else(|| self.drag_handle().map(|icon| (icon, crate::card::DRAG_TIP)))
    }

    /// The content's own tooltip where the pointer rests (`Content::tip`), in screen pixels.
    fn content_tip(&self) -> Option<(crate::geometry::Px, &'static str)> {
        let ([left, top, right, bottom], words) = self.content.tip(self.content_size(), self.activates)?;
        let s = self.layout.scale;
        let (x, y) = (self.rect.x, self.rect.y + frame::pixels(style::HEADER_H, s));
        let px = |dips: f32| frame::pixels(dips, s);
        Some((crate::geometry::Px { x: x + px(left), y: y + px(top), w: px(right) - px(left), h: px(bottom) - px(top) }, words))
    }

    /// When the tooltip is due, while the pointer rests on the icon and it isn't shown yet.
    pub(crate) fn tip_due(&self) -> Option<Instant> {
        self.tip_rest.filter(|_| self.tip.is_none()).map(|since| since + sill::tip::hover_delay())
    }

    /// Shows the tooltip under the button or title icon once the pointer has rested on it long enough, and rewords
    /// a shown one whose target now says something else (a clip that ended under a still pointer on Pause reads
    /// Play), as Windows' own tooltips follow their control's label. A card that began to move or resize meanwhile
    /// loses it.
    pub(crate) fn show_tip_if_due(&mut self, now: Instant) {
        if self.grab.is_some() || self.settle_at.is_some() || self.close_at.is_some() {
            return self.forget_tip();
        }
        let Some((target, words)) = self.tip_target() else { return };
        let anchor = sill::tip::Area { x: target.x, y: target.y, w: target.w, h: target.h };
        // The target's own monitor: a card may lie across two.
        let work = sill::tip::work_area(anchor);
        if let Some(tip) = &self.tip {
            if words == self.tip_words {
                return;
            }
            match tip.show(words, anchor, work, sill::tip::Side::Below) {
                Ok(()) => self.tip_words = words,
                Err(error) => {
                    (self.log)(&format!("card: couldn't reword the tooltip: {error}"));
                    self.forget_tip();
                }
            }
            return;
        }
        let Some(due) = self.tip_due() else { return };
        if now < due {
            return;
        }
        let scale = f64::from(self.layout.scale);
        let shown =
            sill::tip::Tip::new(crate::card::TIP_CLASS, scale, &self.tree.compositor, &self.tree.device).and_then(|tip| {
                // Below the target, over the card; above only when the screen's edge leaves no room below.
                tip.show(words, anchor, work, sill::tip::Side::Below)?;
                Ok(tip)
            });
        match shown {
            Ok(tip) => {
                self.tip = Some(tip);
                self.tip_words = words;
            }
            Err(error) => {
                (self.log)(&format!("card: no tooltip: {error}"));
                // Not asked for again until the pointer has left the icon and come back.
                self.tip_rest = None;
            }
        }
    }

    pub(crate) fn hover(&mut self, at: Option<(i32, i32)>) -> Result<()> {
        if self.edit_hover(at)? || self.trim_hover(at)? {
            return Ok(());
        }
        if self.grab.is_none() {
            self.strip_hover(at)?;
            self.info_hover(at)?;
        }
        self.update_tip(at);
        if let Some(grab) = self.grab.as_mut() {
            // The card follows the pointer in `tick`; the content under it sees nothing meanwhile.
            if at.is_some() {
                grab.target = at;
            }
            return Ok(());
        }
        let size = self.content_size();
        let point = at.and_then(|(x, y)| self.content_point(x, y));
        if point.is_none() {
            // Off the content, its cursor no longer applies (`window.rs`, WM_SETCURSOR).
            peep_viewer::cursor::forget();
        }
        if self.content.hover(point, size) {
            self.redraw()?;
        }
        // Again, now the content knows where the pointer is: its own tooltip follows its hover (`content_tip`).
        self.update_tip(at);
        Ok(())
    }

    /// Ctrl went down or up in the card's own window, or the card lost focus (`false`).
    pub(crate) fn ctrl_changed(&mut self, ctrl: bool) -> Result<()> {
        if self.content.modifiers_changed(ctrl) {
            self.redraw()?;
        }
        Ok(())
    }

    pub(crate) fn wheel(&mut self, notches: f32) -> Result<()> {
        if self.trim_wheel(notches)? {
            return Ok(());
        }
        let size = self.content_size();
        if self.content.wheel(notches, size) {
            self.redraw()?;
        }
        Ok(())
    }

    /// A navigation key for the content: zoom, scroll, page.
    pub fn key(&mut self, key: NavKey) -> Result<()> {
        let kind = match key {
            NavKey::PageUp | NavKey::PageDown | NavKey::Home | NavKey::End => Some(crate::timed::PAGE),
            NavKey::ZoomIn | NavKey::ZoomOut | NavKey::ZoomFit => Some(crate::timed::ZOOM),
            _ => None,
        };
        if let Some(kind) = kind {
            sill::latency::expect(kind);
        }
        let size = self.content_size();
        if self.content.key(key, size) {
            self.redraw()?;
        }
        if let Some(kind) = kind {
            // A key that changed nothing (Page Down on the last page) has no frame to time.
            sill::latency::cancel(kind);
        }
        Ok(())
    }

    /// Offers a key press to the content's own text field (the find box; Ctrl+F opens it). True if the content
    /// used it, so the host's own meaning of the key (Esc closing the card) waits until the box is closed.
    pub fn handle_key(&mut self, key: Key) -> Result<bool> {
        if self.editing.is_some() {
            return self.edit_key(key);
        }
        if self.trimming.is_some() {
            return self.trim_key(key);
        }
        if !self.offers_typing(key.ctrl) {
            return Ok(false);
        }
        let size = self.content_size();
        let Some(redraw) = self.content.handle_key(key, size) else { return Ok(false) };
        if redraw {
            self.redraw()?;
        }
        Ok(true)
    }

    /// Whether a key (with Ctrl or not) or a typed character (`ctrl` false) goes to the content (`offers_typing`).
    fn offers_typing(&self, ctrl: bool) -> bool {
        offers_typing(self.activates, ctrl, self.content.has_text_field())
    }

    /// A typed character for the content's text field. True if a field was open and took it.
    pub fn type_char(&mut self, ch: char) -> Result<bool> {
        if self.editing.is_some() {
            return self.edit_char(ch);
        }
        if self.trimming.is_some() {
            // Trim mode's keys are `handle_key`'s; typing does nothing.
            return Ok(true);
        }
        if !self.offers_typing(false) {
            return Ok(false);
        }
        let size = self.content_size();
        let Some(redraw) = self.content.type_char(ch, size) else { return Ok(false) };
        if redraw {
            self.redraw()?;
        }
        Ok(true)
    }

    /// The content's own text field (a find box) has the card's typing, so the host's field draws no caret.
    pub fn has_text_field(&self) -> bool {
        self.editing.is_none() && self.content.has_text_field()
    }

    /// The user went back to the host's own text field (a click in Scout's search box): the content's text field
    /// lets go, as Esc in it would (the find box closes; a PDF's typed page number clears), so the keys typed next
    /// are the host's. Nothing while editing, where Esc would ask to discard the marks. True when something closed.
    pub fn leave_text_field(&mut self) -> Result<bool> {
        if self.editing.is_some() {
            return Ok(false);
        }
        let size = self.content_size();
        let esc = Key { vk: windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE.0, ctrl: false, shift: false, repeat: false };
        let Some(redraw) = self.content.handle_key(esc, size) else { return Ok(false) };
        if redraw {
            self.redraw()?;
        }
        Ok(true)
    }

    /// Opens the content's find box (its Ctrl+F) holding `phrase`, drawing once at the end rather than after every
    /// character: a card opened at a search match (Scout's content rows) does this while its open motion runs, and a
    /// draw per character stalled the motion. False when the content has no find box (an image, say).
    pub fn open_find_with(&mut self, phrase: &str) -> Result<bool> {
        let size = self.content_size();
        let open_find = Key { vk: VK_F.0, ctrl: true, shift: false, repeat: false };
        if self.content.handle_key(open_find, size).is_none() {
            return Ok(false);
        }
        for ch in phrase.chars() {
            let _ = self.content.type_char(ch, size);
        }
        self.redraw()?;
        Ok(true)
    }
}

/// Runs `handle` under a measure of `kind` from the input the window procedure stamped: a frame drawn while it runs
/// ends the measure, and one that drew nothing drops it.
fn timed_input<R>(kind: sill::latency::Kind, handle: impl FnOnce() -> R) -> R {
    sill::latency::expect(kind);
    let result = handle();
    sill::latency::cancel(kind);
    result
}

/// Whether a key goes to the content. A card that never takes the keyboard (`activates` false: Scout's and Stash's,
/// and Peep's over a file dialog) gets its keys forwarded from the host's own search box, so they are the host's
/// typing unless the content's find box is open (`find_open`): otherwise a PDF would take a typed digit as a page
/// number, Backspace as Back, and T as its Contents. Ctrl chords (Ctrl+F opens the find box) always go through.
fn offers_typing(activates: bool, ctrl: bool, find_open: bool) -> bool {
    activates || ctrl || find_open
}

#[cfg(test)]
mod tests {
    use super::offers_typing;

    #[test]
    fn plain_typing_stays_with_a_host_that_keeps_the_keyboard_until_the_find_box_opens() {
        // Peep's card has the keyboard: every key is offered.
        assert!(offers_typing(true, false, false));
        // Scout and Stash: plain keys stay in their search box, Ctrl+F still reaches the content, and once its find
        // box is open the typing is the box's.
        assert!(!offers_typing(false, false, false));
        assert!(offers_typing(false, true, false));
        assert!(offers_typing(false, false, true));
    }
}
