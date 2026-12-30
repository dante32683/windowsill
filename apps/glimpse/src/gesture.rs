//! Windows' own gesture settings, so a drag or double-click here feels like everywhere else on the PC.

use windows::Win32::{
    Foundation::HWND,
    UI::{
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::KeyboardAndMouse::GetDoubleClickTime,
        WindowsAndMessaging::{SM_CXDOUBLECLK, SM_CXDRAG, SM_CYDOUBLECLK, SM_CYDRAG, USER_DEFAULT_SCREEN_DPI},
    },
};

fn metric(index: windows::Win32::UI::WindowsAndMessaging::SYSTEM_METRICS_INDEX, hwnd: HWND) -> i32 {
    unsafe {
        // GetDpiForWindow returns 0 for an invalid window; fall back to 100% scale.
        let dpi = match GetDpiForWindow(hwnd) {
            0 => USER_DEFAULT_SCREEN_DPI,
            dpi => dpi,
        };
        GetSystemMetricsForDpi(index, dpi).max(1)
    }
}

/// How far the pointer may move from a press, in this window's pixels, before it counts as a drag.
pub fn drag_threshold(hwnd: HWND) -> (i32, i32) {
    (metric(SM_CXDRAG, hwnd), metric(SM_CYDRAG, hwnd))
}

/// The box a second click has to land in to make a double-click, in this window's pixels.
pub fn double_click_box(hwnd: HWND) -> (i32, i32) {
    (metric(SM_CXDOUBLECLK, hwnd), metric(SM_CYDOUBLECLK, hwnd))
}

/// The double-click time from Mouse settings (500 ms unless changed).
pub fn double_click_ms() -> u32 {
    unsafe { GetDoubleClickTime() }
}

/// Whether the pointer has left the box around `start` (the box is `limit` on either side).
pub fn beyond(start: (i32, i32), at: (i32, i32), limit: (i32, i32)) -> bool {
    (at.0 - start.0).abs() > limit.0 || (at.1 - start.1).abs() > limit.1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_inside_the_box_is_not_a_drag() {
        assert!(!beyond((10, 10), (14, 6), (4, 4)));
        assert!(beyond((10, 10), (15, 10), (4, 4)));
        assert!(beyond((10, 10), (10, 2), (8, 4)) && !beyond((10, 10), (2, 10), (8, 4)));
    }
}
