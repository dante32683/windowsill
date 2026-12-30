//! A folder in a new Explorer window on the monitor of the window that asked, optionally with one item selected:
//! Scout's Show in folder and folder Open, and Glimpse's folder button. Explorer's own ways to show an item reuse
//! a window that already shows its folder, wherever it is: `SHOpenFolderAndSelectItems` (Scout's Show in folder
//! until 2026-11-21) selected the file in a window on the user's other monitor, and no documented call promises a new
//! window with an item selected (researched 2026-11-21). So this opens one with the `opennewwindow` verb, through
//! the desktop's Explorer like every launch here (`launch.rs`), finds it among the shell's windows, moves it to the
//! asking window's monitor if Explorer put it elsewhere (Explorer puts every new window on the primary monitor,
//! wherever the pointer is: a desktop PC, 2026-11-21), and selects the item once the folder's view lists it. The verb
//! also takes a folder past `MAX_PATH` (a 291-character one on a desktop PC, 2026-11-21).

use std::{
    ffi::{OsStr, OsString},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
            MonitorFromWindow,
        },
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, IBindCtx, IServiceProvider},
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                Common::ITEMIDLIST, IFolderView2, ILFindLastID, ILFree, IShellBrowser,
                IShellWindows, SHParseDisplayName, SID_STopLevelBrowser, SVGIO_SELECTION,
                SVSI_DESELECTOTHERS, SVSI_ENSUREVISIBLE, SVSI_FOCUSED, SVSI_SELECT, ShellWindows,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetCursorPos, GetWindowRect, IsZoomed, SW_MAXIMIZE,
                SW_RESTORE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
                ShowWindow,
            },
        },
    },
    core::{Interface, PCWSTR, Result},
};

/// How long the new window has to appear and list the item. A folder on a sleeping disk can take longer; the
/// window then shows without the selection.
const WAIT: Duration = Duration::from_secs(5);
/// How often the shell's windows and the new view are looked at meanwhile.
const POLL: Duration = Duration::from_millis(15);

/// Opens `folder` in a new Explorer window on the monitor of `near` (a window handle as an integer; 0 for the
/// pointer's monitor) and selects `select` in it. Waits for all of that, up to `WAIT`: for a worker thread with a
/// single-threaded COM apartment, never a UI thread. Only a launch Explorer refused is an error; a window that
/// didn't show up in time, or showed without the selection, is logged, since the folder may be open anyway.
pub fn folder_window(folder: &Path, select: Option<&Path>, near: isize) -> Result<()> {
    // SAFETY: plain COM call on the caller's apartment.
    let windows: IShellWindows = match unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }
    {
        Ok(windows) => windows,
        Err(error) => {
            crate::log::note(&format!(
                "launch: no shell window list ({error}); asking Explorer plainly"
            ));
            return plainly(folder, select);
        }
    };
    let before: Vec<HWND> = browsers(&windows)
        .into_iter()
        .map(|(window, _)| window)
        .collect();
    if let Err(error) = super::run_with("opennewwindow", folder.as_os_str(), OsStr::new("")) {
        crate::log::note(&format!(
            "launch: opennewwindow failed for {} ({error}); asking Explorer plainly",
            folder.display()
        ));
        return plainly(folder, select);
    }
    let deadline = Instant::now() + WAIT;
    let Some((window, browser)) = poll(deadline, || {
        browsers(&windows)
            .into_iter()
            .find(|(w, _)| !before.contains(w))
    }) else {
        crate::log::note(&format!(
            "launch: no new Explorer window for {} within {WAIT:?}",
            folder.display()
        ));
        return Ok(());
    };
    move_to_monitor(window, near);
    let Some(item) = select else { return Ok(()) };
    let selected = ItemId::parse(item)
        .is_some_and(|item| poll(deadline, || item.select_in(&browser).then_some(())).is_some());
    if !selected {
        crate::log::note(&format!(
            "launch: {} opened, but {} wasn't selected within {WAIT:?}",
            folder.display(),
            item.display()
        ));
    }
    Ok(())
}

/// Explorer's own way, in whichever window it picks: a folder that has no `opennewwindow` verb still opens.
fn plainly(folder: &Path, select: Option<&Path>) -> Result<()> {
    let Some(item) = select else {
        return super::run_with("open", folder.as_os_str(), OsStr::new(""));
    };
    // Built from the path's own units, so a lone surrogate reaches Explorer as it is, and quoted, so a name with
    // spaces or commas stays whole.
    let units: Vec<u16> =
        r#"/select,""#.encode_utf16().chain(item.as_os_str().encode_wide()).chain([u16::from(b'"')]).collect();
    super::run_with(
        "open",
        OsStr::new("explorer.exe"),
        &OsString::from_wide(&units),
    )
}

/// Calls `look` every `POLL` until it gives something or `deadline` passes.
fn poll<T>(deadline: Instant, mut look: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(found) = look() {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

/// Every Explorer folder view the shell lists, by its browser's window: a tab in a tabbed window, so a new tab in
/// an existing window counts as new too.
fn browsers(windows: &IShellWindows) -> Vec<(HWND, IShellBrowser)> {
    let mut found = Vec::new();
    // SAFETY: plain COM calls on the shell's window list; an entry that fails a call is skipped.
    unsafe {
        let Ok(count) = windows.Count() else {
            return found;
        };
        for i in 0..count {
            let Ok(item) = windows.Item(&VARIANT::from(i)) else {
                continue;
            };
            let Ok(provider) = item.cast::<IServiceProvider>() else {
                continue;
            };
            let Ok(browser) = provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) else {
                continue;
            };
            let Ok(window) = browser.GetWindow() else {
                continue;
            };
            found.push((window, browser));
        }
    }
    found
}

/// Moves the top-level window holding `browser_window` onto the monitor of `near` (the pointer's for 0), centered
/// in its work area at the same size (smaller if it doesn't fit), unless it is there already. A maximized window is
/// restored for the move and maximized again there. Explorer, a per-monitor DPI aware app, rescales itself when
/// the monitors' scales differ.
fn move_to_monitor(browser_window: HWND, near: isize) {
    // SAFETY: plain Win32 calls on window handles; a window that went meanwhile only fails them.
    unsafe {
        let window = GetAncestor(browser_window, GA_ROOT);
        let target = if near == 0 {
            let mut pointer = POINT::default();
            let _ = GetCursorPos(&mut pointer);
            MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(HWND(near as *mut _), MONITOR_DEFAULTTONEAREST)
        };
        if MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) == target {
            return;
        }
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(target, &mut info).as_bool() {
            return;
        }
        let maximized = IsZoomed(window).as_bool();
        if maximized {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        let mut rect = RECT::default();
        if GetWindowRect(window, &mut rect).is_err() {
            return;
        }
        let work = info.rcWork;
        let (w, h) = (
            (rect.right - rect.left).min(work.right - work.left),
            (rect.bottom - rect.top).min(work.bottom - work.top),
        );
        let (x, y) = (
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
        );
        // Asynchronous, so a busy Explorer never holds the caller.
        let _ = SetWindowPos(
            window,
            None,
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
        if maximized {
            let _ = ShowWindow(window, SW_MAXIMIZE);
        }
    }
}

/// The item to select, as the shell's full item ID list, freed on drop.
struct ItemId(*mut ITEMIDLIST);

impl ItemId {
    /// None when the shell can't name `path` (it went meanwhile).
    fn parse(path: &Path) -> Option<ItemId> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut list = std::ptr::null_mut();
        // SAFETY: `wide` is a terminated string that outlives the call, and `list` receives the allocation. The
        // shell refuses `\\?\` names but takes a plain long path.
        unsafe {
            SHParseDisplayName(PCWSTR(wide.as_ptr()), None::<&IBindCtx>, &mut list, 0, None).ok()?
        };
        Some(ItemId(list))
    }

    /// Selects the item alone in `browser`'s current view, focused and scrolled into sight. False while the view
    /// isn't there yet or doesn't list the item, which the caller tries again.
    fn select_in(&self, browser: &IShellBrowser) -> bool {
        // SAFETY: `self.0` is a valid list while `self` lives; the view's items are relative to its folder, so the
        // list's last part names the item.
        unsafe {
            let Ok(view) = browser
                .QueryActiveShellView()
                .and_then(|view| view.cast::<IFolderView2>())
            else {
                return false;
            };
            let child = ILFindLastID(self.0) as *const ITEMIDLIST;
            let flags =
                (SVSI_SELECT.0 | SVSI_DESELECTOTHERS.0 | SVSI_FOCUSED.0 | SVSI_ENSUREVISIBLE.0)
                    as u32;
            view.SelectAndPositionItems(1, &child, None, flags).is_ok()
                && view
                    .ItemCount(SVGIO_SELECTION)
                    .is_ok_and(|count| count == 1)
        }
    }
}

impl Drop for ItemId {
    fn drop(&mut self) {
        // SAFETY: SHParseDisplayName allocated the list; it is freed once.
        unsafe { ILFree(Some(self.0.cast_const())) };
    }
}
