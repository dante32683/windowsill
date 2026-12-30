//! Opting a window into host backdrop sampling, through user32's undocumented `SetWindowCompositionAttribute`.
//!
//! Every windowsill glass surface (Banners, Flip, Glimpse, Peep, Scout, Stash, and the preview card) needs this one
//! call before its host-backdrop brush shows anything but black. Each app keeps its own composition and drawing code.

use windows::Win32::Foundation::HWND;

/// `WCA_ACCENT_POLICY`: the attribute number that selects an `ACCENT_POLICY` payload. The value and both struct
/// layouts below are not in the Windows SDK; they come from the widely documented reverse-engineered ABI.
const WCA_ACCENT_POLICY: u32 = 19;
/// `ACCENT_ENABLE_HOSTBACKDROP`: the accent state that lets the window's host-backdrop brush sample what is behind it.
const ACCENT_ENABLE_HOSTBACKDROP: u32 = 5;

/// `ACCENT_POLICY`. Only `state` is used: flags, gradient color, and animation id stay zero.
#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    gradient: u32,
    animation: u32,
}

/// `WINDOWCOMPOSITIONATTRIBDATA`: which attribute to set, and a pointer and byte size for its payload.
#[repr(C)]
struct CompositionData {
    attribute: u32,
    data: *mut AccentPolicy,
    size: usize,
}

#[link(name = "user32", kind = "raw-dylib")]
unsafe extern "system" {
    fn SetWindowCompositionAttribute(hwnd: HWND, data: *mut CompositionData) -> i32;
}

/// A desktop window's host-backdrop brush stays black until the window opts in with this accent state.
///
/// Best effort: older Windows versions reject the call and the window still renders, only without the backdrop, so
/// the result is ignored.
pub fn enable_host_backdrop(hwnd: HWND) {
    let mut policy = AccentPolicy {
        state: ACCENT_ENABLE_HOSTBACKDROP,
        flags: 0,
        gradient: 0,
        animation: 0,
    };
    let mut data = CompositionData {
        attribute: WCA_ACCENT_POLICY,
        data: &raw mut policy,
        size: size_of::<AccentPolicy>(),
    };
    // SAFETY: `data` and `policy` match user32's layouts above and both outlive this synchronous call.
    unsafe { SetWindowCompositionAttribute(hwnd, &raw mut data) };
}
