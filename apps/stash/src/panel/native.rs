//! Native semantics for the painted More button: accessibility, invocation, and the hover message its tooltip
//! waits for (the tooltip itself is the panel's `sill::tip::Hover`).

use super::*;
use windows::Win32::UI::{
    Controls::WM_MOUSEHOVER,
    Input::KeyboardAndMouse::{VK_M, VK_SPACE},
    Shell::{DefSubclassProc, SetWindowSubclass},
};

pub(super) const MORE_KEY: u16 = VK_M.0;
/// More's tooltip: its name and key, as Scout's More has.
pub(super) const MORE_TOOLTIP: &str = "More (Ctrl+M)";

pub(super) fn more_rect() -> D2D_RECT_F {
    let right = PANEL_W - PAD - MORE_INSET;
    rect(right - MORE_W, PAD + MORE_INSET, right, PAD + SEARCH_H - MORE_INSET)
}

pub(super) fn query_rect() -> D2D_RECT_F {
    rect(PAD + QUERY_INSET, PAD, more_rect().left - QUERY_RIGHT_GAP, PAD + SEARCH_H)
}

pub(crate) fn in_query(x: f32, y: f32) -> bool {
    let r = query_rect();
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

unsafe extern "system" fn more_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
    if matches!(msg, WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP) {
        // SAFETY: the control and parent are live HWNDs on this window thread; the POINT is stack-owned.
        if let Ok(parent) = unsafe { GetParent(hwnd) } {
            let mut point = POINT::default();
            if unsafe { GetCursorPos(&mut point) }.is_ok() && unsafe { ScreenToClient(parent, &mut point) }.as_bool() {
                if msg == WM_MOUSEMOVE {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    // Tracking the child avoids a synthetic parent leave clearing More's hover on every move.
                    // Failure affects hover feedback only; subsequent moves/deactivation refresh it.
                    let _ = unsafe { TrackMouseEvent(&mut track) };
                    sill::tip::arm_hover(hwnd);
                    let (x, y) = body_dip(point.x, point.y, SCALE.get());
                    app::push(Event::Panel(Input::Move(x, y, sill::pointer::moved())));
                    return LRESULT(0);
                }
                let coordinates = LPARAM(((point.y as u16 as u32) << 16 | point.x as u16 as u32) as isize);
                return unsafe { SendMessageW(parent, msg, Some(wparam), Some(coordinates)) };
            }
        }
    }
    if msg == BM_CLICK {
        // Accessibility Invoke (and BM_CLICK callers) arrive here; the button's own click handling is
        // bypassed above, since it would read the pointer position instead of the button.
        if let Ok(parent) = unsafe { GetParent(hwnd) } {
            return unsafe { SendMessageW(parent, WM_COMMAND, Some(WPARAM(MORE_CONTROL_ID)), Some(LPARAM(hwnd.0 as isize))) };
        }
    }
    if msg == WM_MOUSEHOVER {
        app::push(Event::Panel(Input::MoreRest));
        return LRESULT(0);
    }
    if msg == windows::Win32::UI::Controls::WM_MOUSELEAVE {
        app::push(Event::Panel(Input::Leave));
        return LRESULT(0);
    }
    if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR)
        && let Ok(parent) = unsafe { GetParent(hwnd) }
    {
        // Pointer input keeps focus on the panel. If an accessibility client focuses this button,
        // Enter and Space still invoke it, and the panel retains its search/preview/Esc keys.
        if msg == WM_KEYDOWN && matches!(wparam.0 as u16, value if value == VK_RETURN.0 || value == VK_SPACE.0) {
            return unsafe { SendMessageW(parent, WM_COMMAND, Some(WPARAM(MORE_CONTROL_ID)), Some(LPARAM(hwnd.0 as isize))) };
        }
        if msg == WM_CHAR && (wparam.0 == usize::from(b' ') || wparam.0 == usize::from(b'\r')) {
            return LRESULT(0);
        }
        return unsafe { SendMessageW(parent, msg, Some(wparam), Some(lparam)) };
    }
    if msg == WM_ERASEBKGND {
        // The composition surface paints this owner-drawn button, including all feedback.
        return LRESULT(1);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

pub(super) struct MoreControl {
    button: HWND,
}

impl MoreControl {
    pub(super) fn new(parent: HWND) -> Result<Self> {
        // SAFETY: the child HWND belongs to parent and Windows owns its native button accessibility provider.
        unsafe {
            let button = CreateWindowExW(
                WS_EX_TRANSPARENT,
                w!("BUTTON"),
                w!("More"),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_OWNERDRAW as u32),
                0,
                0,
                1,
                1,
                Some(parent),
                Some(HMENU(MORE_CONTROL_ID as *mut _)),
                None,
                None,
            )?;
            let result = SetWindowSubclass(button, Some(more_proc), MORE_CONTROL_ID, 0).ok().map(|()| Self { button });
            if result.is_err() {
                // Preserve the subclass failure; the parent also owns and will destroy this child HWND.
                let _ = DestroyWindow(button);
            }
            result
        }
    }

    /// Puts the button over the painted More at `scale`, the shadow's `room` in from the window's corner.
    pub(super) fn resize(&self, scale: f32, room: sill::shadow::Room) -> Result<()> {
        let r = more_rect();
        // SAFETY: button remains a live child of Panel for this wrapper's lifetime.
        unsafe {
            SetWindowPos(
                self.button,
                None,
                room.side + (r.left * scale).round() as i32,
                room.top + (r.top * scale).round() as i32,
                ((r.right - r.left) * scale).round() as i32,
                ((r.bottom - r.top) * scale).round() as i32,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        }
    }
}

impl Drop for MoreControl {
    fn drop(&mut self) {
        // DestroyWindow(parent) also destroys this window; the redundant call safely fails after that.
        unsafe {
            let _ = DestroyWindow(self.button);
        }
    }
}
