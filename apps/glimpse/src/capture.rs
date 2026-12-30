//! Freezes the screen and lists what's on it.

mod gdi;
pub(crate) use gdi::{Dib, ScreenDc};

use crate::naming;
pub(crate) use markup::Shot;
pub(crate) use markup::shot::pixel_count;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, MAX_PATH, POINT, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::*,
        },
        Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
        System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        UI::WindowsAndMessaging::*,
    },
    core::{BOOL, HSTRING, PWSTR, Result},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn between(a: (i32, i32), b: (i32, i32)) -> Self {
        Rect { x: a.0.min(b.0), y: a.1.min(b.1), w: (a.0 - b.0).abs() + 1, h: (a.1 - b.1).abs() + 1 }
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    pub fn within(&self, bounds: Rect) -> Option<Rect> {
        let (l, t) = (self.x.max(bounds.x), self.y.max(bounds.y));
        let (r, b) = ((self.x + self.w).min(bounds.x + bounds.w), (self.y + self.h).min(bounds.y + bounds.h));
        (r > l && b > t).then_some(Rect { x: l, y: t, w: r - l, h: b - t })
    }

    /// The part of this rectangle inside a `width` by `height` area, if any.
    pub fn clamped(&self, width: i32, height: i32) -> Option<Rect> {
        let (l, t) = (self.x.max(0), self.y.max(0));
        let (r, b) = ((self.x + self.w).min(width), (self.y + self.h).min(height));
        (r > l && b > t).then_some(Rect { x: l, y: t, w: r - l, h: b - t })
    }
}

/// The frozen screen: BGRA pixels, top row first. Rectangles are relative to its top-left corner.
pub struct Frame {
    pub origin: (i32, i32),
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
}

impl Frame {
    pub fn crop(&self, r: Rect) -> Option<Shot> {
        let r = r.clamped(self.width, self.height)?;
        let mut pixels = Vec::with_capacity(pixel_count(r.w, r.h).ok()?);
        for row in r.y..r.y + r.h {
            let start = row as usize * self.width as usize + r.x as usize;
            pixels.extend_from_slice(&self.pixels[start..start + r.w as usize]);
        }
        Shot::new(r.w, r.h, pixels).ok()
    }
}

pub fn grab() -> Result<Frame> {
    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let screen = ScreenDc::new()?;
    let dib = Dib::new(screen.0, width, height)?;
    unsafe {
        BitBlt(dib.dc, 0, 0, width, height, Some(screen.0), x, y, SRCCOPY)?;
        // Complete batched GDI writes before reading the DIB's memory directly.
        GdiFlush().ok()?;
    }
    // GDI leaves the alpha byte undefined (often 0); every captured pixel is opaque.
    const OPAQUE: u32 = 0xFF00_0000;
    let pixels = dib.pixels().iter().map(|p| p | OPAQUE).collect();
    Ok(Frame { origin: (x, y), width, height, pixels })
}

/// A 32-bit top-down bitmap description.
pub fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32, // one BGRA u32 per pixel, the layout `Frame` holds
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

pub struct Win {
    pub handle: isize,
    pub bounds: Rect,
}

/// Whether `hwnd` is a layered window whose whole-window alpha is 0: invisible, yet it would win picking and name the
/// file. A layered window with per-pixel alpha (`UpdateLayeredWindow`) reports no alpha here and is kept, since its
/// transparency can't be read without capturing it.
fn is_invisible_layered(hwnd: HWND, ex: u32) -> bool {
    if ex & WS_EX_LAYERED.0 == 0 {
        return false;
    }
    let (mut alpha, mut flags) = (0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
    // Fails for a layered window that never set attributes; then it has no whole-window alpha to be zero.
    let read = unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)) };
    fully_transparent(read.is_ok(), flags.0, alpha)
}

/// `LWA_ALPHA` set with an alpha of 0, from a successful `GetLayeredWindowAttributes`.
fn fully_transparent(read: bool, flags: u32, alpha: u8) -> bool {
    read && flags & LWA_ALPHA.0 != 0 && alpha == 0
}

unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
    unsafe {
        let list = &mut *(list.0 as *mut (Vec<Win>, (i32, i32)));
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let mut cloaked = 0u32;
        // DWMWA_CLOAKED is a DWORD of reasons; if DWM can't say, the window counts as not cloaked.
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &raw mut cloaked as *mut _, size_of::<u32>() as u32);
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let tool = ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0;
        if cloaked != 0 || tool || ex & WS_EX_TRANSPARENT.0 != 0 || is_invisible_layered(hwnd, ex) {
            return true.into();
        }
        // Long enough for the two shell class names below; a longer name can't match them anyway.
        let mut class = [0u16; 32];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if class == "Progman" || class == "WorkerW" {
            return true.into();
        }
        let mut r = RECT::default();
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &raw mut r as *mut _, size_of::<RECT>() as u32).is_err() {
            return true.into();
        }
        if r.right > r.left && r.bottom > r.top {
            let (ox, oy) = list.1;
            let bounds = Rect { x: r.left - ox, y: r.top - oy, w: r.right - r.left, h: r.bottom - r.top };
            list.0.push(Win { handle: hwnd.0 as isize, bounds });
        }
        true.into()
    }
}

/// Visible windows, front to back, in frame coordinates.
pub fn windows_on_screen(origin: (i32, i32)) -> Vec<Win> {
    let mut list: (Vec<Win>, (i32, i32)) = (Vec::new(), origin);
    unsafe {
        // `collect` never stops the walk, so a failure means Windows couldn't list windows; the picker then
        // offers monitors only, which is still usable.
        let _ = EnumWindows(Some(collect), LPARAM(&raw mut list as isize));
    }
    list.0
}

/// The monitor under a frame-relative point, as a rectangle in frame coordinates.
pub fn monitor_at(frame: &Frame, x: i32, y: i32) -> Rect {
    unsafe {
        let pt = POINT { x: x + frame.origin.0, y: y + frame.origin.1 };
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcMonitor;
            return Rect { x: r.left - frame.origin.0, y: r.top - frame.origin.1, w: r.right - r.left, h: r.bottom - r.top };
        }
        Rect { x: 0, y: 0, w: frame.width, h: frame.height }
    }
}

fn description_of(exe: &str) -> Option<String> {
    unsafe {
        let path = HSTRING::from(exe);
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, data.as_mut_ptr() as *mut _).ok()?;
        let mut value = std::ptr::null_mut();
        let mut len = 0u32;
        VerQueryValueW(data.as_ptr() as *const _, &HSTRING::from(r"\VarFileInfo\Translation"), &mut value, &mut len).ok().ok()?;
        if len < 4 {
            return None;
        }
        let (lang, page) = (*(value as *const u16), *(value as *const u16).add(1));
        let key = HSTRING::from(format!(r"\StringFileInfo\{lang:04x}{page:04x}\FileDescription"));
        VerQueryValueW(data.as_ptr() as *const _, &key, &mut value, &mut len).ok().ok()?;
        let text = std::slice::from_raw_parts(value as *const u16, len as usize);
        Some(String::from_utf16_lossy(text).trim_end_matches('\0').to_owned())
    }
}

pub(crate) fn exe_of(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; MAX_PATH as usize * 2];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        // A handle we just opened; closing it can't meaningfully fail.
        let _ = CloseHandle(process);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn title_of(hwnd: HWND) -> Option<String> {
    // Only the last " - " part becomes a file-name label, capped far shorter (`naming::MAX_LABEL`), so a
    // longer title cut here loses nothing.
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    let title = String::from_utf16_lossy(&buf[..n]);
    title.rsplit(" - ").next().map(str::to_owned)
}

/// A short label for the app at the middle of the selection.
pub fn app_at(windows: &[Win], x: i32, y: i32) -> Option<String> {
    let win = windows.iter().find(|w| w.bounds.contains(x, y))?;
    let hwnd = HWND(win.handle as *mut _);
    let exe = exe_of(hwnd);
    // Store apps all run inside ApplicationFrameHost, so its name says nothing; their title does.
    let hosted = exe.as_deref().is_none_or(|e| e.to_ascii_lowercase().ends_with("applicationframehost.exe"));
    let text = if hosted {
        title_of(hwnd)
    } else {
        let exe = exe?;
        description_of(&exe)
            .filter(|d| !d.trim().is_empty())
            .or_else(|| std::path::Path::new(&exe).file_stem().map(|s| s.to_string_lossy().into_owned()))
    };
    naming::app_label(&text?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersection_respects_offset_bounds() {
        // Offset monitor bounds and sample selections in pixels.
        const BOUNDS: Rect = Rect { x: 100, y: -100, w: 200, h: 200 };
        const INSIDE: Rect = Rect { x: 150, y: -50, w: 50, h: 50 };
        const PARTIAL: Rect = Rect { x: 50, y: -150, w: 100, h: 100 };
        const CUT: Rect = Rect { x: 100, y: -100, w: 50, h: 50 };
        const OUTSIDE: Rect = Rect { x: 0, y: 0, w: 50, h: 50 };
        assert_eq!(INSIDE.within(BOUNDS), Some(INSIDE));
        assert_eq!(PARTIAL.within(BOUNDS), Some(CUT));
        assert_eq!(OUTSIDE.within(BOUNDS), None);
    }

    #[test]
    fn image_sizes_reject_nonpositive_and_overflowing_storage() {
        assert!(pixel_count(0, 10).is_err());
        assert!(pixel_count(-1, -1).is_err());
        assert!(pixel_count(i32::MAX, i32::MAX).is_err());
        assert!(pixel_count(32768, 32768).is_err());
        assert_eq!(pixel_count(7680, 2160).unwrap(), 16_588_800);
        assert!(Shot::new(2, 2, vec![0; 3]).is_err());
        assert!(Shot::new(2, 2, vec![0; 4]).is_ok());
    }

    #[test]
    fn only_a_read_whole_window_alpha_of_zero_counts_as_invisible() {
        assert!(fully_transparent(true, LWA_ALPHA.0, 0));
        assert!(!fully_transparent(true, LWA_ALPHA.0, 1));
        // A color-key-only window has no alpha to read, whatever the byte holds.
        assert!(!fully_transparent(true, LWA_COLORKEY.0, 0));
        assert!(!fully_transparent(false, LWA_ALPHA.0, 0));
    }

    #[test]
    fn drag_works_in_any_direction() {
        assert_eq!(Rect::between((10, 20), (5, 40)), Rect { x: 5, y: 20, w: 6, h: 21 });
    }

    #[test]
    fn clamps_to_the_frame() {
        let r = Rect { x: -5, y: 90, w: 20, h: 20 };
        assert_eq!(r.clamped(100, 100), Some(Rect { x: 0, y: 90, w: 15, h: 10 }));
        assert_eq!(Rect { x: 200, y: 0, w: 5, h: 5 }.clamped(100, 100), None);
    }

    #[test]
    fn crop_takes_the_right_pixels() {
        let frame = Frame { origin: (0, 0), width: 3, height: 2, pixels: vec![1, 2, 3, 4, 5, 6] };
        let shot = frame.crop(Rect { x: 1, y: 0, w: 2, h: 2 }).unwrap();
        assert_eq!(shot.pixels, vec![2, 3, 5, 6]);
    }
}
