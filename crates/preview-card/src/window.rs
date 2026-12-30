//! The card's two windows and their window procedure. The render window is layered, click-through, and covers the
//! whole desktop, so a card dragged between monitors is drawn on both (`across.rs`); it draws the card and its shadow wherever the motion takes them. The input window it owns covers
//! only the card (plus the outer grab band on the edges that resize) and turns the pointer, and the keyboard when
//! the card takes it, into `CardInput` in screen pixels. Raw window handling lives here; the card's logic is in
//! `card.rs`.

use crate::{
    CardInput, InputSink,
    frame::{self, Edges, ResizeCursor},
    geometry::Px,
    place::Monitor,
};
use std::cell::Cell;
use windows::{
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_CLOAK, DWMWA_CLOAKED, DwmGetWindowAttribute, DwmSetWindowAttribute},
            Gdi::ClientToScreen,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::KeyboardAndMouse::{
                EnableWindow, GetCapture, GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
                VIRTUAL_KEY, VK_CONTROL, VK_SHIFT,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

/// Win32 hidden-window parking coordinate.
const HIDDEN_COORDINATE: i32 = -32000;
/// WM_KEYDOWN lParam bit 30 is the previous key-down state (Win32 keyboard input messages).
const PREVIOUS_KEY_STATE: isize = 1 << 30;

/// Whether `vk` was down when the key message being handled was posted: this thread's key state, which Windows
/// moves along with the messages it hands the thread (`GetKeyState`).
fn down_with_message(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: a plain read of this thread's keyboard state.
    unsafe { GetKeyState(i32::from(vk.0)) < 0 }
}
const RENDER_CLASS: PCWSTR = w!("WindowsillCardRender");
const INPUT_CLASS: PCWSTR = w!("WindowsillCardInput");

/// Owns a window until the card takes it, so a failed step in between destroys it.
pub struct PendingWindow(pub HWND);
impl PendingWindow {
    pub fn release(mut self) -> HWND {
        std::mem::take(&mut self.0)
    }
}
impl Drop for PendingWindow {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: construction failed; no live card can recover this HWND.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

/// What the window procedure needs to choose the cursor, kept by the live card (they share the UI thread).
#[derive(Clone, Copy)]
pub struct Zones {
    pub hwnd: isize,
    /// The card, in screen pixels.
    pub card: Px,
    pub scale: f32,
    /// The edges the pointer may drag; none in full screen and during motion.
    pub resize: Edges,
    /// The edges of a resize in progress: the cursor keeps their arrows wherever the pointer goes.
    pub grabbing: Option<Edges>,
    /// Where the pointer grabs the file to drag it out (the title icon), in screen pixels: it shows the move
    /// cursor there. None when the subject doesn't drag out, and during motion.
    pub icon: Option<Px>,
}

thread_local! {
    static ZONES: Cell<Option<Zones>> = const { Cell::new(None) };
}

pub fn publish_zones(zones: Zones) {
    ZONES.set(Some(zones));
}

/// Stops the window procedure choosing cursors for `hwnd` (its card is closing or gone).
pub fn clear_zones(hwnd: HWND) {
    if ZONES.get().is_some_and(|zones| zones.hwnd == hwnd.0 as isize) {
        ZONES.set(None);
    }
}

/// The system resize arrow for the pointer's place over `hwnd`'s card, if it is over an edge or corner that resizes.
fn resize_cursor(hwnd: HWND) -> Option<HCURSOR> {
    let zones = ZONES.get().filter(|zones| zones.hwnd == hwnd.0 as isize)?;
    let edges = match zones.grabbing {
        Some(edges) => edges,
        None if zones.resize.any() => {
            let mut at = POINT::default();
            // SAFETY: `at` is a live POINT the call fills in.
            unsafe { GetCursorPos(&mut at).ok()? };
            frame::edges_at(zones.card, at.x, at.y, zones.scale).only(zones.resize)
        }
        None => return None,
    };
    let arrow = match frame::cursor_for(edges)? {
        ResizeCursor::Horizontal => IDC_SIZEWE,
        ResizeCursor::Vertical => IDC_SIZENS,
        ResizeCursor::NorthwestSoutheast => IDC_SIZENWSE,
        ResizeCursor::NortheastSouthwest => IDC_SIZENESW,
    };
    // SAFETY: system cursors are shared handles that need no release.
    unsafe { LoadCursorW(None, arrow) }.ok()
}

/// The move cursor, when the pointer is over `hwnd`'s card where a drag takes the file out (cohesion rule 13: the
/// cursor shows what a drag does).
fn drag_out_cursor(hwnd: HWND) -> Option<HCURSOR> {
    let zones = ZONES.get().filter(|zones| zones.hwnd == hwnd.0 as isize)?;
    let mut at = POINT::default();
    // SAFETY: `at` is a live POINT the call fills in.
    unsafe { GetCursorPos(&mut at).ok()? };
    if !zones.icon?.contains(at.x, at.y) {
        return None;
    }
    // SAFETY: system cursors are shared handles that need no release.
    unsafe { LoadCursorW(None, IDC_SIZEALL) }.ok()
}

/// Shows the suite's menu (`sill::dropdown`) of `items` (label, enabled) with its `align` corner at the screen pixel
/// `at`, owned by `owner`, and waits for it, on the suite's one Smoke glass. A tab in a label splits off its keys,
/// shown dimmer at the right ("Undo Rotate\tCtrl+Z", `Pick::menu_text`). The index of the item picked, if one was. A
/// disabled item is dim. A menu that couldn't open picks nothing.
pub fn popup_menu(owner: HWND, at: (i32, i32), align: sill::dropdown::Align, items: &[(&str, bool)]) -> Option<usize> {
    let rows: Vec<sill::dropdown::Row> =
        items.iter().map(|&(label, enabled)| sill::dropdown::Row::item(label).enabled(enabled)).collect();
    sill::dropdown::show_aligned(owner, at, align, &rows).ok().flatten()
}

/// What the input window's procedure reads of its card.
pub struct Receiver {
    /// Where the input goes. A host replaces it when it keeps the card (`Card::set_input`).
    pub sink: InputSink,
    /// The monitor the card belongs to, as it was when the card was laid out for it.
    pub home: Cell<Monitor>,
}

/// The receiver the window was created with, or None before WM_NCCREATE and after WM_NCDESTROY.
fn receiver(hwnd: HWND) -> Option<&'static Receiver> {
    // SAFETY: GWLP_USERDATA holds the pointer to the card's boxed receiver, which the card frees only after it has
    // destroyed both windows, or null outside the window's life.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Receiver).as_ref() }
}

/// Whether the monitor `home` is still there with the bounds and scale it had.
fn still_there(home: Monitor) -> bool {
    let r = home.monitor;
    let now = Monitor::at(POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 });
    now.monitor == home.monitor && now.scale == home.scale
}

// Win32 GET_X/Y_LPARAM and GET_WHEEL_DELTA_WPARAM interpret each packed WORD as signed.
fn low_word(value: usize) -> i16 {
    value as u16 as i16
}

fn high_word(value: usize) -> i16 {
    (value >> u16::BITS) as u16 as i16
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    let value = lparam.0 as usize;
    (i32::from(low_word(value)), i32::from(high_word(value)))
}

/// A mouse message's client point in screen pixels. The input window moves with the card during a drag, so the
/// card works in screen pixels throughout.
fn screen_point(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let (x, y) = client_point(lparam);
    let mut at = POINT { x, y };
    // SAFETY: `at` is a live POINT; on failure it keeps the client point, which is off by the window's origin only.
    let _ = unsafe { ClientToScreen(hwnd, &mut at) };
    (at.x, at.y)
}

fn wheel_notches(wparam: WPARAM) -> f32 {
    f32::from(high_word(wparam.0)) / WHEEL_DELTA as f32
}

fn release_capture(hwnd: HWND) {
    // SAFETY: plain capture queries on the UI thread. A release that fails leaves nothing to undo.
    unsafe {
        if GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
    }
}

unsafe extern "system" fn render_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_CLOSE => LRESULT(0),
        // SAFETY: the default procedure for this window's own message.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn input_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        // SAFETY: WM_NCCREATE's lparam points to the CREATESTRUCTW this window is being made from.
        let creation = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, creation.lpCreateParams as isize) };
    }
    if msg == WM_NCDESTROY {
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
    }
    let Some(receiver) = receiver(hwnd) else {
        // SAFETY: the default procedure for this window's own message.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let sink = &receiver.sink;
    // Input notes its queue time for the latency line of whatever it changes (`sill::latency`): the host handles it
    // on a later turn.
    if matches!(msg, WM_KEYDOWN | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_MOUSEWHEEL) {
        sill::latency::stamp(msg, lparam.0);
    } else if msg == WM_CHAR {
        sill::latency::stamp_char();
    }
    let event = match msg {
        // A no-data wake is safe even if a late worker's HWND has been reused. Relay it to the host's normal
        // card-input queue, so timer-driven hosts also run the card immediately.
        WM_NULL => CardInput::ContentReady,
        WM_NCCALCSIZE if wparam.0 != 0 => return LRESULT(0),
        WM_KEYDOWN if wparam.0 == usize::from(VK_CONTROL.0) => CardInput::Ctrl(true),
        // Ctrl and Shift are read here, with the key's own message: the host handles the input on a later turn, when
        // the thread's key state may already be past a quick chord's release (Ctrl+Z read as Z).
        WM_KEYDOWN => CardInput::Key {
            vk: wparam.0 as u16,
            repeat: lparam.0 & PREVIOUS_KEY_STATE != 0,
            ctrl: down_with_message(VK_CONTROL),
            shift: down_with_message(VK_SHIFT),
        },
        WM_KEYUP if wparam.0 == usize::from(VK_CONTROL.0) => CardInput::Ctrl(false),
        WM_CHAR => CardInput::Char(wparam.0 as u16),
        WM_KILLFOCUS => CardInput::Ctrl(false),
        WM_MOUSEMOVE => {
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // Optional hover cleanup; movement still updates hover if tracking is unavailable.
            let _ = unsafe { TrackMouseEvent(&mut track) };
            // Each morph or grab frame moves this window, and Windows answers with a synthetic move under a still
            // pointer. Only real movement is hover (it would otherwise flash the text view's scroll bar every step).
            if !sill::pointer::moved() {
                return LRESULT(0);
            }
            CardInput::Hover(Some(screen_point(hwnd, lparam)))
        }
        WM_MOUSELEAVE => CardInput::Hover(None),
        WM_LBUTTONDOWN => {
            // SAFETY: capture for this window on the UI thread; the card releases it on the button's release.
            unsafe { SetCapture(hwnd) };
            let (x, y) = screen_point(hwnd, lparam);
            CardInput::PointerDown(x, y)
        }
        WM_LBUTTONUP => {
            let (x, y) = screen_point(hwnd, lparam);
            sink(CardInput::PointerUp(x, y));
            release_capture(hwnd);
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => CardInput::PointerCancel,
        WM_CANCELMODE => {
            release_capture(hwnd);
            CardInput::PointerCancel
        }
        WM_LBUTTONDBLCLK => {
            // The second press of a double-click is still a press (a card without full screen treats it as one), so
            // it takes the capture as WM_LBUTTONDOWN does; the button's release lets it go.
            // SAFETY: capture for this window on the UI thread.
            unsafe { SetCapture(hwnd) };
            let (x, y) = screen_point(hwnd, lparam);
            CardInput::DoubleClick(x, y)
        }
        WM_RBUTTONUP => {
            let (x, y) = screen_point(hwnd, lparam);
            CardInput::Menu(x, y)
        }
        WM_MOUSEWHEEL => CardInput::Wheel(wheel_notches(wparam)),
        // Windows also says this when the card goes to a monitor with another scale, which the card itself sees to
        // (`across.rs`).
        WM_DPICHANGED if still_there(receiver.home.get()) => return LRESULT(0),
        // The displays themselves changed: the next preview gets a fresh layout.
        WM_CLOSE | WM_DISPLAYCHANGE | WM_DPICHANGED => CardInput::Close,
        // The resize arrows and the title icon's move cursor are chosen here, before the pointer's next move, so
        // they never lag a message behind. The viewers set their own cursors after the move event
        // (`peep_viewer::cursor`); anywhere else the class's arrow stays.
        WM_SETCURSOR if u32::from(low_word(lparam.0 as usize) as u16) == HTCLIENT => {
            // Over the content, the cursor the content last set (the grab hand over a zoomed image): the class's
            // arrow here would flicker against it on every move.
            return match resize_cursor(hwnd).or_else(|| drag_out_cursor(hwnd)).or_else(peep_viewer::cursor::current) {
                Some(cursor) => {
                    unsafe { SetCursor(Some(cursor)) };
                    LRESULT(1)
                }
                None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            };
        }
        // A card that doesn't take the keyboard (Scout, Stash, a file dialog's Peep card) never activates, even when
        // clicked, so the host keeps its focus.
        WM_MOUSEACTIVATE if unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } & WS_EX_NOACTIVATE.0 as isize != 0 => {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_ACTIVATE as isize),
        // SAFETY: the default procedure for this window's own message.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    };
    sink(event);
    LRESULT(0)
}

fn register(module: HMODULE, class: PCWSTR, proc: WNDPROC, style: WNDCLASS_STYLES) -> Result<()> {
    // SAFETY: plain class registration; a second card finds the class already registered, which is fine.
    unsafe {
        let wc = WNDCLASSW {
            style,
            lpfnWndProc: proc,
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
    Ok(())
}

/// The rectangle around every monitor, in screen pixels.
pub fn desktop() -> RECT {
    // SAFETY: plain metric queries.
    let metric = |index| unsafe { GetSystemMetrics(index) };
    let (left, top) = (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN));
    RECT { left, top, right: left + metric(SM_CXVIRTUALSCREEN).max(1), bottom: top + metric(SM_CYVIRTUALSCREEN).max(1) }
}

/// Creates the hidden render window over `area`: layered and transparent, so input passes through it, with no
/// redirection bitmap, so its size costs no memory.
pub fn create_render_window(area: RECT) -> Result<HWND> {
    // SAFETY: plain Win32 window creation on the UI thread; the PendingWindow guard destroys the window if a later
    // step fails.
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        register(module, RENDER_CLASS, Some(render_proc), WNDCLASS_STYLES(0))?;
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            RENDER_CLASS,
            w!("Preview card"),
            WS_POPUP,
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let pending = PendingWindow(hwnd);
        sill::backdrop::enable_host_backdrop(pending.0);
        Ok(pending.release())
    }
}

/// Creates the hidden input window, owned by `render` so it stays above it. With `activates` false it never takes
/// the foreground or the keyboard. `receiver` must outlive the window; the window procedure reads it from the
/// window's user data.
pub fn create_input_window(receiver: &Receiver, render: HWND, activates: bool) -> Result<HWND> {
    // SAFETY: as in `create_render_window`.
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        // CS_DBLCLKS: a double-click toggles full screen, at the system's double-click time.
        register(module, INPUT_CLASS, Some(input_proc), CS_DBLCLKS)?;
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | if activates { WINDOW_EX_STYLE(0) } else { WS_EX_NOACTIVATE },
            INPUT_CLASS,
            w!("Preview card"),
            WS_POPUP,
            HIDDEN_COORDINATE,
            HIDDEN_COORDINATE,
            1,
            1,
            Some(render),
            None,
            Some(module.into()),
            Some((receiver as *const Receiver).cast()),
        )?;
        Ok(hwnd)
    }
}

/// Lets the input window activate (take the foreground and the keyboard), or makes it never activate again: a card
/// that never takes the keyboard borrows it for a markup edit (`edit.rs`). `WM_MOUSEACTIVATE` reads the style live.
pub fn set_activates(input: HWND, activates: bool) {
    // SAFETY: the HWND belongs to the calling card; only its no-activate style bit changes.
    unsafe {
        let style = GetWindowLongPtrW(input, GWL_EXSTYLE);
        let no_activate = WS_EX_NOACTIVATE.0 as isize;
        let _ = SetWindowLongPtrW(input, GWL_EXSTYLE, if activates { style & !no_activate } else { style | no_activate });
    }
}

/// How many windows under the foreground one `previous_app` looks through. Generous: the windows above an app's own
/// in the z-order are a few topmost and hidden ones; a desktop has some hundreds of top-level windows in all.
const PREVIOUS_APP_SEARCH: usize = 1024;

/// The app window the keyboard goes back to after a card borrowed it (`edit.rs`): the foreground window when it is
/// another process's, else, with one of the host's own windows in front (Scout's popup, which hides for the edit),
/// the first window under it that the user would switch to: another process's, visible and not cloaked, and not a
/// tool, no-activate, or topmost window. None when there is no such window.
pub fn previous_app() -> Option<HWND> {
    let own = std::process::id();
    // SAFETY: plain queries on top-level windows, which may go away meanwhile (a query then fails harmlessly).
    unsafe {
        let front = GetForegroundWindow();
        if front.is_invalid() {
            return None;
        }
        if process_of(front) != own {
            return Some(front);
        }
        let mut window = front;
        for _ in 0..PREVIOUS_APP_SEARCH {
            window = GetWindow(window, GW_HWNDNEXT).ok()?;
            if process_of(window) != own && switchable(window) {
                return Some(window);
            }
        }
        None
    }
}

fn process_of(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: a plain query; the id is written into a local.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// A window the user would switch to: visible, not cloaked (DWM cloaks suspended and other-desktop apps), and not a
/// tool, no-activate, or topmost window (the taskbar, flyouts, and overlays).
fn switchable(window: HWND) -> bool {
    let skip = (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST).0 as isize;
    // SAFETY: plain queries on a window handle.
    unsafe { IsWindowVisible(window).as_bool() && !is_cloaked(window) && GetWindowLongPtrW(window, GWL_EXSTYLE) & skip == 0 }
}

/// Whether DWM cloaks `window` (by its owner or by Windows). A failed query counts as not cloaked.
pub fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: a plain query; `cloaked` is a local of the size given.
    let _ = unsafe { DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32) };
    cloaked != 0
}

/// Puts the input window over `rect` (screen pixels).
pub fn place_input(input: HWND, rect: Px) -> Result<()> {
    // SAFETY: the HWND belongs to the calling card.
    unsafe { SetWindowPos(input, None, rect.x, rect.y, rect.w, rect.h, SWP_NOACTIVATE | SWP_NOZORDER) }
}

/// Shows both windows without activating them, at the top of the topmost windows (`raise`). Fails only if the raise
/// did; the card is shown then, perhaps under another.
pub fn show(render: HWND, input: HWND) -> Result<()> {
    // The card appears under a still pointer: the move Windows sends for it isn't the user hovering.
    sill::pointer::settle();
    // SAFETY: both HWNDs belong to the calling card. ShowWindow returns previous visibility, not an error status.
    unsafe {
        let _ = ShowWindow(render, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(input, SW_SHOWNOACTIVATE);
    }
    raise(render, input)
}

/// Puts the card's two windows at the top of the topmost windows, the input window right above its render window.
/// The card shown last is drawn on top, so it must take the pointer there too. ShowWindow with SW_SHOWNOACTIVATE
/// leaves a window where it was created in the z-order, and a host creates its card a turn or more before showing it
/// (Stash on its reveal message): a kept card, or the host's own window, raised in between stayed above the new card,
/// and a click on the new one went to whatever was above it (2026-11-16). Windows keeps an
/// owned window above its owner and moves the two together (measured on a desktop PC, 2026-11-24), so the pair stays
/// together after this.
fn raise(render: HWND, input: HWND) -> Result<()> {
    for window in [render, input] {
        // SAFETY: both HWNDs belong to the calling card; only the z-order changes.
        unsafe { SetWindowPos(window, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)? };
    }
    Ok(())
}

/// Cloaks or uncloaks both windows: a cloaked window is shown to Windows (it can take the keyboard) but DWM doesn't
/// draw it. A failed cloak leaves the card visible, which costs only the held first frame. A cloaked window takes no
/// clicks either: they go to the window under it (measured on a desktop PC, 2026-11-24), so the two windows are cloaked
/// together while a card waits for its first frame, and input follows what is drawn. A closing card cloaks only its
/// input window (`retire_input`).
pub fn cloak(render: HWND, input: HWND, cloaked: bool) {
    for window in [render, input] {
        set_cloak(window, cloaked);
    }
}

/// Takes a closing card's input window out of input while the render window keeps drawing the close motion: if it
/// has the keyboard, the app under it gets it back (`previous_app`; a kept card has no source window to return to,
/// and Windows would otherwise pick the next window once the card is dropped), and it is disabled, so a key pressed
/// during the motion never reaches it (Windows takes the focus off a window it disables), and cloaked, so a click
/// goes to the card or window under it. The card never undoes this: a closed card is dropped.
pub fn retire_input(input: HWND) {
    // SAFETY: plain queries and requests on this card's own window and another app's, which may fail harmlessly.
    unsafe {
        if GetForegroundWindow() == input
            && let Some(back) = previous_app()
        {
            let _ = SetForegroundWindow(back);
        }
        // The return value is the previous disabled state, not an error.
        let _ = EnableWindow(input, false);
    }
    set_cloak(input, true);
}

/// Whether `window` takes input (`retire_input` disables a closing card's).
#[cfg(test)]
pub fn is_enabled(window: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(window).as_bool() }
}

fn set_cloak(window: HWND, cloaked: bool) {
    let value = i32::from(cloaked);
    // SAFETY: the HWND belongs to the calling card; `value` is a local of the size given.
    let _ = unsafe { DwmSetWindowAttribute(window, DWMWA_CLOAK, (&raw const value).cast(), size_of::<i32>() as u32) };
}

/// Names the input window (screen readers, the hosts' smoke tests).
pub fn set_title(input: HWND, title: &str) -> Result<()> {
    // SAFETY: the HWND belongs to the calling card.
    unsafe { SetWindowTextW(input, &HSTRING::from(title)) }
}

/// Makes `owner` own the render window (and so the input window above it), so the card stays above that window.
/// Fails if Windows didn't take the owner.
pub fn set_owner(render: HWND, owner: HWND) -> Result<()> {
    // SAFETY: sets only this card's own window's owner (also works when the owner's process is elevated).
    unsafe {
        SetWindowLongPtrW(render, GWLP_HWNDPARENT, owner.0 as isize);
        if GetWindow(render, GW_OWNER).ok() != Some(owner) {
            return Err(windows::core::Error::from_thread());
        }
    }
    Ok(())
}

/// Releases the pointer before a shell drag, which takes the mouse itself.
pub fn release_pointer() -> Result<()> {
    // SAFETY: a plain capture release on the UI thread; fails only if the capture was already gone.
    unsafe { ReleaseCapture() }
}

/// Destroys a card's window at teardown.
pub fn destroy(hwnd: HWND) {
    // SAFETY: final teardown on the UI thread of a window the card owns. A failure leaves nothing to recover.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

/// The system drag threshold (`SM_CXDRAG`, `SM_CYDRAG`), in pixels.
pub fn drag_threshold() -> (i32, i32) {
    // SAFETY: plain metric queries.
    unsafe { (GetSystemMetrics(SM_CXDRAG), GetSystemMetrics(SM_CYDRAG)) }
}

/// The system double-click time.
pub fn double_click_time() -> std::time::Duration {
    // SAFETY: a plain query.
    std::time::Duration::from_millis(unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() }.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_message_words_are_signed_and_ignore_pointer_overflow_bits() {
        assert_eq!(client_point(LPARAM(0xFFFF_8000_u32 as i32 as isize)), (-32768, -1));
        assert_eq!(wheel_notches(WPARAM(0xFF88_0000)), -1.0);

        #[cfg(target_pointer_width = "64")]
        {
            let packed = ((0xA5A5_5A5A_u64 << 32) | 0xFF88_1234) as usize;
            assert_eq!(high_word(packed), -120);
            assert_eq!(low_word(packed), 0x1234);
        }
    }
}
