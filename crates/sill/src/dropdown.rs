//! The suite's dropdown menu: a small list drawn by the app itself on Smoke glass, the same neutral glass on every
//! surface it opens from (Peep's solid card included), for the "⋯" (More) menus, the rows'
//! context menus, and the preview card's Convert list, in place of Win32's popup menus, which looked like another
//! app's (chosen 2026-11-15). Tray menus keep Windows' own menu.
//!
//! [`show`] works like `TrackPopupMenu` with `TPM_RETURNCMD`: it opens the menu at a screen point, runs a nested
//! message loop on the caller's thread until a row is picked or the menu is dismissed, and returns the picked row's
//! index. The menu window never takes the foreground or focus, so the window that has them keeps them (Scout's
//! popup, the Stash panel the caller brought forward, Peep's card), and its keys reach the loop as that window's
//! messages: arrows, Home and End, Enter, Esc, and a first letter, which jumps to the next row starting with it. The
//! menu holds the mouse capture: hover lights a row, a click on a row picks it, and a click anywhere else, losing
//! the foreground, or losing the capture closes it. Messages for other windows (timers, paints, posted events) are
//! dispatched as usual, as a native menu does.
//!
//! It casts WinUI's flyout shadow (`shadow::FLYOUT`) in its own compositor tree, inside a window grown by the shadow's
//! room; the room is transparent, and a click there counts as outside the menu.
//!
//! Everything it makes (window, compositor, software device) lives only while it shows: the close motion runs on the
//! compositor after `show` returns, and its end destroys the rest. It sets no timers; both motions are compositor
//! animations on the user tier (`motion::USER_OPEN_MS`, `motion::USER_CLOSE_MS`).

mod paint;
mod window;

pub use window::{show, show_aligned, shutdown};

/// The text size of a row, in DIPs: the suite's body size (the tooltip and the shortcut card).
const FONT: f32 = 13.0;
/// A row's height, as the shortcut card's rows.
const ROW_H: f32 = 30.0;
/// A separator's height; its hairline sits in the middle.
const SEPARATOR_H: f32 = 9.0;
/// Space between the menu's edge and its rows on every side; the highlight sits inside it.
const INSET: f32 = 4.0;
/// The check-mark column at the left of every row. It is there in every menu, as in Windows' own menus, so the
/// labels line up the same way whether or not anything is checked.
const CHECK_W: f32 = 28.0;
/// Room between a row's last text and the highlight's right edge.
const TEXT_PAD: f32 = 12.0;
/// Least space between a label and its keys ("Open" ... "Enter").
const KEYS_GAP: f32 = 32.0;
/// The menu is never narrower than this, so a short list doesn't make a sliver.
const MIN_W: f32 = 160.0;
/// Nor wider than this; a longer label is cut at the edge. No menu in the suite comes near it.
const MAX_W: f32 = 600.0;

/// One line of a menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row<'a> {
    Item(Item<'a>),
    /// A hairline between groups.
    Separator,
}

/// A row with text. A disabled row is dim text that can't be picked or highlighted, such as the About group's
/// version line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item<'a> {
    pub label: &'a str,
    /// The keys that do the same thing, shown dimmer at the right ("Ctrl+C"); empty for none.
    pub keys: &'a str,
    pub checked: bool,
    pub enabled: bool,
}

impl<'a> Row<'a> {
    /// An enabled, unchecked row. A tab splits the label from its keys, as Win32 menu labels write them
    /// ("Copy path\tCtrl+Shift+C").
    pub fn item(text: &'a str) -> Row<'a> {
        let (label, keys) = text.split_once('\t').unwrap_or((text, ""));
        debug_assert!(
            !has_mnemonic(label),
            "{label:?}: the suite's menu has no & mnemonics and would show the &"
        );
        Row::Item(Item {
            label,
            keys,
            checked: false,
            enabled: true,
        })
    }

    /// A dim line of text that can't be picked.
    pub fn disabled(text: &'a str) -> Row<'a> {
        Row::item(text).enabled(false)
    }

    /// This row, checked or not; a separator stays as it is.
    pub fn checked(self, checked: bool) -> Row<'a> {
        match self {
            Row::Item(item) => Row::Item(Item { checked, ..item }),
            Row::Separator => Row::Separator,
        }
    }

    /// This row, enabled or not; a separator stays as it is.
    pub fn enabled(self, enabled: bool) -> Row<'a> {
        match self {
            Row::Item(item) => Row::Item(Item { enabled, ..item }),
            Row::Separator => Row::Separator,
        }
    }

    /// Whether this row can be highlighted and picked.
    fn pickable(&self) -> bool {
        matches!(self, Row::Item(item) if item.enabled)
    }

    fn height(&self) -> f32 {
        match self {
            Row::Item(_) => ROW_H,
            Row::Separator => SEPARATOR_H,
        }
    }
}

/// A menu's measures in DIPs: its size and the top of each row.
#[derive(Clone, Debug, PartialEq)]
struct Plan {
    w: f32,
    h: f32,
    tops: Vec<f32>,
}

/// Lays out `rows` whose labels and keys measure `widths` (label, keys) in DIPs, one pair per row.
fn plan(rows: &[Row], widths: &[(f32, f32)]) -> Plan {
    let mut tops = Vec::with_capacity(rows.len());
    let mut y = INSET;
    let mut content = 0.0f32;
    for (row, &(label, keys)) in rows.iter().zip(widths) {
        tops.push(y);
        y += row.height();
        if let Row::Item(item) = row {
            let gap = if item.keys.is_empty() { 0.0 } else { KEYS_GAP };
            content = content.max(label + gap + keys);
        }
    }
    let w = (2.0 * INSET + CHECK_W + content + TEXT_PAD)
        .clamp(MIN_W, MAX_W)
        .ceil();
    Plan {
        w,
        h: (y + INSET).ceil(),
        tops,
    }
}

impl Plan {
    /// The row under the point `y` DIPs from the menu's top, when that row can be picked.
    fn row_at(&self, rows: &[Row], y: f32) -> Option<usize> {
        let index = self
            .tops
            .iter()
            .zip(rows)
            .position(|(&top, row)| y >= top && y < top + row.height())?;
        rows[index].pickable().then_some(index)
    }
}

/// Which way a menu opens from its anchor point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opens {
    Down,
    Up,
}

/// Which of the menu's top corners sits on the point it opens from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// The top-left corner, as `TrackPopupMenu` places a menu.
    Left,
    /// The top-right corner: a menu dropped from a button at a bar's right end.
    Right,
}

/// Where a menu `size` pixels opens from the screen point `at` inside the work area `work`, as `TrackPopupMenu`
/// places it: the `align` corner on the point, flipped to the point's other side when that side has no room, above
/// it when below has none, and always inside `work`.
fn place(
    at: (i32, i32),
    align: Align,
    (w, h): (i32, i32),
    work: crate::tip::Area,
) -> (i32, i32, Opens) {
    let (right, bottom) = (work.x + work.w, work.y + work.h);
    let x = match align {
        Align::Left if at.0 + w <= right => at.0,
        Align::Left => at.0 - w,
        Align::Right if at.0 - w >= work.x => at.0 - w,
        Align::Right => at.0,
    };
    let (y, opens) = if at.1 + h <= bottom || at.1 - h < work.y {
        (at.1, Opens::Down)
    } else {
        (at.1 - h, Opens::Up)
    };
    (
        x.clamp(work.x, (right - w).max(work.x)),
        y.clamp(work.y, (bottom - h).max(work.y)),
        opens,
    )
}

/// The next row that can be picked after `from` going down (or up), wrapping at the ends; from nothing, the first
/// (or last) one.
fn step(rows: &[Row], from: Option<usize>, down: bool) -> Option<usize> {
    let n = rows.len();
    if n == 0 {
        return None;
    }
    let start = match (from, down) {
        (Some(i), true) => i + 1,
        (Some(i), false) => i + n - 1,
        (None, true) => 0,
        (None, false) => n - 1,
    };
    (0..n)
        .map(|k| {
            if down {
                (start + k) % n
            } else {
                (start + n - k) % n
            }
        })
        .find(|&i| rows[i].pickable())
}

/// The next row after `from` (wrapping) that can be picked and whose label starts with `letter`, ignoring case.
fn jump(rows: &[Row], from: Option<usize>, letter: char) -> Option<usize> {
    let n = rows.len();
    let start = from.map_or(0, |i| i + 1);
    let wanted = letter.to_lowercase().next()?;
    (0..n).map(|k| (start + k) % n).find(|&i| match rows[i] {
        Row::Item(item) => {
            item.enabled
                && item
                    .label
                    .chars()
                    .next()
                    .and_then(|c| c.to_lowercase().next())
                    == Some(wanted)
        }
        Row::Separator => false,
    })
}

/// Whether `label` carries a Win32 menu mnemonic (`&` before a letter or digit, as in "&Open"). The suite's menu
/// draws labels as they are, so one showed as "&MP4" in Stash's Paste as (2026-11-16); "Save & close" is fine.
fn has_mnemonic(label: &str) -> bool {
    label
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'&' && pair[1].is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tip::Area;

    fn scout_more() -> Vec<Row<'static>> {
        vec![
            Row::item("Start with Windows").checked(true),
            Row::item(crate::about::EDIT_SETTINGS),
            Row::item("Open log"),
            Row::disabled("Scout 0.4.0"),
            Row::Separator,
            Row::item("Quit Scout"),
        ]
    }

    #[test]
    fn a_win32_mnemonic_is_caught_but_a_spaced_ampersand_is_not() {
        assert!(has_mnemonic("&MP4") && has_mnemonic("M&OV"));
        assert!(!has_mnemonic("Save & close") && !has_mnemonic("Quit Scout"));
    }

    fn place_left(at: (i32, i32), size: (i32, i32), work: Area) -> (i32, i32, Opens) {
        place(at, Align::Left, size, work)
    }

    #[test]
    fn a_right_aligned_menu_ends_at_its_button_and_stays_inside_the_work_area() {
        assert_eq!(place((900, 100), Align::Right, (200, 300), WORK).0, 700);
        // No room to its left: it opens to the right of the point instead.
        assert_eq!(place((150, 100), Align::Right, (200, 300), WORK).0, 150);
    }

    #[test]
    fn a_tab_splits_the_label_from_its_keys() {
        assert_eq!(
            Row::item("Copy path\tCtrl+Shift+C"),
            Row::Item(Item {
                label: "Copy path",
                keys: "Ctrl+Shift+C",
                checked: false,
                enabled: true
            })
        );
        assert!(!Row::disabled("Scout 0.4.0").pickable());
        assert_eq!(Row::Separator.checked(true), Row::Separator);
    }

    #[test]
    fn rows_stack_from_the_inset_and_the_widest_line_sets_the_width() {
        let rows = scout_more();
        let widths = [
            (110.0, 0.0),
            (80.0, 0.0),
            (50.0, 0.0),
            (70.0, 0.0),
            (0.0, 0.0),
            (60.0, 0.0),
        ];
        let plan = plan(&rows, &widths);
        assert_eq!(plan.tops, vec![4.0, 34.0, 64.0, 94.0, 124.0, 133.0]);
        assert_eq!(plan.h, 167.0);
        assert_eq!(plan.w, 160.0, "a short menu keeps the least width");
        let wide = plan_with_keys();
        assert_eq!(wide.w, (8.0 + 28.0 + 100.0 + 32.0 + 90.0 + 12.0f32).ceil());
    }

    fn plan_with_keys() -> Plan {
        let rows = [Row::item("Copy path\tCtrl+Shift+C"), Row::item("Open")];
        plan(&rows, &[(100.0, 90.0), (40.0, 0.0)])
    }

    #[test]
    fn a_very_long_label_is_held_to_the_widest_menu() {
        let rows = [Row::item("x")];
        assert_eq!(plan(&rows, &[(5000.0, 0.0)]).w, MAX_W);
    }

    #[test]
    fn only_rows_that_can_be_picked_are_hit() {
        let rows = scout_more();
        let widths = [(0.0, 0.0); 6];
        let plan = plan(&rows, &widths);
        assert_eq!(
            plan.row_at(&rows, 2.0),
            None,
            "the inset above the first row"
        );
        assert_eq!(plan.row_at(&rows, 4.0), Some(0));
        assert_eq!(plan.row_at(&rows, 63.9), Some(1));
        assert_eq!(
            plan.row_at(&rows, 100.0),
            None,
            "the version line is disabled"
        );
        assert_eq!(plan.row_at(&rows, 128.0), None, "the separator");
        assert_eq!(plan.row_at(&rows, 140.0), Some(5));
        assert_eq!(plan.row_at(&rows, 170.0), None, "below the last row");
    }

    #[test]
    fn arrows_skip_what_cant_be_picked_and_wrap() {
        let rows = scout_more();
        assert_eq!(step(&rows, None, true), Some(0));
        assert_eq!(step(&rows, None, false), Some(5));
        assert_eq!(
            step(&rows, Some(2), true),
            Some(5),
            "past the version line and the separator"
        );
        assert_eq!(step(&rows, Some(5), true), Some(0));
        assert_eq!(step(&rows, Some(0), false), Some(5));
        assert_eq!(
            step(&[Row::disabled("only"), Row::Separator], None, true),
            None
        );
        assert_eq!(step(&[], None, true), None);
    }

    #[test]
    fn a_letter_jumps_to_the_next_row_starting_with_it() {
        let rows = scout_more();
        assert_eq!(jump(&rows, None, 'q'), Some(5));
        assert_eq!(jump(&rows, None, 'E'), Some(1));
        // The version line starts with "S" too, but can't be picked.
        assert_eq!(jump(&rows, None, 's'), Some(0));
        assert_eq!(
            jump(&rows, Some(0), 's'),
            Some(0),
            "wraps back to the only match"
        );
        assert_eq!(jump(&rows, None, 'z'), None);
        let twice = [
            Row::item("Copy file"),
            Row::item("Open"),
            Row::item("Copy path"),
        ];
        assert_eq!(jump(&twice, Some(0), 'c'), Some(2));
        assert_eq!(jump(&twice, Some(2), 'c'), Some(0));
    }

    const WORK: Area = Area {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };

    #[test]
    fn a_menu_opens_down_and_right_of_its_point_and_flips_at_the_edges() {
        assert_eq!(
            place_left((100, 100), (200, 300), WORK),
            (100, 100, Opens::Down)
        );
        assert_eq!(
            place_left((900, 100), (200, 300), WORK),
            (700, 100, Opens::Down),
            "no room right: left of it"
        );
        assert_eq!(
            place_left((100, 700), (200, 300), WORK),
            (100, 400, Opens::Up),
            "no room below: above it"
        );
        // Too tall for either side: it opens down and stays inside the work area.
        assert_eq!(
            place_left((100, 200), (200, 790), WORK),
            (100, 10, Opens::Down)
        );
        assert_eq!(
            place_left((-50, 100), (200, 300), WORK).0,
            0,
            "a point left of the work area"
        );
    }

    #[test]
    fn a_monitor_left_of_the_primary_one_places_the_same_way() {
        let work = Area {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1040,
        };
        assert_eq!(
            place_left((-100, 1000), (200, 300), work),
            (-300, 700, Opens::Up)
        );
    }
}
