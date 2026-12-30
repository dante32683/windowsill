//! The panel's window: its class and window procedure, which turns window messages into the panel's input, and
//! the frame it draws itself (`sill::shadow`): mouse points are taken from the panel's own corner, inside the
//! shadow's room, and the room takes no pointer input of its own.

use super::*;

/// Unicode UTF-16 high/low surrogate code-unit ranges used by WM_CHAR.
const HIGH_SURROGATES: Range<u16> = 0xD800..0xDC00;
const LOW_SURROGATES: Range<u16> = 0xDC00..0xE000;

/// A mouse message's client point as DIPs from the panel's own top-left corner, inside the shadow's room.
fn dip(lparam: LPARAM, scale: f32) -> (f32, f32) {
    body_dip(i32::from(lparam.0 as i16), i32::from((lparam.0 >> 16) as i16), scale)
}

/// A point in the window's client pixels as DIPs from the panel's own top-left corner.
pub(super) fn body_dip(x: i32, y: i32, scale: f32) -> (f32, f32) {
    let (x, y) = ROOM.get().body_point((x, y));
    (x as f32 / scale, y as f32 / scale)
}

/// What a WM_NCHITTEST's screen point is on: the panel, or the shadow's room around it, which takes no pointer input
/// of its own (`HTNOWHERE`); a press there closes the panel, as a press on another window does (`dismiss.rs`).
fn hit(hwnd: HWND, lparam: LPARAM) -> u32 {
    let mut client = POINT { x: i32::from(lparam.0 as i16), y: i32::from((lparam.0 >> 16) as i16) };
    // SAFETY: `client` is a live stack POINT. On failure it keeps the screen point, which misses the body and reads as
    // the room: the panel then takes no press it can't place.
    let _ = unsafe { ScreenToClient(hwnd, &mut client) };
    if ROOM.get().on_body((client.x, client.y), BODY_PX.get()) { HTCLIENT } else { HTNOWHERE }
}

/// Whether `hwnd` is a window of this process (a null handle, which WM_ACTIVATE may give, is not).
fn ours(hwnd: HWND) -> bool {
    use windows::Win32::{System::Threading::GetCurrentProcessId, UI::WindowsAndMessaging::GetWindowThreadProcessId};
    if hwnd.is_invalid() {
        return false;
    }
    let mut pid = 0;
    // SAFETY: a plain lookup; a handle that is already gone gives pid 0, which is not ours.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid == unsafe { GetCurrentProcessId() }
}

thread_local! {
    pub(super) static SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// The shadow's room around the panel inside its window (`sill::shadow`), for the window procedure.
    pub(super) static ROOM: std::cell::Cell<sill::shadow::Room> = const {
        std::cell::Cell::new(sill::shadow::Room { side: 0, top: 0, bottom: 0 })
    };
    /// The panel's own size in pixels, for hit tests against the shadow's room.
    pub(super) static BODY_PX: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((0, 0)) };
    static HIGH_SURROGATE: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
}

fn held(key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let scale = SCALE.get();
    // Input notes its queue time for the latency line of whatever it changes (`sill::latency`), since the handling is
    // queued.
    if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_MOUSEWHEEL) {
        sill::latency::stamp(msg, lparam.0);
    } else if msg == WM_CHAR {
        sill::latency::stamp_char();
    }
    match msg {
        WM_NCHITTEST => return LRESULT(hit(hwnd, lparam) as isize),
        WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN if wparam.0 == HTNOWHERE as usize => {
            crate::hook::post_close();
            return LRESULT(0);
        }
        WM_SETCURSOR if lparam.0 as u16 == HTCLIENT as u16 => {
            let mut point = POINT::default();
            // SAFETY: both APIs write only to this live stack POINT. Failure keeps the class cursor.
            if unsafe { GetCursorPos(&mut point) }.is_ok() && unsafe { ScreenToClient(hwnd, &mut point) }.as_bool() {
                let (x, y) = body_dip(point.x, point.y, scale);
                let cursor = if native::in_query(x, y) { IDC_IBEAM } else { IDC_ARROW };
                if let Ok(cursor) = unsafe { LoadCursorW(None, cursor) } {
                    unsafe { SetCursor(Some(cursor)) };
                    return LRESULT(1);
                }
            }
        }
        // A click on the panel (or its More button, whose message reaches here through the default handler) never
        // activates it, so the target keeps the keyboard focus and its caret.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_DRAWITEM if wparam.0 == MORE_CONTROL_ID => return LRESULT(1),
        WM_COMMAND if wparam.0 as u16 as usize == MORE_CONTROL_ID => {
            app::push(Event::Panel(Input::Key { vk: native::MORE_KEY, ctrl: true, shift: false }));
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN if wparam.0 == usize::from(sill::hook::mask::MENU_MASK_KEY) => return LRESULT(0),
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            app::push(Event::Panel(Input::Key { vk: wparam.0 as u16, ctrl: held(VK_CONTROL), shift: held(VK_SHIFT) }));
            if msg == WM_SYSKEYDOWN && wparam.0 as u16 != VK_ESCAPE.0 {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            return LRESULT(0);
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            if HIGH_SURROGATES.contains(&unit) {
                HIGH_SURROGATE.set(unit);
            } else {
                let high = HIGH_SURROGATE.replace(0);
                let units: Vec<u16> = if LOW_SURROGATES.contains(&unit) && high != 0 { vec![high, unit] } else { vec![unit] };
                if let Some(c) = String::from_utf16(&units).ok().and_then(|s| s.chars().next())
                    && !c.is_control()
                {
                    app::push(Event::Panel(Input::Char(c)));
                }
            }
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            // A menu or the Clear history question activated the panel (`App::with_real_focus`). The question is a
            // window of Stash's own, so handing it activation is no reason to close: the panel stayed hidden after
            // Cancel (OutlierStash, 2026-11-24 to 2026-11-26). `dismiss.rs` skips Stash's own windows the same way.
            if u32::from(wparam.0 as u16) == WA_INACTIVE && !ours(HWND(lparam.0 as *mut _)) {
                app::push(Event::Panel(Input::Deactivated));
            }
        }
        WM_MOUSEMOVE => {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                // Leave tracking is cosmetic; input and deactivation continue to clear hover without it.
                let _ = TrackMouseEvent(&mut track);
            }
            let (x, y) = dip(lparam, scale);
            app::push(Event::Panel(Input::Move(x, y, sill::pointer::moved())));
            return LRESULT(0);
        }
        windows::Win32::UI::Controls::WM_MOUSELEAVE => {
            app::push(Event::Panel(Input::Leave));
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            // Mouse capture ensures a release outside the panel cancels the original target.
            unsafe { SetCapture(hwnd) };
            let (x, y) = dip(lparam, scale);
            app::push(Event::Panel(Input::Click { x, y }));
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = dip(lparam, scale);
            app::push(Event::Panel(Input::Release { x, y, shift: held(VK_SHIFT) }));
            // Queue release before WM_CAPTURECHANGED, which clears any remaining press.
            if let Err(error) = unsafe { ReleaseCapture() } {
                app::log(&format!("Could not release panel mouse capture: {error}"));
            }
            return LRESULT(0);
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            app::push(Event::Panel(Input::CancelPress));
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let (x, y) = dip(lparam, scale);
            app::push(Event::Panel(Input::RightClick(x, y)));
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let notches = f32::from((wparam.0 >> 16) as i16) / WHEEL_DELTA as f32;
            app::push(Event::Panel(Input::Wheel(notches)));
            return LRESULT(0);
        }
        // Stash places and sizes the panel itself for each monitor.
        WM_DPICHANGED => return LRESULT(0),
        WM_CLOSE => return LRESULT(0),
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub(super) fn create_window() -> Result<HWND> {
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        let class = w!("StashPanel");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("Stash"),
            // No caption: no DWM frame, corners, or shadow (`surface::configure_popup`).
            WS_POPUP,
            HIDDEN_COORDINATE,
            HIDDEN_COORDINATE,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        crate::surface::configure_popup(hwnd);
        Ok(hwnd)
    }
}
