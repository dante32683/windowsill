//! Scout's existing DIP geometry, shared by painting and hit testing.
use super::*;

// Preserve the original 2 DIP expansion around the input's painted left edge.
pub(super) const INPUT_LEFT: f32 = 48.0;
pub(super) const INPUT_HIT_LEFT: f32 = INPUT_LEFT - 2.0;
// Original right-side reservation includes 8 DIP between the text and More's column (`MORE_COLUMN_WIDTH`).
pub(super) const INPUT_RIGHT: f32 = WIDTH - 56.0;
// Original caret scroll leaves 4 DIP after the insertion point.
pub(super) const CARET_MARGIN: f32 = 4.0;
/// The column at the bar's right end kept for More: the search text's hit area stops at its left edge.
pub(super) const MORE_COLUMN_WIDTH: f32 = 48.0;
/// More's tooltip: its name and key, as Stash's More has.
pub(super) const MORE_TOOLTIP: &str = "More (Ctrl+M)";
pub(super) const ROW_INSET: f32 = 8.0;
pub(super) const ROW_GAP: f32 = 2.0;
// Preserve the existing menu anchors: 4 DIP after the search text start for rows,
// and 40 DIP from the right edge for More, at the bottom of the search field.
pub(super) const ROW_MENU_X: f32 = INPUT_LEFT + 4.0;
pub(super) const MORE_MENU_ANCHOR: (f32, f32) = (WIDTH - 40.0, SEARCH);
// Preserve the original More button: 32 DIP wide, with 12-DIP horizontal and vertical insets.
const MORE_FILL_LEFT: f32 = WIDTH - 44.0;
const MORE_FILL_RIGHT: f32 = WIDTH - 12.0;
const MORE_FILL_INSET_Y: f32 = 12.0;
// A one-pixel icon is defined at Windows' base logical DPI.
pub(super) const LOGICAL_DPI: f32 = USER_DEFAULT_SCREEN_DPI as f32;

/// Work-area placement shared with the popup's native monitor query.
pub(super) struct MonitorLayout {
    pub(super) scale: f32,
    pub(super) origin: (i32, i32),
}

/// Preserve the centered popup layout while fitting it inside the monitor work area.
/// The 24-pixel inset reserves about 12 pixels at each edge when downscaling is needed.
pub(super) fn layout_for_monitor(work: RECT, dpi_x: u32) -> MonitorLayout {
    const EDGE_CLEARANCE_PX: i64 = 24;

    let work_width = i64::from(work.right) - i64::from(work.left);
    let work_height = i64::from(work.bottom) - i64::from(work.top);
    let available_width = (work_width - EDGE_CLEARANCE_PX).max(1) as f32;
    let available_height = (work_height - EDGE_CLEARANCE_PX).max(1) as f32;
    let dpi_scale = dpi_x.max(1) as f32 / LOGICAL_DPI;
    let scale = dpi_scale
        .min(available_width / WIDTH)
        .min(available_height / BOTTOM);

    let popup_width = (WIDTH * scale).round() as i64;
    let popup_height = (BOTTOM * scale).round() as i64;
    MonitorLayout {
        scale,
        origin: (
            ((i64::from(work.left) + i64::from(work.right) - popup_width) / 2)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            ((i64::from(work.top) + i64::from(work.bottom) - popup_height) / 2)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        ),
    }
}

pub(super) fn input_hit(x: f32, y: f32) -> bool {
    (INPUT_HIT_LEFT..WIDTH - MORE_COLUMN_WIDTH).contains(&x) && (0.0..SEARCH).contains(&y)
}
/// More takes the pointer over the fill it draws, as Stash's More and every other button do, so its hover never
/// lights with the pointer visibly beside it.
pub(super) fn more_hit(x: f32, y: f32) -> bool {
    let fill = more_fill();
    (fill.left..fill.right).contains(&x) && (fill.top..fill.bottom).contains(&y)
}
pub(super) fn more_fill() -> D2D_RECT_F {
    rect(
        MORE_FILL_LEFT,
        MORE_FILL_INSET_Y,
        MORE_FILL_RIGHT,
        SEARCH - MORE_FILL_INSET_Y,
    )
}
pub(super) fn row_fill(y: f32) -> D2D_RECT_F {
    rect(ROW_INSET, y, WIDTH - ROW_INSET, y + ROW - ROW_GAP)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn captured_pointer_outside_window_cannot_activate_more_or_search() {
        assert!(more_hit(MORE_FILL_LEFT, MORE_FILL_INSET_Y));
        assert!(more_hit(MORE_FILL_RIGHT - 1.0, SEARCH / 2.0));
        // Beside the fill (between it and the popup's edges) is no longer More.
        for (x, y) in [
            (WIDTH + 1.0, 1.0),
            (WIDTH - 1.0, SEARCH / 2.0),
            (MORE_FILL_LEFT - 1.0, SEARCH / 2.0),
            (MORE_FILL_LEFT, MORE_FILL_INSET_Y - 1.0),
            (MORE_FILL_LEFT, SEARCH - MORE_FILL_INSET_Y),
        ] {
            assert!(!more_hit(x, y), "({x}, {y})");
        }
        assert!(input_hit(INPUT_HIT_LEFT, 1.0));
        assert!(!input_hit(INPUT_HIT_LEFT, -1.0));
    }

    #[test]
    fn monitor_layout_preserves_dpi_scale_and_centering() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        for dpi in [96, 120, 144] {
            let layout = layout_for_monitor(work, dpi);
            let expected_scale = dpi as f32 / LOGICAL_DPI;
            let popup_width = (WIDTH * layout.scale).round() as i32;
            let popup_height = (BOTTOM * layout.scale).round() as i32;
            assert_eq!(layout.scale, expected_scale);
            assert!((layout.origin.0 * 2 + popup_width - 1920).abs() <= 1);
            assert!((layout.origin.1 * 2 + popup_height - 1080).abs() <= 1);
            assert!(layout.origin.0 >= 12);
            assert!(layout.origin.1 >= 12);
            assert!(layout.origin.0 + popup_width <= work.right - 12);
            assert!(layout.origin.1 + popup_height <= work.bottom - 12);
        }
    }

    #[test]
    fn monitor_layout_scales_down_for_tiny_and_nonpositive_work_areas() {
        let tiny = RECT {
            left: 10,
            top: 20,
            right: 110,
            bottom: 90,
        };
        let layout = layout_for_monitor(tiny, 144);
        let popup_width = (WIDTH * layout.scale).round() as i32;
        let popup_height = (BOTTOM * layout.scale).round() as i32;
        assert!(layout.scale > 0.0);
        assert!(popup_width <= tiny.right - tiny.left - 24);
        assert!(popup_height <= tiny.bottom - tiny.top - 24);

        let invalid = RECT {
            left: 50,
            top: 20,
            right: 50,
            bottom: 10,
        };
        let layout = layout_for_monitor(invalid, 0);
        assert!(layout.scale.is_finite() && layout.scale > 0.0);
        let popup_width = (WIDTH * layout.scale).round() as i32;
        let popup_height = (BOTTOM * layout.scale).round() as i32;
        assert_eq!(
            layout.origin.0,
            (invalid.left + invalid.right - popup_width) / 2
        );
        assert_eq!(
            layout.origin.1,
            (invalid.top + invalid.bottom - popup_height) / 2
        );
    }
}
