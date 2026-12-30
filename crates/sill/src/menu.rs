//! Makes the process's Win32 popup menus dark for the windowsill apps, whose surfaces are always dark.
//!
//! Win32 popup menus stay light unless the process opts in through two undocumented `uxtheme.dll`
//! exports (by ordinal) that Explorer uses. When either is
//! missing, menus keep the light look.

use std::sync::Once;
use windows::{
    Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    core::{PCSTR, w},
};

/// `uxtheme.dll`'s unnamed `SetPreferredAppMode` export, as Explorer calls it.
const SET_PREFERRED_APP_MODE_ORDINAL: usize = 135;
/// `uxtheme.dll`'s unnamed `FlushMenuThemes` export.
const FLUSH_MENU_THEMES_ORDINAL: usize = 136;
/// `PreferredAppMode::ForceDark`.
const FORCE_DARK: i32 = 2;

static ONCE: Once = Once::new();

/// Opts the process into dark menus; call before the first popup menu.
pub fn force_dark_menus() {
    // SAFETY: We load the system copy of uxtheme and call only non-null exports. On the
    // supported Windows 11 builds, ordinals 135 and 136 have the system ABIs below. This
    // relies on that undocumented ordinal/ABI contract remaining stable; presence alone
    // cannot verify it. Keep the module loaded for the lifetime of these function pointers.
    ONCE.call_once(|| unsafe {
        let Ok(module) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        else {
            return;
        };
        let (Some(set_mode), Some(flush)) = (
            GetProcAddress(module, PCSTR(SET_PREFERRED_APP_MODE_ORDINAL as *const u8)),
            GetProcAddress(module, PCSTR(FLUSH_MENU_THEMES_ORDINAL as *const u8)),
        ) else {
            return;
        };
        // On supported builds these are SetPreferredAppMode(i32) -> i32 and FlushMenuThemes().
        let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
        let flush: unsafe extern "system" fn() = std::mem::transmute(flush);
        set_mode(FORCE_DARK);
        flush();
    });
}
