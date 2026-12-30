use serde::{Deserialize, Serialize};

/// Windows' 100% scale: one DIP is one pixel at 96 DPI (USER_DEFAULT_SCREEN_DPI).
pub const LOGICAL_DPI: f64 = 96.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}
impl PixelRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub fn right(self) -> i32 {
        self.x + self.width
    }
    /// The part inside both rectangles, or `None` when they don't overlap.
    pub fn intersection(self, other: Self) -> Option<Self> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = self.right().min(other.right()) - x;
        let height = self.bottom().min(other.bottom()) - y;
        (width > 0 && height > 0).then(|| Self::new(x, y, width, height))
    }
    pub fn bottom(self) -> i32 {
        self.y + self.height
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PlacementOptions {
    pub dock_bottom_px: i32,
    pub edge_gap_px: i32,
    pub stack_gap_px: i32,
    pub show_on: ShowOn,
}
impl Default for PlacementOptions {
    fn default() -> Self {
        Self {
            dock_bottom_px: 30,
            edge_gap_px: 9,
            stack_gap_px: 9,
            show_on: ShowOn::Primary,
        }
    }
}

/// The monitor a new stack of cards shows on (settings `placement.showOn`, the tray's "Show on" submenu).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShowOn {
    #[default]
    Primary,
    Pointer,
    ActiveWindow,
}
impl ShowOn {
    /// In the tray submenu's order.
    pub const ALL: [ShowOn; 3] = [ShowOn::Primary, ShowOn::Pointer, ShowOn::ActiveWindow];
    pub fn label(self) -> &'static str {
        match self {
            ShowOn::Primary => "Primary",
            ShowOn::Pointer => "Pointer's monitor",
            ShowOn::ActiveWindow => "Active window's monitor",
        }
    }
}

/// The monitor the next layout places cards on. A stack already on screen (`showing_on`) keeps its
/// monitor, so cards never jump while they show; a new stack follows the setting, and falls back to the
/// primary when the pointer or active window has no monitor (the lock screen, no foreground window).
pub fn choose_monitor<M: Copy>(
    show_on: ShowOn,
    showing_on: Option<M>,
    primary: M,
    pointer: Option<M>,
    active_window: Option<M>,
) -> M {
    showing_on.unwrap_or(match show_on {
        ShowOn::Primary => primary,
        ShowOn::Pointer => pointer.unwrap_or(primary),
        ShowOn::ActiveWindow => active_window.unwrap_or(primary),
    })
}

/// True when `window` covers all of `monitor`: how a full screen app looks to the shell.
pub fn fills(window: PixelRect, monitor: PixelRect) -> bool {
    monitor.width > 0
        && monitor.height > 0
        && window.x <= monitor.x
        && window.y <= monitor.y
        && window.right() >= monitor.right()
        && window.bottom() >= monitor.bottom()
}

/// How many cards fit in a work area at a scale, for sizing the window pool: the largest over every
/// monitor, so a stack on any of them has its windows.
pub fn cards_fit(work_height_px: i32, scale: f64, estimated_card_dip: f64) -> usize {
    (work_height_px.max(0) as f64 / (estimated_card_dip * scale)).ceil() as usize
}
pub fn stack(
    monitor: PixelRect,
    work_area: PixelRect,
    scale: f64,
    width_dip: f64,
    heights_dip: &[f64],
    o: &PlacementOptions,
) -> Vec<Option<PixelRect>> {
    let width = (width_dip * scale).ceil() as i32;
    let x = work_area.right() - o.edge_gap_px - width;
    let mut y = (monitor.y + o.dock_bottom_px).max(work_area.y) + o.edge_gap_px;
    let mut full = false;
    heights_dip
        .iter()
        .map(|h| {
            let height = (h * scale).ceil() as i32;
            full |= y + height > work_area.bottom();
            let r = (!full).then_some(PixelRect::new(x, y, width, height));
            y += height + o.stack_gap_px;
            r
        })
        .collect()
}
pub fn edge_strip(card: PixelRect, work_area: PixelRect) -> PixelRect {
    PixelRect::new(
        card.right(),
        card.y,
        work_area.right() - card.right(),
        card.height,
    )
}
pub fn group_gap(front: PixelRect, card: PixelRect, work_area: PixelRect) -> Option<PixelRect> {
    (card.y > front.bottom() && work_area.right() > card.x).then(|| {
        PixelRect::new(
            card.x,
            front.bottom(),
            work_area.right() - card.x,
            card.y - front.bottom(),
        )
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardClip {
    pub width: i32,
    pub top: i32,
    pub height: i32,
    pub radius: i32,
}
pub struct CardGeometry {
    pub window: PixelRect,
    pub clip: CardClip,
    pub visible: Option<PixelRect>,
    /// Client coordinates for the accessibility child.
    pub expand_zone: Option<PixelRect>,
    pub strip: Option<PixelRect>,
    pub gap: Option<PixelRect>,
    pub chip: PixelRect,
}

/// Final physical-pixel rectangles shared by native placement, hit testing, and UIA.
pub fn card_geometry(
    window: PixelRect,
    visible_height: i32,
    front: Option<PixelRect>,
    front_visible: Option<PixelRect>,
    work: PixelRect,
    scale: f64,
    radius_dip: f64,
) -> CardGeometry {
    let height = visible_height.clamp(0, window.height);
    let top = front
        .map_or(0, |f| (f.bottom() - window.y).max(0))
        .min(height);
    let visible = (height > top).then_some(PixelRect::new(
        window.x,
        window.y + top,
        window.width,
        height - top,
    ));
    let expand_zone = visible.map(|r| {
        let zone = expand_zone(r, scale);
        PixelRect::new(
            zone.x - window.x,
            zone.y - window.y,
            zone.width,
            zone.height,
        )
    });
    let size = (stack_geometry::CHIP_SIZE * scale).round_ties_even() as i32;
    let offset = (stack_geometry::CHIP_OFFSET * scale).round_ties_even() as i32;
    CardGeometry {
        window,
        clip: CardClip {
            width: window.width,
            top,
            height,
            radius: (radius_dip * scale).round_ties_even() as i32,
        },
        visible,
        expand_zone,
        strip: visible.map(|r| edge_strip(r, work)).filter(|r| r.width > 0),
        gap: visible.and_then(|r| front_visible.and_then(|f| group_gap(f, r, work))),
        chip: PixelRect::new(
            window.right() - offset - size / 2,
            window.y + offset - size / 2,
            size,
            size,
        ),
    }
}
pub fn expand_zone(visible: PixelRect, scale: f64) -> PixelRect {
    let height =
        ((stack_geometry::ZONE_HEIGHT * scale).round_ties_even() as i32).min(visible.height);
    PixelRect::new(visible.x, visible.bottom() - height, visible.width, height)
}

pub struct SheetGeometry {
    pub window: PixelRect,
    pub visible: PixelRect,
}
pub fn sheet_geometry(
    card: PixelRect,
    scale: f64,
    index: usize,
    offset_px: f64,
) -> Option<SheetGeometry> {
    let below = (stack_geometry::SHEET_BELOW[index] * scale).round_ties_even() as i32
        + offset_px.round_ties_even() as i32;
    if below <= 0 {
        return None;
    }
    let inset = (stack_geometry::SHEET_INSET[index] * scale).round_ties_even() as i32;
    let height = (stack_geometry::SHEET_WINDOW_HEIGHT * scale).round_ties_even() as i32;
    let width = card.width - 2 * inset;
    Some(SheetGeometry {
        window: PixelRect::new(
            card.x + inset,
            card.bottom() + below - height,
            width,
            height,
        ),
        visible: PixelRect::new(card.x + inset, card.bottom(), width, below),
    })
}
pub mod stack_geometry {
    pub const SHEET_INSET: [f64; 2] = [12., 24.];
    pub const SHEET_BELOW: [f64; 2] = [12., 22.];
    pub const SHEET_PUSH: [f64; 2] = [4., 8.];
    pub const SHEET_WINDOW_HEIGHT: f64 = 40.;
    pub const SHEET_HIDDEN_EXTRA: f64 = 2.;
    pub const ZONE_HEIGHT: f64 = 12.;
    pub const CHIP_SIZE: f64 = 24.;
    pub const CHIP_OFFSET: f64 = 6.;
    pub const PILL_HEIGHT: f64 = 17.;
    pub const PILL_RADIUS: f64 = sill::shape::WINDOW_RADIUS as f64;
    pub const PILL_PADDING: f64 = 6.;
    pub const PILL_GAP: f64 = 8.;
    pub const PILL_FONT_SIZE: f64 = 11.5;
    pub const PILL_FILL: f64 = 0.13;
    pub const PILL_INK: f64 = 0.9;
}

#[cfg(test)]
mod show_on_tests {
    use super::*;
    // Two monitors side by side: a 150% laptop panel as the primary, a 100% monitor to its left.
    const LAPTOP: PixelRect = PixelRect::new(0, 0, 2560, 1600);
    const LAPTOP_WORK: PixelRect = PixelRect::new(0, 0, 2560, 1528);
    const LEFT: PixelRect = PixelRect::new(-1920, 0, 1920, 1080);
    const LEFT_WORK: PixelRect = PixelRect::new(-1920, 0, 1920, 1032);

    #[test]
    fn a_new_stack_follows_the_setting_and_falls_back_to_the_primary() {
        let (primary, pointer, active) = (1, 2, 3);
        let choose = |show_on, p, a| choose_monitor(show_on, None, primary, p, a);
        assert_eq!(
            primary,
            choose(ShowOn::Primary, Some(pointer), Some(active))
        );
        assert_eq!(
            pointer,
            choose(ShowOn::Pointer, Some(pointer), Some(active))
        );
        assert_eq!(
            active,
            choose(ShowOn::ActiveWindow, Some(pointer), Some(active))
        );
        assert_eq!(primary, choose(ShowOn::Pointer, None, Some(active)));
        assert_eq!(primary, choose(ShowOn::ActiveWindow, Some(pointer), None));
    }
    #[test]
    fn a_stack_on_screen_keeps_its_monitor_whatever_the_setting_says() {
        for show_on in ShowOn::ALL {
            assert_eq!(4, choose_monitor(show_on, Some(4), 1, Some(2), Some(3)));
        }
    }
    #[test]
    fn cards_on_a_second_monitor_use_its_work_area_and_scale() {
        let o = PlacementOptions::default();
        let card = stack(LEFT, LEFT_WORK, 1., 360., &[80.], &o)[0].unwrap();
        assert_eq!(PixelRect::new(-9 - 360, 30 + 9, 360, 80), card);
        // The edge strip reaches that monitor's right edge, not the primary's.
        assert_eq!(
            PixelRect::new(-9, card.y, 9, 80),
            edge_strip(card, LEFT_WORK)
        );
        let laptop = stack(LAPTOP, LAPTOP_WORK, 1.5, 360., &[80.], &o)[0].unwrap();
        assert_eq!(PixelRect::new(2560 - 9 - 540, 39, 540, 120), laptop);
    }
    #[test]
    fn a_taskbar_on_top_pushes_the_stack_below_it() {
        let work = PixelRect::new(-1920, 48, 1920, 1032);
        let card = stack(LEFT, work, 1., 360., &[80.], &PlacementOptions::default())[0].unwrap();
        assert_eq!(48 + 9, card.y);
    }
    #[test]
    fn the_pool_is_sized_for_the_tallest_stack_any_monitor_holds() {
        assert_eq!(24, cards_fit(LEFT_WORK.height, 1., 44.));
        assert_eq!(24, cards_fit(LAPTOP_WORK.height, 1.5, 44.));
        assert_eq!(0, cards_fit(-5, 1., 44.));
    }
    #[test]
    fn only_a_window_covering_the_whole_monitor_fills_it() {
        assert!(fills(LEFT, LEFT));
        assert!(fills(PixelRect::new(-1928, -8, 1936, 1096), LEFT));
        assert!(!fills(LEFT_WORK, LEFT));
        assert!(!fills(LAPTOP, LEFT));
        assert!(!fills(LEFT, PixelRect::default()));
    }
    #[test]
    fn show_on_reads_and_writes_camel_case_and_defaults_to_primary() {
        let o: PlacementOptions = serde_json::from_str(r#"{"showOn":"activeWindow"}"#).unwrap();
        assert_eq!(ShowOn::ActiveWindow, o.show_on);
        assert_eq!(30, o.dock_bottom_px);
        let missing: PlacementOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(ShowOn::Primary, missing.show_on);
        assert!(
            serde_json::to_string(&o)
                .unwrap()
                .contains(r#""showOn":"activeWindow""#)
        );
        assert!(serde_json::from_str::<PlacementOptions>(r#"{"showOn":"left"}"#).is_err());
    }
    #[test]
    fn the_settings_file_keeps_show_on_in_any_case() {
        for (json, expected) in [
            (r#"{"placement":{"showOn":"pointer"}}"#, ShowOn::Pointer),
            (
                r#"{"Placement":{"ShowOn":"ActiveWindow"}}"#,
                ShowOn::ActiveWindow,
            ),
            (r#"{"placement":{"dockBottomPx":66}}"#, ShowOn::Primary),
        ] {
            assert_eq!(
                expected,
                crate::settings::parse(json).unwrap().placement.show_on
            );
        }
        assert!(crate::settings::parse(r#"{"placement":{"showOn":"left"}}"#).is_err());
    }
}
