//! Keep an existing app's window, including elevated windows and other desktops.
use super::{icons::Catalog, paths::log, registry::Key};
use banners::{engine::Card, rules::AppRule};
use std::{ffi::c_void, thread, time::Duration};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, PROPERTYKEY},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        System::{
            Com::{
                CLSCTX_ALL, CLSCTX_LOCAL_SERVER, CoAllowSetForegroundWindow, CoCreateInstance,
                IServiceProvider, StructuredStorage::PropVariantClear,
            },
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
            Variant::VT_LPWSTR,
        },
        UI::{
            Input::KeyboardAndMouse::{
                KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, VK_LCONTROL, VK_LEFT,
                VK_LWIN, VK_RIGHT, keybd_event,
            },
            Shell::{
                AO_NOERRORUI, ApplicationActivationManager, IApplicationActivationManager,
                IVirtualDesktopManager,
                PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
                VirtualDesktopManager,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{
        BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, Result, define_interface,
        w,
    },
};

pub fn shell(target: &str) -> bool {
    unsafe {
        let result = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(target),
            None,
            None,
            SW_SHOWNORMAL,
        );
        // ShellExecuteW returns a value greater than 32 on success (Win32 contract).
        let opened = result.0 as isize > 32;
        if !opened {
            log(&format!(
                "couldn't open {target}: ShellExecuteW returned {}",
                result.0 as isize
            ));
        }
        opened
    }
}
/// Brings the card's app to the front or starts it. False when Windows refused, with the reason in the log.
pub fn activate(card: &Card, rule: Option<&AppRule>, catalog: &mut Catalog) -> bool {
    if let Some(target) = rule
        .and_then(|r| r.launch.as_deref())
        .filter(|s| !s.is_empty())
    {
        return shell(target);
    }
    let id = card
        .key
        .sub_app
        .as_ref()
        .and_then(|n| catalog.find_app(n))
        .unwrap_or_else(|| card.app_id().into());
    unsafe {
        if let Some(window) = find(&id) {
            // A failed desktop switch still tries the foreground handoff, as before;
            // only that handoff's result decides whether activation succeeded.
            if another_desktop(window)
                && let Err(e) = switch_desktop(window)
            {
                log(&format!("desktop switch for {id}: {e}"));
            }
            if IsIconic(window).as_bool() {
                // Returns the previous visibility, not an error.
                let _ = ShowWindow(window, SW_RESTORE);
            }
            // Refused also when the window already came to the front, as after the desktop switch.
            let foreground =
                SetForegroundWindow(window).as_bool() || GetForegroundWindow() == window;
            if !foreground {
                log(&format!("foreground refused for {id}"));
            }
            return foreground;
        }
        if id.contains('!') {
            let activated = (|| -> Result<()> {
                let manager: IApplicationActivationManager =
                    CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
                // Optional: without it the app still activates, just possibly behind others.
                let _ = CoAllowSetForegroundWindow(&manager, None);
                manager.ActivateApplication(&HSTRING::from(&id), None, AO_NOERRORUI)?;
                Ok(())
            })();
            match activated {
                Ok(()) => return true,
                Err(error) => log(&format!("activate {id}: {error}")),
            }
        }
        shell(&format!(r"shell:AppsFolder\{id}"))
    }
}
struct Search<'a> {
    id: &'a str,
    found: Option<HWND>,
}
unsafe extern "system" fn enumerate(window: HWND, param: LPARAM) -> BOOL {
    let search = unsafe { &mut *(param.0 as *mut Search) };
    unsafe {
        if !IsWindowVisible(window).as_bool()
            || GetWindow(window, GW_OWNER).is_ok_and(|h| !h.is_invalid())
            || GetWindowLongPtrW(window, GWL_EXSTYLE) & WS_EX_TOOLWINDOW.0 as isize != 0
        {
            return true.into();
        }
        if !belongs(window, search.id) {
            return true.into();
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of_val(&cloaked) as u32,
        )
        .is_ok()
            && cloaked != 0
            && !(cloaked == 2 && another_desktop(window))
        {
            return true.into();
        }
        search.found = Some(window);
        false.into()
    }
}
unsafe fn find(id: &str) -> Option<HWND> {
    let mut search = Search { id, found: None };
    unsafe {
        // `enumerate` returns FALSE to stop at the first match, which EnumWindows reports
        // as an error; `search.found` is the real result.
        let _ = EnumWindows(
            Some(enumerate),
            LPARAM((&mut search as *mut Search) as isize),
        );
    }
    search.found
}
unsafe fn belongs(window: HWND, id: &str) -> bool {
    unsafe {
        if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(window) {
            // PKEY_AppUserModel_ID, propkey.h (the shell's window identity).
            let key = PROPERTYKEY {
                fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
                pid: 5,
            };
            if let Ok(mut value) = store.GetValue(&key) {
                let inner = &value.Anonymous.Anonymous;
                let own = if inner.vt == VT_LPWSTR {
                    inner.Anonymous.pwszVal.to_string().ok()
                } else {
                    None
                };
                // The string was already copied out; a failed clear can only leak it.
                let _ = PropVariantClear(&mut value);
                if let Some(own) = own {
                    return own.eq_ignore_ascii_case(id);
                }
            }
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        // Win32's extended-length Unicode path limit, including the terminating NUL.
        const MAX_PROCESS_PATH_UNITS: usize = 32_768;
        let mut path = [0u16; MAX_PROCESS_PATH_UNITS];
        let mut size = path.len() as u32;
        let status = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(path.as_mut_ptr()),
            &mut size,
        );
        // Best-effort close of a query-only handle; `status` decides the outcome.
        let _ = CloseHandle(process);
        if status.is_err() {
            return false;
        }
        let path = String::from_utf16_lossy(&path[..size as usize]);
        let Some(start) = path.to_lowercase().find(r"\windowsapps\") else {
            return false;
        };
        let folder = path[start + r"\windowsapps\".len()..]
            .split('\\')
            .next()
            .unwrap_or("");
        let parts: Vec<_> = folder.split('_').collect();
        parts.len() >= 3
            && format!("{}_{}", parts[0], parts[parts.len() - 1])
                .eq_ignore_ascii_case(id.split('!').next().unwrap_or(id))
    }
}
pub fn another_desktop(window: HWND) -> bool {
    unsafe {
        CoCreateInstance::<_, IVirtualDesktopManager>(&VirtualDesktopManager, None, CLSCTX_ALL)
            .and_then(|m| m.IsWindowOnCurrentVirtualDesktop(window))
            .is_ok_and(|v| !v.as_bool())
    }
}

// Undocumented Windows 11 IVirtualDesktopManagerInternal ABI retained from
// C# Platform/VirtualDesktops.cs:117-125: SwitchDesktop and FindDesktop follow
// six and eleven method slots after IUnknown, respectively.
// This interface can change between Windows versions; switch_desktop falls back
// to the supported Win+Ctrl+Arrow gesture if querying it fails.
define_interface!(
    DesktopInternal,
    DesktopInternalVtable,
    0x53f5ca0b_158f_4124_900c_057158060b27
);
#[repr(C)]
pub struct DesktopInternalVtable {
    base: IUnknown_Vtbl,
    unused: [usize; 6],
    switch: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    unused2: [usize; 4],
    find: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
}
// C# Platform/VirtualDesktops.cs:98: wait at most 700 ms, sampling every 25 ms.
const DESKTOP_SWITCH_POLL_MS: u64 = 25;
const DESKTOP_SWITCH_POLLS: usize = 28;
// C# Platform/VirtualDesktops.cs:98: space simulated desktop shortcuts by 90 ms.
const DESKTOP_SHORTCUT_DELAY_MS: u64 = 90;
// ImmersiveShell and SID_VirtualDesktopManagerInternal, from the C# port's
// Platform/VirtualDesktops.cs:102-105; the internal ABI is version dependent.
const CLSID_IMMERSIVE_SHELL: GUID = GUID::from_u128(0xc2f03a33_21f5_47fa_b4bb_156362a2f239);
const SID_VIRTUAL_DESKTOP_MANAGER_INTERNAL: GUID =
    GUID::from_u128(0xc5e0cdca_7b6e_41b2_9fc4_d93975cc467b);
fn switch_desktop(window: HWND) -> Result<()> {
    unsafe {
        let manager: IVirtualDesktopManager =
            CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)?;
        let target = manager.GetWindowDesktopId(window)?;
        let instant = (|| -> Result<()> {
            let shell: IServiceProvider =
                CoCreateInstance(&CLSID_IMMERSIVE_SHELL, None, CLSCTX_ALL)?;
            let internal: DesktopInternal =
                shell.QueryService(&SID_VIRTUAL_DESKTOP_MANAGER_INTERNAL)?;
            let mut desktop = std::ptr::null_mut();
            (internal.vtable().find)(internal.as_raw(), &target, &mut desktop).ok()?;
            let desktop = IUnknown::from_raw(desktop);
            (internal.vtable().switch)(internal.as_raw(), desktop.as_raw()).ok()
        })();
        if instant.is_err() {
            log("instant desktop switch unavailable; using shortcut");
            let key =
                Key::open(r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops")?
                    .ok_or_else(windows::core::Error::from_thread)?;
            let (_, ids) = key
                .bytes("VirtualDesktopIDs")?
                .ok_or_else(windows::core::Error::from_thread)?;
            let (_, current) = key
                .bytes("CurrentVirtualDesktop")?
                .ok_or_else(windows::core::Error::from_thread)?;
            let order: Vec<_> = ids
                .as_chunks::<16>()
                .0
                .iter()
                .map(|s| {
                    GUID::from_u128(u128::from_be_bytes([
                        s[3], s[2], s[1], s[0], s[5], s[4], s[7], s[6], s[8], s[9], s[10], s[11],
                        s[12], s[13], s[14], s[15],
                    ]))
                })
                .collect();
            let from = ids
                .as_chunks::<16>()
                .0
                .iter()
                .position(|c| c[..] == current[..])
                .ok_or_else(windows::core::Error::from_thread)? as i32;
            let to = order
                .iter()
                .position(|g| *g == target)
                .ok_or_else(windows::core::Error::from_thread)? as i32;
            let key = |vk, down, extended| {
                keybd_event(
                    vk,
                    0,
                    if down {
                        KEYBD_EVENT_FLAGS(0)
                    } else {
                        KEYEVENTF_KEYUP
                    } | if extended {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    0,
                )
            };
            key(VK_LWIN.0 as u8, true, false);
            key(VK_LCONTROL.0 as u8, true, false);
            for _ in 0..(to - from).abs() {
                let arrow = if to > from {
                    VK_RIGHT.0 as u8
                } else {
                    VK_LEFT.0 as u8
                };
                key(arrow, true, true);
                key(arrow, false, true);
                thread::sleep(Duration::from_millis(DESKTOP_SHORTCUT_DELAY_MS));
            }
            key(VK_LCONTROL.0 as u8, false, false);
            key(VK_LWIN.0 as u8, false, false);
        }
        for _ in 0..DESKTOP_SWITCH_POLLS {
            if manager.IsWindowOnCurrentVirtualDesktop(window)?.as_bool() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(DESKTOP_SWITCH_POLL_MS));
        }
        Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "Desktop switch did not complete",
        ))
    }
}
