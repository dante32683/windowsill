//! Where a card goes and how big it may be (`Layout`), and the placement rules the hosts share: centered on the work
//! area (Peep, and Stash when the screen has no room beside its panel) or beside a host window, on the side with more
//! room (Scout's popup, Stash's panel). Everything here is pure arithmetic in screen pixels, except `Monitor`.

use crate::frame::Edges;
use peep_viewer::{Size, style};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{GetDesktopWindow, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN},
    },
};

/// Windows expresses logical dimensions at 96 DPI.
const LOGICAL_DPI: f32 = 96.0;

/// Top-left, in screen pixels, of a card `w` by `h` pixels at rest.
pub type Origin = Box<dyn Fn(i32, i32) -> (i32, i32)>;

/// Where the card may go and how big it may be. The card asks `origin` again whenever its size changes, so it
/// must be pure.
pub struct Layout {
    /// The monitor the card is on, in screen pixels, which full screen fills. A drag to another one changes it
    /// (`on`).
    pub monitor: RECT,
    /// That monitor's work area.
    pub work: RECT,
    /// Physical pixels per DIP.
    pub scale: f32,
    /// The most the whole card (title row included) may fill when it fits its content, in DIPs.
    pub room: Size,
    /// The host's own limit on `room`, in DIPs, on any monitor; None for a card limited by the screen alone.
    pub max_room: Option<Size>,
    /// Where a resize or move may take the card.
    pub bounds: RECT,
    /// The edges the pointer may drag to resize the card (`Edges::NONE` for none).
    pub resize: Edges,
    /// Whether dragging the title row moves the card. A moved card keeps its center for the next content.
    pub movable: bool,
    /// Where a card of a given pixel size rests.
    pub origin: Origin,
}

impl Layout {
    /// Whether the card moves by its title row, to other monitors too, and resizes from every edge (`free`'s rules).
    pub fn is_free(&self) -> bool {
        self.movable && self.resize == Edges::ALL && self.bounds == self.work
    }

    /// This layout with the card released from its host: movable by its title row, resizable from every edge, and
    /// bounded by the work area (`free`'s rules), where the card `at` (screen pixels) is now. Nothing moves or
    /// resizes by itself: the origin of any later layout is the middle of `at`, which is where a card the user moved
    /// stays (`Card::free_layout`). The room is kept, so content fits as it did.
    pub fn freed(&self, at: RECT) -> Layout {
        let center = ((at.left + at.right) / 2, (at.top + at.bottom) / 2);
        Layout {
            monitor: self.monitor,
            work: self.work,
            scale: self.scale,
            room: self.room,
            max_room: self.max_room,
            bounds: self.work,
            resize: Edges::ALL,
            movable: true,
            origin: Box::new(move |w, h| (center.0 - w / 2, center.1 - h / 2)),
        }
    }

    /// The layout of this card once the user has dragged it onto `monitor`: `free`'s there, no bigger than the host's
    /// own limit.
    pub fn on(&self, monitor: Monitor) -> Layout {
        let free = free(monitor);
        let room = self.max_room.map_or(free.room, |max| Size { w: free.room.w.min(max.w), h: free.room.h.min(max.h) });
        Layout { room, max_room: self.max_room, ..free }
    }
}

/// A monitor's bounds, work area, and scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Monitor {
    pub monitor: RECT,
    pub work: RECT,
    pub scale: f32,
}

impl Monitor {
    /// The monitor `window` is on (the primary one for None).
    pub fn near(window: Option<HWND>) -> Monitor {
        // SAFETY: MonitorFromWindow takes any window handle and falls back to the nearest monitor.
        Monitor::of(unsafe { MonitorFromWindow(window.unwrap_or(GetDesktopWindow()), MONITOR_DEFAULTTONEAREST) })
    }

    /// The monitor at (or nearest to) `point`.
    pub fn at(point: POINT) -> Monitor {
        // SAFETY: MonitorFromPoint takes any point and falls back to the nearest monitor.
        Monitor::of(unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) })
    }

    pub(crate) fn of(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Monitor {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (mut dpi_x, mut dpi_y) = (LOGICAL_DPI as u32, LOGICAL_DPI as u32);
        // SAFETY: both calls fill in the live outputs passed to them.
        let (queried, dpi) = unsafe {
            (GetMonitorInfoW(monitor, &mut info).as_bool(), GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y))
        };
        // 96 DPI stays a usable scale when Windows can't report this monitor's DPI.
        let scale = if dpi.is_ok() && dpi_x != 0 { dpi_x as f32 / LOGICAL_DPI } else { 1.0 };
        if queried && valid(info.rcMonitor) && valid(info.rcWork) {
            return Monitor { monitor: info.rcMonitor, work: info.rcWork, scale };
        }
        // A disconnected monitor can fail this query. Use the primary display instead of zero bounds.
        // SAFETY: plain metric queries.
        let primary = unsafe {
            RECT { left: 0, top: 0, right: GetSystemMetrics(SM_CXSCREEN).max(1), bottom: GetSystemMetrics(SM_CYSCREEN).max(1) }
        };
        Monitor { monitor: primary, work: primary, scale }
    }
}

fn valid(rect: RECT) -> bool {
    rect.right > rect.left && rect.bottom > rect.top
}

/// The work area less `margin` DIPs on every side, never inside out.
fn inset(work: RECT, margin: f32, scale: f32) -> RECT {
    let m = (margin * scale).round() as i32;
    let r = RECT { left: work.left + m, top: work.top + m, right: work.right - m, bottom: work.bottom - m };
    if valid(r) { r } else { work }
}

/// Peep's card: centered on the work area, as big as `style::ROOM` of it, resized from any edge, and moved by its
/// title row.
pub fn free(monitor: Monitor) -> Layout {
    let Monitor { monitor, work, scale } = monitor;
    let (ww, wh) = ((work.right - work.left) as f32, (work.bottom - work.top) as f32);
    Layout {
        monitor,
        work,
        scale,
        room: Size { w: (ww * style::ROOM / scale).max(1.0), h: (wh * style::ROOM / scale).max(1.0) },
        max_room: None,
        bounds: work,
        resize: Edges::ALL,
        movable: true,
        origin: Box::new(move |w, h| crate::geometry::centered(work, w, h)),
    }
}

/// Clear space between a kept card and a new card beside it, and the narrowest new card worth placing there, in
/// DIPs. Narrower than that, the new card is centered over the kept one instead.
const KEPT_GAP: f32 = 12.0;
const KEPT_MIN_WIDTH: f32 = 320.0;

/// Peep's card while a kept card (`kept`, screen pixels) is on its monitor: beside it on the side with more room,
/// so the two can be compared (`docs/actions.md`, Keep on top), and otherwise as `free`, below the kept card's title
/// row where it would cover it (`free_below`). It still resizes from any edge and moves by its title row; only where
/// it rests and how big it fits change.
pub fn free_beside(monitor: Monitor, kept: RECT) -> Layout {
    let on_monitor = kept.left < monitor.work.right
        && kept.right > monitor.work.left
        && kept.top < monitor.work.bottom
        && kept.bottom > monitor.work.top;
    let free = free(monitor);
    if !on_monitor {
        return free;
    }
    let beside = Beside {
        monitor: monitor.monitor,
        work: monitor.work,
        host: kept,
        scale: monitor.scale,
        chosen: None,
        spacing: Spacing {
            gap: KEPT_GAP,
            side_margin: KEPT_GAP,
            vertical_margin: KEPT_GAP,
            max_room: free.room,
            min_width: KEPT_MIN_WIDTH,
        },
    };
    match beside.layout() {
        Some(layout) => Layout { bounds: monitor.work, resize: Edges::ALL, movable: true, max_room: None, ..layout },
        None => free_below(free, kept),
    }
}

/// `free` over a kept card that leaves no side wide enough: still centered, but a card that would cover the kept
/// card's title row rests below it (`below_title_row`), and fits the height left there when the title row is in the
/// upper half, where a centered card covers it. Plain `free` when less than `KEPT_MIN_WIDTH` of height is left.
fn free_below(free: Layout, kept: RECT) -> Layout {
    let (work, scale) = (free.work, free.scale);
    let below = below_title_row(kept, KEPT_GAP, scale);
    let left_h = (work.bottom - below) as f32 / scale - KEPT_GAP;
    if left_h < KEPT_MIN_WIDTH {
        return free;
    }
    let room = if kept.top < (work.top + work.bottom) / 2 { Size { h: free.room.h.min(left_h), ..free.room } } else { free.room };
    let origin = move |w: i32, h: i32| {
        let (x, y) = crate::geometry::centered(work, w, h);
        let covers_title_row = x < kept.right && x + w > kept.left && y < below && y + h > kept.top;
        (x, if covers_title_row { y.max(below) } else { y })
    };
    Layout { room, origin: Box::new(origin), ..free }
}

/// A card centered on the work area inside `margin` DIPs, at most `max_room`, resized from any edge but never moved
/// (Stash's card when its panel leaves no room beside it).
pub fn centered(monitor: Monitor, margin: f32, max_room: Size) -> Layout {
    let Monitor { monitor, work, scale } = monitor;
    let inner = inset(work, margin, scale);
    let room = Size {
        w: ((inner.right - inner.left) as f32 / scale).min(max_room.w),
        h: ((inner.bottom - inner.top) as f32 / scale).min(max_room.h),
    };
    Layout {
        monitor,
        work,
        scale,
        room,
        max_room: Some(max_room),
        bounds: inner,
        resize: Edges::ALL,
        movable: false,
        origin: Box::new(move |w, h| crate::geometry::centered(work, w, h)),
    }
}

/// A host's spacing around a card that sits beside its window, in DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spacing {
    /// Clear space between the host's window and the card.
    pub gap: f32,
    /// Clear space between the card and the work area's left and right edges.
    pub side_margin: f32,
    /// Clear space between the card and the work area's top and bottom edges.
    pub vertical_margin: f32,
    /// The largest card the host wants.
    pub max_room: Size,
    /// A card narrower than this isn't worth showing; the screen has no room beside the host.
    pub min_width: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Where a card beside a host goes while it stays open (`Beside::avoiding`, then `Beside::choice`): the host keeps
/// it through its slide and the card's resizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub side: Side,
    /// The highest the card may rest, in screen pixels (`below_title_row`): set when no side clears a kept card, so
    /// the new card opens over it below its title row.
    pub below: Option<i32>,
}

/// The top of a card that has to open over the kept card `kept` (no side clears it): below the kept card's title
/// row and `gap` DIPs more, as Windows cascades a new window below another's title bar. The kept card's pin, Fold,
/// and Close stay in view and take their own clicks, and the person can fold or close it to see the new one whole.
fn below_title_row(kept: RECT, gap: f32, scale: f32) -> i32 {
    kept.top + ((style::HEADER_H + gap) * scale).round() as i32
}

/// A card beside the host's window (`host`), on the side with more room, centered on the window's height, inside
/// the work area. All rectangles are physical pixels on one monitor.
#[derive(Clone, Copy, Debug)]
pub struct Beside {
    pub monitor: RECT,
    pub work: RECT,
    pub host: RECT,
    pub scale: f32,
    pub spacing: Spacing,
    /// The host's choice (`avoiding`), retained through its slide and subsequent card resizes; None takes the side
    /// with more room.
    pub chosen: Option<Choice>,
}

impl Beside {
    fn px(&self, dips: f32) -> i32 {
        (dips * self.scale).round() as i32
    }

    pub fn side(&self) -> Side {
        if let Some(chosen) = self.chosen {
            return chosen.side;
        }
        if self.work.right - self.host.right >= self.host.left - self.work.left { Side::Right } else { Side::Left }
    }

    /// The side, and how high the card may rest, for the host to keep (`chosen`).
    pub fn choice(&self) -> Choice {
        Choice { side: self.side(), below: self.below() }
    }

    fn below(&self) -> Option<i32> {
        self.chosen.and_then(|chosen| chosen.below)
    }

    /// Prefer the side opposite the most recently kept card when it has usable room here. Without that room the card
    /// keeps the side with more room, and when the kept card is on that side the card opens below the kept card's
    /// title row (`below_title_row`), if that still leaves it `min_width` of height; otherwise over it.
    /// A card on another monitor or away from the host's height does not affect placement.
    pub fn avoiding(mut self, kept: Option<RECT>) -> Self {
        if let Some(kept) = kept
            && kept.right > self.work.left
            && kept.left < self.work.right
            && kept.bottom > self.host.top
            && kept.top < self.host.bottom
        {
            let normal = self.side();
            let kept_on_right = kept.left + kept.right >= self.host.left + self.host.right;
            let opposite = if kept_on_right { Side::Left } else { Side::Right };
            self.chosen = Some(Choice { side: opposite, below: None });
            if self.room().is_none() {
                self.chosen = Some(Choice { side: normal, below: None });
                if normal != opposite {
                    let below = below_title_row(kept, self.spacing.gap, self.scale);
                    let cascaded = Beside { chosen: Some(Choice { side: normal, below: Some(below) }), ..self };
                    if cascaded.room().is_some_and(|room| room.h >= self.spacing.min_width) {
                        self = cascaded;
                    }
                }
            }
        }
        self
    }

    /// The highest the card may rest, in screen pixels: inside the vertical margin, and below `chosen`'s `below`.
    fn top(&self) -> i32 {
        let margin = self.work.top + self.px(self.spacing.vertical_margin);
        self.below().map_or(margin, |below| below.max(margin))
    }

    /// The most the card may use, in DIPs, or None when the side with more room has less than `min_width`.
    pub fn room(&self) -> Option<Size> {
        let space = match self.side() {
            Side::Right => self.work.right - self.host.right,
            Side::Left => self.host.left - self.work.left,
        };
        let s = &self.spacing;
        let w = (space as f32 / self.scale - s.gap - s.side_margin).min(s.max_room.w);
        // Below a kept card's title row (`top`), the card loses the height above that.
        let lost = (self.top() - (self.work.top + self.px(s.vertical_margin))) as f32 / self.scale;
        let h = ((self.work.bottom - self.work.top) as f32 / self.scale - 2.0 * s.vertical_margin - lost).min(s.max_room.h);
        (w >= s.min_width && h > 0.0).then_some(Size { w, h })
    }

    /// The widest card the screen allows beside the host's window at its resting position, in pixels (0 or less
    /// when none fits).
    fn widest_card(&self) -> i32 {
        let s = &self.spacing;
        (self.work_w() - self.host_w() - self.px(s.gap) - 2 * self.px(s.side_margin)).min(self.px(s.max_room.w))
    }

    /// The most the host's window ever moves sideways for a card, in pixels (negative is left): until the window and
    /// the widest card the screen allows sit centered together. The card is laid out against the room this leaves,
    /// then `shift_for` slides the window back as far as the card actually shown allows. Call it on the window's
    /// resting position before any shift.
    pub fn room_shift(&self) -> i32 {
        self.centering_shift(self.widest_card())
    }

    /// How far the host's window moves sideways for a card `card_w` pixels wide: until the window and that card sit
    /// centered together, never past `room_shift`, and never back from `already`, the shift the window has now. A
    /// narrower card after a wider one keeps the window where it is; a wider one slides it further. Call it on the
    /// window's resting position.
    fn shift_for(&self, card_w: i32, already: i32) -> i32 {
        let shift = self.centering_shift(card_w.min(self.widest_card()));
        if shift.abs() > already.abs() { shift } else { already }
    }

    /// The shift that centers the host and a card `card` pixels wide (with the gap between), only ever away from the
    /// card's side, so the card's room grows and never shrinks.
    fn centering_shift(&self, card: i32) -> i32 {
        if card <= 0 {
            return 0;
        }
        let gap = self.px(self.spacing.gap);
        let pair_left = self.work.left + (self.work_w() - (self.host_w() + gap + card)) / 2;
        match self.side() {
            Side::Right => (pair_left - self.host.left).min(0),
            Side::Left => (pair_left + card + gap - self.host.left).max(0),
        }
    }

    fn host_w(&self) -> i32 {
        self.host.right - self.host.left
    }

    fn work_w(&self) -> i32 {
        self.work.right - self.work.left
    }

    /// Top-left of a card `w` by `h` pixels.
    pub fn origin(&self, w: i32, h: i32) -> (i32, i32) {
        let gap = self.px(self.spacing.gap);
        let x = match self.side() {
            Side::Right => self.host.right + gap,
            Side::Left => self.host.left - gap - w,
        };
        let margin = self.px(self.spacing.vertical_margin);
        let center = (self.host.top + self.host.bottom) / 2;
        let y = (center - h / 2).min(self.work.bottom - margin - h).max(self.top());
        (x, y)
    }

    /// Where a resize may take the card: its side of the host's window past the gap, inside the margins. It never
    /// reaches the window, so a resized card can't cover the list, nor a kept card's title row it opened below (`top`).
    pub fn bounds(&self) -> RECT {
        let (gap, side, vertical) =
            (self.px(self.spacing.gap), self.px(self.spacing.side_margin), self.px(self.spacing.vertical_margin));
        let (left, right) = match self.side() {
            Side::Right => (self.host.right + gap, self.work.right - side),
            Side::Left => (self.work.left + side, self.host.left - gap),
        };
        RECT { left, top: self.top(), right: right.max(left), bottom: self.work.bottom - vertical }
    }

    /// The edges a resize may drag: all but the one facing the host's window, so the card stays anchored to it.
    pub fn resize_edges(&self) -> Edges {
        match self.side() {
            Side::Right => Edges { left: false, ..Edges::ALL },
            Side::Left => Edges { right: false, ..Edges::ALL },
        }
    }

    /// This placement with the host's window moved `shift` pixels sideways.
    pub fn shifted(mut self, shift: i32) -> Beside {
        self.host.left += shift;
        self.host.right += shift;
        self
    }

    /// The layout a card is first opened or stepped with: beside the window moved as far as it ever moves
    /// (`room_shift`), which is the most room this screen gives. None when no side has room. Call it on the window's
    /// resting position.
    pub fn widest_layout(self) -> Option<Layout> {
        self.shifted(self.room_shift()).layout()
    }

    /// How far the window moves for a card `card_w` pixels wide (`shift_for`: never back from `already`, the shift
    /// it has now), and the card's layout there, against the room of `widest_layout` so the move doesn't change the
    /// card's size. None when no side has room. Call it on the window's resting position.
    ///
    /// The layout comes from the widest room even when the room at the smaller shift is under `min_width` (a skinny
    /// card on a screen little wider than the host), so the card always follows the window.
    pub fn slide(self, card_w: i32, already: i32) -> Option<Slide> {
        let room = self.shifted(self.room_shift()).room()?;
        let shift = self.shift_for(card_w, already);
        Some(Slide { shift, layout: self.shifted(shift).layout_in(room) })
    }

    /// The card's layout here, or None when there is no room beside the host.
    pub fn layout(self) -> Option<Layout> {
        let room = self.room()?;
        Some(self.layout_in(room))
    }

    /// The card's layout here for a card laid out against `room`.
    fn layout_in(self, room: Size) -> Layout {
        Layout {
            monitor: self.monitor,
            work: self.work,
            scale: self.scale,
            room,
            max_room: Some(self.spacing.max_room),
            bounds: self.bounds(),
            resize: self.resize_edges(),
            movable: false,
            origin: Box::new(move |w, h| self.origin(w, h)),
        }
    }
}

/// Where the host's window goes for a card, and the card's layout beside it there (`Beside::slide`).
pub struct Slide {
    /// The window's sideways move from its resting position, in pixels (negative is left).
    pub shift: i32,
    /// The card's layout beside the window at `shift`, with the room of `Beside::widest_layout`, so the move
    /// doesn't change the card's size.
    pub layout: Layout,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frame, geometry::Px};

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    /// Scout's spacing (`apps/scout/src/ui/preview.rs`).
    const SCOUT: Spacing =
        Spacing { gap: 12.0, side_margin: 12.0, vertical_margin: 40.0, max_room: Size { w: 900.0, h: 800.0 }, min_width: 240.0 };
    /// Stash's spacing (`apps/stash/src/preview.rs`).
    const STASH: Spacing =
        Spacing { gap: 12.0, side_margin: 12.0, vertical_margin: 40.0, max_room: Size { w: 1100.0, h: 800.0 }, min_width: 240.0 };

    /// A host window of `w` by `h` DIPs centered on `work`, at `scale`.
    fn centered_host(work: RECT, (w, h): (f32, f32), scale: f32, spacing: Spacing) -> Beside {
        let (w, h) = ((w * scale).round() as i32, (h * scale).round() as i32);
        let left = work.left + ((work.right - work.left) - w) / 2;
        let top = work.top + ((work.bottom - work.top) - h) / 2;
        Beside { monitor: work, work, host: RECT { left, top, right: left + w, bottom: top + h }, scale, spacing, chosen: None }
    }

    fn monitor(work: RECT) -> Monitor {
        Monitor { monitor: work, work, scale: 1.0 }
    }

    #[test]
    fn a_freed_layout_moves_and_resizes_anywhere_on_its_monitor_and_keeps_the_cards_place() {
        let beside = centered_host(WORK, (680.0, 530.0), 1.0, SCOUT);
        let docked = beside.widest_layout().unwrap();
        assert!(!docked.movable && docked.resize != Edges::ALL && docked.bounds != WORK && !docked.is_free());
        let card = RECT { left: 1300, top: 250, right: 1900, bottom: 800 };
        let freed = docked.freed(card);
        assert!(freed.movable && freed.resize == Edges::ALL && freed.bounds == WORK && freed.is_free());
        assert_eq!(
            (freed.monitor, freed.work, freed.scale, freed.room),
            (docked.monitor, docked.work, docked.scale, docked.room)
        );
        // The card's own size rests exactly where it is, and another size keeps its middle.
        assert_eq!((freed.origin)(600, 550), (1300, 250));
        assert_eq!((freed.origin)(400, 350), (1400, 350));
    }

    #[test]
    fn a_card_dragged_to_another_monitor_takes_that_ones_room_within_the_hosts_limit() {
        let small = free(monitor(WORK));
        let big = Monitor { scale: 1.5, ..monitor(RECT { left: -3840, top: -200, right: 0, bottom: 1960 }) };
        let moved = small.on(big);
        assert!(moved.is_free());
        assert_eq!((moved.monitor, moved.work, moved.scale, moved.room), (big.monitor, big.work, 1.5, free(big).room));
        // A card Scout has let go of never outgrows Scout's largest, there or back.
        let kept = centered_host(WORK, (680.0, 530.0), 1.0, SCOUT).widest_layout().unwrap().freed(WORK);
        assert_eq!(kept.on(big).room, SCOUT.max_room);
        assert_eq!(kept.on(big).on(monitor(WORK)).max_room, Some(SCOUT.max_room));
    }

    #[test]
    fn a_centered_fallback_card_frees_too() {
        let centered = centered(monitor(WORK), 40.0, Size { w: 1100.0, h: 800.0 });
        assert!(!centered.is_free());
        assert!(centered.freed(RECT { left: 400, top: 200, right: 1200, bottom: 700 }).is_free());
        // Peep's layout and a card laid out beside a kept one are free already.
        assert!(free(monitor(WORK)).is_free());
        assert!(free_beside(monitor(WORK), RECT { left: 100, top: 200, right: 800, bottom: 700 }).is_free());
    }

    #[test]
    fn a_new_peep_card_rests_beside_a_kept_one_with_room() {
        // A kept card in the left half: the new one goes right of it, fits that side, and still moves and resizes.
        let kept = RECT { left: 100, top: 200, right: 800, bottom: 700 };
        let layout = free_beside(monitor(WORK), kept);
        let (x, _) = (layout.origin)(500, 400);
        assert_eq!(x, kept.right + KEPT_GAP as i32);
        assert_eq!(layout.room.w, (WORK.right - kept.right) as f32 - 2.0 * KEPT_GAP);
        assert!(layout.movable && layout.resize == Edges::ALL && layout.bounds == WORK);
    }

    #[test]
    fn a_new_peep_card_is_centered_when_the_kept_one_leaves_no_room_or_is_elsewhere() {
        let centered = |layout: Layout| (layout.origin)(400, 300) == crate::geometry::centered(WORK, 400, 300);
        // Nearly the whole width, as a big kept picture on a 1920-pixel screen.
        assert!(centered(free_beside(monitor(WORK), RECT { left: 130, top: 80, right: 1790, bottom: 950 })));
        // On another monitor.
        assert!(centered(free_beside(monitor(WORK), RECT { left: 2000, top: 0, right: 2600, bottom: 500 })));
    }

    #[test]
    fn a_new_peep_card_that_would_cover_a_kept_ones_title_row_rests_below_it() {
        // A wide kept card whose title row (560 to 608 with the gap) a centered 400 by 300 card (y 390) would cover.
        let kept = RECT { left: 130, top: 560, right: 1790, bottom: 1000 };
        let layout = free_beside(monitor(WORK), kept);
        let (x, y) = (layout.origin)(400, 300);
        assert_eq!((x, y), (crate::geometry::centered(WORK, 400, 300).0, 608));
        // The title row is in the lower half: the room stays the screen's.
        assert_eq!(layout.room, free(monitor(WORK)).room);
        // In the upper half, the room is what is left below the row.
        let high = free_beside(monitor(WORK), RECT { top: 300, ..kept });
        assert_eq!(high.room.h, (WORK.bottom - 348) as f32 - KEPT_GAP);
        assert_eq!((high.origin)(400, 600).1, 348);
        // Too little height below it: centered over it, as before.
        let low = free_beside(monitor(WORK), RECT { top: WORK.bottom - 48 - 300, ..kept });
        assert_eq!((low.origin)(400, 300), crate::geometry::centered(WORK, 400, 300));
    }

    #[test]
    fn a_kept_card_selects_the_other_side_and_keeps_it_through_the_slide() {
        for spacing in [SCOUT, STASH] {
            let rest = centered_host(WORK, (680.0, 530.0), 1.0, spacing);
            for kept_right in [false, true] {
                let kept = if kept_right {
                    RECT { left: rest.host.right + 12, right: 1900, top: 200, bottom: 800 }
                } else {
                    RECT { left: 20, right: rest.host.left - 12, top: 200, bottom: 800 }
                };
                let chosen = rest.avoiding(Some(kept));
                assert_eq!(chosen.side(), if kept_right { Side::Left } else { Side::Right });
                let shift = chosen.shift_for(300, 0);
                assert_eq!(shift.signum(), if kept_right { 1 } else { -1 });
                assert!(shift.abs() < chosen.room_shift().abs());
                let moved = furthest(chosen);
                assert_eq!(moved.side(), chosen.side());
                assert!(moved.layout().is_some());
                let (x, _) = moved.origin(300, 300);
                if kept_right {
                    assert!(x + 300 < moved.host.left);
                } else {
                    assert!(x > moved.host.right);
                }
            }
        }
    }

    #[test]
    fn a_kept_card_without_room_opposite_keeps_the_normal_side() {
        let rest = stash_panel(100, 200, 1.0);
        let kept = RECT { left: 540, top: 200, right: 1500, bottom: 700 };
        assert_eq!(rest.avoiding(Some(kept)).side(), Side::Right);
        // Unrelated cards and no kept card preserve ordinary placement.
        assert_eq!(rest.avoiding(None).side(), rest.side());
        assert_eq!(rest.avoiding(Some(RECT { left: -1000, right: -100, ..kept })).side(), rest.side());
        assert_eq!(rest.avoiding(Some(RECT { top: 900, bottom: 1000, ..kept })).side(), rest.side());
        // None of those open below anything.
        assert_eq!(rest.avoiding(None).choice().below, None);
        assert_eq!(rest.avoiding(Some(RECT { top: 900, bottom: 1000, ..kept })).choice().below, None);
    }

    #[test]
    fn a_card_that_has_to_cover_a_kept_one_opens_below_its_title_row() {
        for scale in [1.0, 1.5] {
            let rest = stash_panel(100, 200, scale);
            let kept = RECT { left: rest.host.right + 20, top: 200, right: 1500, bottom: 700 };
            let chosen = rest.avoiding(Some(kept));
            // Past the 36-DIP title row and the 12-DIP gap.
            let below = kept.top + (48.0 * scale).round() as i32;
            assert_eq!(chosen.choice(), Choice { side: Side::Right, below: Some(below) });
            // The host keeps the choice through its slide: the card rests, fits, and resizes below that row.
            let moved = Beside { chosen: Some(chosen.choice()), ..furthest(rest) };
            for h in [100, 400, 2000] {
                assert!(moved.origin(300, h).1 >= below, "a {h}-pixel card at scale {scale}");
            }
            assert_eq!(moved.bounds().top, below);
            let left = ((WORK.bottom - below) as f32 / scale - STASH.vertical_margin).min(STASH.max_room.h);
            let room = moved.room().unwrap();
            assert!((room.h - left).abs() < 0.01, "{room:?}, {left} left below the row");
            // A card short enough to center on the panel below the row stays centered.
            let center = (moved.host.top + moved.host.bottom) / 2;
            let (_, y) = moved.origin(300, (200.0 * scale) as i32);
            assert_eq!(y + (100.0 * scale) as i32, center);
        }
    }

    #[test]
    fn a_kept_card_too_low_to_open_below_is_covered_as_before() {
        let rest = stash_panel(100, 200, 1.0);
        // Its title row ends 240 DIPs (Stash's minimum card) less 1 above the work area's bottom margin.
        let top = WORK.bottom - 40 - 48 - 239;
        let kept = RECT { left: rest.host.right + 20, top, right: 1500, bottom: WORK.bottom - 40 };
        assert_eq!(rest.avoiding(Some(kept)).choice(), Choice { side: Side::Right, below: None });
        let kept = RECT { top: top - 1, ..kept };
        assert_eq!(rest.avoiding(Some(kept)).choice().below, Some(top - 1 + 48));
    }

    /// Scout's 680 by 530 DIP popup.
    fn scout(work: RECT, scale: f32) -> Beside {
        centered_host(work, (680.0, 530.0), scale, SCOUT)
    }

    /// `beside` with its host moved as far as it ever moves.
    fn furthest(beside: Beside) -> Beside {
        beside.shifted(beside.room_shift())
    }

    #[test]
    fn card_sits_right_of_a_centered_popup_inside_the_work_area() {
        let beside = scout(WORK, 1.0);
        let room = beside.room().unwrap();
        assert_eq!(room.w, 620.0 - SCOUT.gap - SCOUT.side_margin);
        let (w, h) = (room.w as i32, 400);
        let (x, y) = beside.origin(w, h);
        assert_eq!(x, beside.host.right + SCOUT.gap as i32);
        assert!(x + w <= WORK.right - SCOUT.side_margin as i32);
        assert_eq!(y + h / 2, (beside.host.top + beside.host.bottom) / 2);
    }

    #[test]
    fn card_takes_the_left_when_the_popup_sits_nearer_the_right_edge() {
        let mut beside = scout(WORK, 1.0);
        beside.host.left += 300;
        beside.host.right += 300;
        let (w, h) = (300, 300);
        let (x, _) = beside.origin(w, h);
        assert_eq!(x, beside.host.left - SCOUT.gap as i32 - w);
        assert!(x >= WORK.left);
        assert_eq!(beside.resize_edges(), Edges { right: false, ..Edges::ALL });
    }

    #[test]
    fn the_popup_moves_aside_until_the_widest_card_fits_and_the_pair_is_centered() {
        let beside = furthest(scout(WORK, 1.0));
        assert_eq!(beside.room().unwrap().w, SCOUT.max_room.w);
        let card_right = beside.host.right + SCOUT.gap as i32 + SCOUT.max_room.w as i32;
        // Centered together: the same space outside the popup's left edge and the card's right edge.
        assert!((beside.host.left - WORK.left - (WORK.right - card_right)).abs() <= 1);
    }

    /// Whether the host and a card `card_w` pixels wide, with the gap between, sit centered together (within a pixel).
    fn pair_is_centered(beside: &Beside, card_w: i32) -> bool {
        let card_right = beside.host.right + SCOUT.gap as i32 + card_w;
        (beside.host.left - WORK.left - (WORK.right - card_right)).abs() <= 1
    }

    #[test]
    fn a_skinny_card_slides_the_popup_only_a_little_and_centers_the_pair() {
        let rest = scout(WORK, 1.0);
        let skinny = 300;
        let shift = rest.shift_for(skinny, 0);
        assert!(shift < 0 && shift.abs() < rest.room_shift().abs() / 2, "{shift} vs {}", rest.room_shift());
        let mut moved = rest;
        moved.host.left += shift;
        moved.host.right += shift;
        assert!(pair_is_centered(&moved, skinny));
    }

    #[test]
    fn a_wider_card_later_slides_the_popup_further_up_to_the_most() {
        let rest = scout(WORK, 1.0);
        let first = rest.shift_for(300, 0);
        let second = rest.shift_for(600, first);
        assert!(second < first);
        // A card wider than the screen allows asks for no more than the widest one.
        assert_eq!(rest.shift_for(5000, second), rest.room_shift());
    }

    #[test]
    fn a_narrower_card_later_keeps_the_popup_where_it_is() {
        let rest = scout(WORK, 1.0);
        let wide = rest.shift_for(800, 0);
        assert_eq!(rest.shift_for(300, wide), wide);
    }

    #[test]
    fn a_skinny_card_on_the_left_slides_the_popup_right() {
        let mut rest = scout(WORK, 1.0);
        rest.host.left += 100;
        rest.host.right += 100;
        assert_eq!(rest.side(), Side::Left);
        let skinny = rest.shift_for(300, 0);
        assert!(skinny > 0 && skinny < rest.room_shift());
        assert_eq!(rest.shift_for(100, skinny), skinny);
        assert_eq!(rest.shift_for(5000, skinny), rest.room_shift());
    }

    #[test]
    fn a_popup_already_beside_its_room_keeps_it_for_any_card() {
        let mut rest = scout(WORK, 1.0);
        rest.host.right -= rest.host.left - WORK.left - SCOUT.side_margin as i32;
        rest.host.left = WORK.left + SCOUT.side_margin as i32;
        assert_eq!(rest.shift_for(300, 0), 0);
    }

    #[test]
    fn on_a_small_screen_the_popup_moves_to_the_margin_and_the_card_takes_the_rest() {
        // A small laptop screen: 1920 by 1170 work area at 125%; centered, the card had about 404 DIPs.
        let laptop = RECT { left: 0, top: 30, right: 1920, bottom: 1200 };
        let beside = furthest(scout(laptop, 1.25));
        assert_eq!(beside.host.left, laptop.left + (SCOUT.side_margin * 1.25).round() as i32);
        assert!(beside.room().unwrap().w > 800.0);
    }

    #[test]
    fn a_popup_already_beside_its_room_stays_put() {
        let mut beside = scout(WORK, 1.0);
        beside.host.right -= beside.host.left - WORK.left - SCOUT.side_margin as i32;
        beside.host.left = WORK.left + SCOUT.side_margin as i32;
        assert_eq!(beside.room_shift(), 0);
    }

    #[test]
    fn card_height_follows_the_work_area_and_stays_on_screen() {
        let short = RECT { left: 0, top: 40, right: 1920, bottom: 640 };
        let beside = scout(short, 1.0);
        let room = beside.room().unwrap();
        assert_eq!(room.h, 600.0 - 2.0 * SCOUT.vertical_margin);
        let h = room.h as i32;
        let (_, y) = beside.origin(300, h);
        assert!(y >= short.top + SCOUT.vertical_margin as i32);
        assert!(y + h <= short.bottom - SCOUT.vertical_margin as i32);
    }

    #[test]
    fn high_dpi_scale_converts_room_to_dips() {
        let work = RECT { left: 0, top: 0, right: 2880, bottom: 1800 };
        let room = scout(work, 2.0).room().unwrap();
        // 2880 px wide: (2880 - 1360) / 2 = 760 px beside the popup = 380 DIPs, less the gap and margin.
        assert_eq!(room.w, 380.0 - SCOUT.gap - SCOUT.side_margin);
    }

    #[test]
    fn a_screen_with_no_room_beside_the_popup_gets_no_card() {
        let narrow = RECT { left: 0, top: 0, right: 700, bottom: 900 };
        assert!(scout(narrow, 1.0).room().is_none());
        assert!(scout(narrow, 1.0).layout().is_none());
    }

    /// Stash's panel: 420 by 560 DIPs, opened at the caret.
    fn stash_panel(left: i32, top: i32, scale: f32) -> Beside {
        let (w, h) = ((420.0 * scale).round() as i32, (560.0 * scale).round() as i32);
        Beside {
            monitor: WORK,
            work: WORK,
            host: RECT { left, top, right: left + w, bottom: top + h },
            scale,
            spacing: STASH,
            chosen: None,
        }
    }

    #[test]
    fn stashs_card_sits_beside_the_panel_on_the_roomier_side_centered_on_its_height() {
        // A caret near the left edge: the panel opens there and the card goes right of it.
        let beside = stash_panel(100, 200, 1.0);
        assert_eq!(beside.side(), Side::Right);
        let (x, y) = beside.origin(900, 500);
        assert_eq!(x, beside.host.right + STASH.gap as i32);
        assert_eq!(y + 250, (beside.host.top + beside.host.bottom) / 2);
        // A caret near the right edge: the card goes left of the panel.
        let right = stash_panel(1400, 200, 1.0);
        assert_eq!(right.side(), Side::Left);
        assert_eq!(right.origin(600, 500).0 + 600 + STASH.gap as i32, right.host.left);
    }

    #[test]
    fn stashs_panel_shifts_to_make_room_like_scouts_popup() {
        // Centered, the panel leaves 750 px each side; the widest card is 1100 DIPs, so the panel moves left.
        let beside = centered_host(WORK, (420.0, 560.0), 1.0, STASH);
        let shift = beside.room_shift();
        assert!(shift < 0);
        let moved = furthest(beside);
        assert_eq!(moved.room().unwrap().w, STASH.max_room.w);
        // A panel opened at the left edge already has its room and stays.
        assert_eq!(stash_panel(12, 200, 1.0).room_shift(), 0);
    }

    #[test]
    fn with_no_room_beside_the_panel_stashs_card_centers_on_the_work_area() {
        let small = RECT { left: 0, top: 0, right: 800, bottom: 900 };
        let beside = Beside {
            monitor: small,
            work: small,
            host: RECT { left: 190, top: 100, right: 610, bottom: 660 },
            scale: 1.0,
            spacing: STASH,
            chosen: None,
        };
        assert!(beside.layout().is_none());
        let layout = centered(Monitor { monitor: small, work: small, scale: 1.0 }, 40.0, STASH.max_room);
        assert_eq!(layout.room, Size { w: 720.0, h: 800.0 });
        assert_eq!((layout.origin)(400, 300), (200, 300));
        assert!(!layout.movable);
        assert_eq!(layout.bounds, RECT { left: 40, top: 40, right: 760, bottom: 860 });
    }

    #[test]
    fn an_anchored_resize_never_covers_the_list() {
        let beside = furthest(scout(WORK, 1.0));
        let bounds = Px::of(beside.bounds());
        let (w, h) = (600, 500);
        let (x, y) = beside.origin(w, h);
        let card = Px { x, y, w, h };
        let min = frame::min_size(1.0, bounds);
        // However far the pointer goes, toward the list or away, no grabbed edge crosses into the popup.
        for edges in
            [Edges::ALL, Edges { left: true, top: true, ..Edges::NONE }, Edges { left: true, bottom: true, ..Edges::NONE }]
        {
            let grabbed = edges.only(beside.resize_edges());
            for (dx, dy) in [(-5000, 0), (5000, 0), (-5000, -5000), (5000, 5000)] {
                let r = frame::resized(card, grabbed, dx, dy, min, bounds);
                assert!(r.x >= beside.host.right + SCOUT.gap as i32, "{edges:?} {dx},{dy}: {r:?}");
                assert_eq!(r.x, card.x, "the edge facing the list stays put");
                assert!(r.right() <= WORK.right - SCOUT.side_margin as i32);
            }
        }
        // And a size remembered from a bigger screen is held to the room beside the list.
        let (sw, _) = frame::sized_to((5000.0, 600.0), 1.0, bounds);
        assert_eq!(sw, bounds.w);
    }

    #[test]
    fn peeps_card_centers_on_the_work_area_and_moves_freely() {
        let layout = free(Monitor { monitor: WORK, work: RECT { bottom: 1040, ..WORK }, scale: 1.0 });
        assert!(layout.movable);
        assert_eq!(layout.resize, Edges::ALL);
        assert_eq!((layout.origin)(800, 600), (560, 220));
        assert!((layout.room.w - 1920.0 * style::ROOM).abs() < 1e-3);
    }

    #[test]
    fn tiny_work_areas_still_offer_positive_room() {
        let tiny = RECT { left: 0, top: 0, right: 1, bottom: 1 };
        let layout = free(Monitor { monitor: tiny, work: tiny, scale: 2.0 });
        assert!(layout.room.w > 0.0 && layout.room.h > 0.0);
        assert!(!valid(RECT::default()));
        assert!(valid(tiny));
    }
    #[test]
    fn widest_layout_gives_the_room_at_the_furthest_shift() {
        let rest = scout(WORK, 1.0);
        assert_eq!(rest.widest_layout().unwrap().room, furthest(rest).room().unwrap());
    }

    #[test]
    fn a_slide_keeps_the_widest_room_and_puts_the_card_beside_the_moved_window() {
        let rest = scout(WORK, 1.0);
        let slide = rest.slide(300, 0).unwrap();
        assert_eq!(slide.shift, rest.shift_for(300, 0));
        assert_eq!(slide.layout.room, rest.widest_layout().unwrap().room);
        assert_eq!((slide.layout.origin)(300, 400).0, rest.host.right + slide.shift + SCOUT.gap as i32);
    }

    #[test]
    fn a_slide_never_goes_back_for_a_narrower_card() {
        let rest = scout(WORK, 1.0);
        let wide = rest.shift_for(800, 0);
        assert_eq!(rest.slide(300, wide).unwrap().shift, wide);
    }

    #[test]
    fn a_slide_on_the_left_mirrors_the_right() {
        let rest = scout(WORK, 1.0).shifted(300);
        assert_eq!(rest.side(), Side::Left);
        // 300 px already fits left of the popup there, so a wider card is what slides it right.
        let slide = rest.slide(800, 0).unwrap();
        assert!(slide.shift > 0 && slide.shift < rest.room_shift());
        assert_eq!(slide.layout.room, rest.widest_layout().unwrap().room);
        assert_eq!((slide.layout.origin)(800, 400).0, rest.host.left + slide.shift - SCOUT.gap as i32 - 800);
    }

    #[test]
    fn a_skinny_card_on_a_narrow_screen_still_gets_its_layout_at_the_smaller_shift() {
        // 1,000 px leaves Scout's 680 px popup 284 px of widest card. A 150 px card moves the popup only 81 px, where
        // the room left (217 DIPs) is under `min_width`; the slide still lays the card out against the widest room,
        // so it follows the window instead of staying where the furthest shift put it.
        let narrow = RECT { left: 0, top: 0, right: 1000, bottom: 1080 };
        let rest = scout(narrow, 1.0);
        let slide = rest.slide(150, 0).unwrap();
        assert!(rest.shifted(slide.shift).layout().is_none());
        assert_eq!((slide.layout.origin)(150, 400).0, rest.host.right + slide.shift + SCOUT.gap as i32);
    }

    #[test]
    fn no_room_beside_the_host_gives_no_slide() {
        let small = RECT { left: 0, top: 0, right: 800, bottom: 900 };
        assert!(scout(small, 1.0).slide(300, 0).is_none());
        assert!(scout(small, 1.0).widest_layout().is_none());
    }

    #[test]
    fn a_chosen_side_is_kept_through_the_slide() {
        let rest = Beside { chosen: Some(Choice { side: Side::Left, below: None }), ..scout(WORK, 1.0) };
        let slide = rest.slide(300, 0).unwrap();
        assert!(slide.shift > 0);
        assert_eq!(slide.layout.resize, Edges { right: false, ..Edges::ALL });
    }
}
