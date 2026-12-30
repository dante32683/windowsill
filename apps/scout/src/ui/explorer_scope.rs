//! Read the foreground Explorer tab's filesystem folder. Namespace views and COM failures have no scope.
use std::path::PathBuf;
use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, IServiceProvider},
            Variant::VARIANT,
        },
        UI::{
            Shell::{
                IFolderView2, IPersistFolder2, IShellBrowser, IShellItem, IShellWindows,
                SHCreateItemFromIDList, SID_STopLevelBrowser, SIGDN_FILESYSPATH, ShellWindows,
            },
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetClassNameW, GetForegroundWindow, IsWindowVisible,
            },
        },
    },
    core::Interface,
};

/// Scout's UI thread already owns an OLE apartment. Only a CabinetWClass window can supply a scope.
pub(super) fn foreground_folder() -> Option<PathBuf> {
    let front = unsafe { GetForegroundWindow() };
    // Win32 window class names have a 256-character maximum, including the terminator.
    const CLASS_UNITS: usize = 256;
    let mut class = [0; CLASS_UNITS];
    let count = unsafe { GetClassNameW(front, &mut class) };
    if String::from_utf16_lossy(&class[..count as usize]) != "CabinetWClass" {
        return None;
    }
    lookup(front)
}

fn lookup(front: HWND) -> Option<PathBuf> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        for index in 0..windows.Count().ok()? {
            let Ok(item) = windows.Item(&VARIANT::from(index)) else {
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
            // Tabs have separate browser windows; the active tab is the visible one rooted at the foreground HWND.
            if (window != front && GetAncestor(window, GA_ROOT) != front)
                || !IsWindowVisible(window).as_bool()
            {
                continue;
            }
            let shell_view = browser.QueryActiveShellView().ok()?;
            let view: IFolderView2 = shell_view.cast().ok()?;
            let folder: IPersistFolder2 = view.GetFolder().ok()?;
            let id = folder.GetCurFolder().ok()?;
            if id.is_null() {
                return None;
            }
            let item: windows::core::Result<IShellItem> = SHCreateItemFromIDList(id);
            CoTaskMemFree(Some(id.cast()));
            let item = item.ok()?;
            let path = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let text = path.to_string().ok();
            CoTaskMemFree(Some(path.0.cast()));
            return text.as_deref().and_then(filesystem_folder);
        }
    }
    None
}

/// Accept absolute disk and UNC paths only. Libraries and namespace IDs don't define one recursive scope.
fn filesystem_folder(path: &str) -> Option<PathBuf> {
    let bytes = path.as_bytes();
    let drive =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\';
    let unc = path.strip_prefix(r"\\").is_some_and(|rest| {
        let mut parts = rest.split('\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        !server.is_empty() && server != "." && server != "?" && !share.is_empty()
    });
    if !(drive || unc) || path.contains('\0') || path.to_ascii_lowercase().ends_with(".library-ms")
    {
        return None;
    }
    Some(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_absolute_filesystem_paths_scope_explorer() {
        for path in [
            r"C:\",
            r"D:\My files\project",
            r"\\server\share",
            r"\\server\share\folder",
        ] {
            assert_eq!(filesystem_folder(path), Some(path.into()), "{path}");
        }
        for path in [
            "",
            "This PC",
            "Home",
            "Recycle Bin",
            "Desktop",
            r"shell:Libraries",
            r"::{GUID}",
            r"C:relative",
            r"\relative",
            r"\\server",
            r"\\server\",
            r"\\?\C:\folder",
            r"\\.\device",
            r"C:\Users\you\Documents.library-ms",
            "C:\\bad\0path",
            "file:///C:/Users",
        ] {
            assert_eq!(filesystem_folder(path), None, "{path}");
        }
    }
}
