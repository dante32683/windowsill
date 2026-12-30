//! Monitor queries: which monitor a stack of cards uses (`placement::ShowOn`), its work area and DPI, and
//! whether a full screen window sits on another monitor. The decisions are pure in `banners::placement`.
use banners::placement::{self, PixelRect, ShowOn};
use windows::{
    Win32::{
        Foundation::{LPARAM, POINT, RECT},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONULL,
            MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
        },
        UI::{
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowRect},
        },
    },
    core::BOOL,
};

/// One monitor's rectangles in physical pixels and its scale (its effective DPI over 96).
#[derive(Clone, Copy, Debug)]
pub struct Display {
    pub handle: HMONITOR,
    pub monitor: PixelRect,
    pub work: PixelRect,
    pub scale: f64,
}

fn rect(r: RECT) -> PixelRect {
    PixelRect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
}

/// The monitor's rectangles and scale, or None when the handle no longer names a monitor (it was unplugged).
pub fn info(handle: HMONITOR) -> Option<Display> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool() {
        return None;
    }
    let (mut dpi, mut _dpi_y) = (0, 0);
    // A failed DPI read leaves 0, which the max below turns into 100% scale.
    let _ = unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut _dpi_y) };
    Some(Display {
        handle,
        monitor: rect(info.rcMonitor),
        work: rect(info.rcWork),
        scale: (dpi as f64).max(placement::LOGICAL_DPI) / placement::LOGICAL_DPI,
    })
}

pub fn primary() -> HMONITOR {
    // The primary monitor's top-left corner is the virtual screen's origin.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

fn some(handle: HMONITOR) -> Option<HMONITOR> {
    (!handle.is_invalid()).then_some(handle)
}

fn under_pointer() -> Option<HMONITOR> {
    let mut point = POINT::default();
    // Fails only off the input desktop (lock or UAC screen); the caller falls back to the primary.
    unsafe { GetCursorPos(&mut point) }.ok()?;
    some(unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONULL) })
}

fn of_active_window() -> Option<HMONITOR> {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return None;
    }
    some(unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) })
}

/// The monitor for the next layout: `showing_on` while a stack is on screen and that monitor still exists,
/// otherwise the one `show_on` names now.
pub fn choose(show_on: ShowOn, showing_on: Option<HMONITOR>) -> HMONITOR {
    let kept = showing_on.filter(|&m| info(m).is_some());
    // Read only what the setting needs: a foreground lookup costs nothing, but there is no reason to make it.
    let pointer = (show_on == ShowOn::Pointer && kept.is_none())
        .then(under_pointer)
        .flatten();
    let active = (show_on == ShowOn::ActiveWindow && kept.is_none())
        .then(of_active_window)
        .flatten();
    placement::choose_monitor(show_on, kept, primary(), pointer, active)
}

/// Every monitor's display, for sizing the window pool.
pub fn all() -> Vec<Display> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // `list` is the Vec below, alive for the whole synchronous enumeration.
        let list = unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) };
        list.push(monitor);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = vec![];
    // On failure the list is whatever was enumerated; the caller adds the primary.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(add),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        )
    };
    handles.into_iter().filter_map(info).collect()
}

/// True when the foreground window fills a monitor other than `target`: a full screen app there doesn't
/// quiet cards shown on `target` (`banners::rules::state_for_card_monitor`).
pub fn full_screen_elsewhere(target: HMONITOR) -> bool {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return false;
    }
    let Some(display) =
        some(unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) }).and_then(info)
    else {
        return false;
    };
    let mut bounds = RECT::default();
    if unsafe { GetWindowRect(window, &mut bounds) }.is_err() {
        return false;
    }
    display.handle != target && placement::fills(rect(bounds), display.monitor)
}
