//! The dropdown's window, compositor tree, and nested message loop (`super` has the layout and the keyboard rules,
//! `paint` the drawing).

use super::{
    Align, INSET, Opens, Plan, ROW_H, Row, jump,
    paint::{Text, draw},
    place, plan, step,
};
use crate::{
    motion,
    palette::Rgba,
    shadow,
    shape::{WINDOW_RADIUS, nested_radius},
    smoke::SmokeTokens,
    tip::{Area, Window, painted_brush, solid, sprite},
};
use std::cell::{Cell, RefCell};
use windows::{
    Foundation::TypedEventHandler,
    System::{DispatcherQueue, DispatcherQueueController},
    UI::Composition::{
        CompositionBatchCompletedEventArgs, CompositionBatchTypes, CompositionBrush,
        CompositionGraphicsDevice, Compositor, ContainerVisual, Desktop::DesktopWindowTarget,
        SpriteVisual,
    },
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{
                Composition::ICompositorDesktopInterop, CreateDispatcherQueueController,
                DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
            },
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::{
                ReleaseCapture, SetCapture, VIRTUAL_KEY, VK_APPS, VK_DOWN, VK_END, VK_ESCAPE,
                VK_F10, VK_HOME, VK_MENU, VK_RETURN, VK_SPACE, VK_UP,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::{Vector2, Vector3};

/// The menu's window class, one per process.
const CLASS: windows::core::PCWSTR = w!("SillDropdown");

/// The interactions the menu times (`crate::latency`).
mod timed {
    use crate::latency::Kind;
    /// A move onto another row to its highlight.
    pub(super) const HOVER: Kind = Kind::hover("menu.hover");
    /// A press on a row to its pressed look.
    pub(super) const PRESS: Kind = Kind::press("menu.press");
    /// An arrow to the row it selects.
    pub(super) const KEY: Kind = Kind::press("menu.key");
}
/// Posted to the menu window once the compositor has its first frame: show it and start the open motion.
const WM_REVEAL: u32 = WM_APP + 1;
/// Posted to a closed menu's window when its close motion has ended: destroy what is left of it.
const WM_GONE: u32 = WM_APP + 2;
/// The DPI Windows calls 100% scale.
const BASE_DPI: f32 = 96.0;
/// A row's highlight: white over the glass, for hover (and the keyboard's row) and for a press (`button::MENU_ROW`).
const HOVER_FILL: f64 = crate::button::MENU_ROW.hover;
const PRESS_FILL: f64 = crate::button::MENU_ROW.pressed;
/// How far the menu slides in from its anchor's side while it opens, in DIPs.
const OPEN_SLIDE: f32 = 8.0;

thread_local! {
    /// The open menu's window, for the window procedure and the foreground hook; zero when none is open.
    static OPEN: Cell<isize> = const { Cell::new(0) };
    /// The foreground window when the menu opened; any other window taking the foreground closes the menu.
    static FRONT: Cell<isize> = const { Cell::new(0) };
    /// Set when the menu must close without a pick: it lost the capture or the foreground.
    static DISMISSED: Cell<bool> = const { Cell::new(false) };
    /// Menus whose close motion is still running; each goes when its `WM_GONE` arrives, when its window is destroyed
    /// first (with its owner), or at [`shutdown`]. None may be left for the thread-local destructors (`shutdown`).
    static CLOSING: RefCell<Vec<Surface>> = const { RefCell::new(Vec::new()) };
    /// A dispatcher queue made for a thread that had none, kept for the thread's life (the compositor needs one).
    static QUEUE: RefCell<Option<DispatcherQueueController>> = const { RefCell::new(None) };
}

/// Shows the menu of `rows` at the screen pixel `at`, owned by `owner`, and waits for it, as `TrackPopupMenu` does:
/// the index of the row picked, or None when it was dismissed. An error means it couldn't open. Call on `owner`'s
/// thread while `owner` (or another window of that thread) has the foreground; otherwise keys don't reach the menu
/// and only another window taking the foreground closes it. A menu asked for while one is open doesn't open.
pub fn show(owner: HWND, at: (i32, i32), rows: &[Row]) -> Result<Option<usize>> {
    show_aligned(owner, at, Align::Left, rows)
}

/// [`show`], with `at` the corner the menu aligns to: its top-left (`Align::Left`), or its top-right
/// (`Align::Right`) for a button at the right end of a bar, as WinUI's CommandBar drops its overflow menu
/// (`BottomEdgeAlignedRight`), so the menu stays over the bar instead of hanging off its end.
pub fn show_aligned(
    owner: HWND,
    at: (i32, i32),
    align: Align,
    rows: &[Row],
) -> Result<Option<usize>> {
    if rows.is_empty() || OPEN.get() != 0 {
        return Ok(None);
    }
    let surface = Surface::new(owner, at, align, rows)?;
    let picked = run(&surface, rows);
    surface.close();
    Ok(picked)
}

/// Destroys the menus whose close motion is still running. Every host that shows a menu calls it on that thread
/// before the thread ends or the process exits (after a Quit picked from a menu, its menu is still fading). Left to
/// the thread-local destructors, a fading menu's compositor was closed inside `ExitProcess`: its software Direct3D
/// device (WARP) flushed onto the thread pool Windows had already stopped, and the process died with 0xC000000D in
/// `ntdll!TppRaiseInvalidParameter` (dump of `peep quit` on a desktop PC, 2026-11-26).
pub fn shutdown() {
    let closing = CLOSING.take();
    if !closing.is_empty() {
        // SAFETY: a plain query; any handle value is safe to ask about.
        let alive = closing
            .iter()
            .filter(|surface| unsafe { IsWindow(Some(surface.hwnd())) }.as_bool())
            .count();
        crate::log::note(&format!(
            "menu: {} still closing at shutdown ({alive} with a window)",
            closing.len()
        ));
    }
    drop(closing);
}

/// Everything one open menu holds, dropped together when it is gone. The window goes last.
struct Surface {
    compositor: Compositor,
    _device: CompositionGraphicsDevice,
    _target: DesktopWindowTarget,
    /// The whole window: the shadow and, over it, the menu's body. The open and close motions move and fade it.
    root: ContainerVisual,
    highlight: SpriteVisual,
    hover: CompositionBrush,
    press: CompositionBrush,
    plan: Plan,
    scale: f32,
    /// The menu's top-left corner on screen, in pixels; its window starts the shadow's room above and left of it.
    origin: (i32, i32),
    opens: Opens,
    revealed: Cell<bool>,
    window: Window,
    /// Held while the menu is up (`crate::priority`).
    _raised: crate::priority::Raised,
}

impl Drop for Surface {
    /// Closes the compositor and its device at once rather than whenever their last references go, so nothing of
    /// a closed menu stays behind. Teardown: a failed close leaves the object to its reference count.
    fn drop(&mut self) {
        let _ = self._target.Close();
        let _ = self._device.Close();
        let _ = self.compositor.Close();
    }
}

impl Surface {
    fn new(owner: HWND, at: (i32, i32), align: Align, rows: &[Row]) -> Result<Surface> {
        let raised = crate::priority::Raised::new();
        let (work, scale) = monitor_at(at);
        ensure_queue()?;
        let compositor = Compositor::new()?;
        let device =
            crate::gfx::composition_device(&compositor, crate::gfx::Renderer::for_popup())?;
        let smoke = SmokeTokens::NEUTRAL;
        let text = Text::new(scale)?;
        let widths = rows
            .iter()
            .map(|row| match row {
                Row::Item(item) => Ok((
                    text.width(&text.label, item.label)? / scale,
                    text.width(&text.keys, item.keys)? / scale,
                )),
                Row::Separator => Ok((0.0, 0.0)),
            })
            .collect::<Result<Vec<_>>>()?;
        let plan = plan(rows, &widths);
        let (w, h) = ((plan.w * scale).round(), (plan.h * scale).round());
        let (x, y, opens) = place(at, align, (w as i32, h as i32), work);
        // The window grows past the menu by the shadow's room, so the shadow isn't cut at the window's edge. The
        // menu is placed by its own size, so its shadow may reach past the work area's edge (over the taskbar).
        let room = shadow::FLYOUT.room(scale);
        let window = create_window(owner, room.window((x, y), (w as i32, h as i32)))?;

        // SAFETY: the window is this menu's own, on this thread, which has a dispatcher queue.
        let target: DesktopWindowTarget = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(window.0, false)
        }?;
        let root = compositor.CreateContainerVisual()?;
        root.SetOpacity(0.0)?;
        target.SetRoot(&root)?;
        let size = Vector2 { X: w, Y: h };
        // The menu's body (glass, highlight, and ink, cut to the window's rounded corners) over WinUI's flyout
        // shadow (`shadow`).
        let body = shadow::Body::new(
            &compositor,
            &root,
            shadow::FLYOUT,
            WINDOW_RADIUS * scale,
            scale,
        )?;
        body.resize(size)?;
        let body = body.visual;
        let (backing, rim) = (
            crate::glass::glass_brush(&compositor, &solid(&compositor, smoke.tint)?)?,
            smoke.rim,
        );
        let glass = sprite(&compositor, &body, &backing)?;
        glass.SetSize(size)?;
        let hover = solid(&compositor, Rgba::white(HOVER_FILL))?;
        let press = solid(&compositor, Rgba::white(PRESS_FILL))?;
        let highlight = sprite(&compositor, &body, &hover)?;
        let row_shape = compositor.CreateRoundedRectangleGeometry()?;
        let row_size = Vector2 {
            X: w - 2.0 * INSET * scale,
            Y: ROW_H * scale,
        };
        row_shape.SetSize(row_size)?;
        let row_radius = nested_radius(WINDOW_RADIUS, INSET) * scale;
        row_shape.SetCornerRadius(Vector2 {
            X: row_radius,
            Y: row_radius,
        })?;
        highlight.SetClip(&compositor.CreateGeometricClipWithGeometry(&row_shape)?)?;
        highlight.SetSize(row_size)?;
        highlight.SetIsVisible(false)?;
        let ink = painted_brush(&compositor, &device, (w, h), |dc| {
            draw(dc, &text, &plan, rows, scale, rim)
        })?;
        sprite(&compositor, &body, &ink)?.SetSize(size)?;

        let surface = Surface {
            compositor,
            _device: device,
            _target: target,
            root,
            highlight,
            hover,
            press,
            plan,
            scale,
            origin: (x, y),
            opens,
            revealed: Cell::new(false),
            window,
            _raised: raised,
        };
        surface.request_reveal();
        Ok(surface)
    }

    fn hwnd(&self) -> HWND {
        self.window.0
    }

    /// Asks for `WM_REVEAL` once the compositor has committed the first frame, so the menu never shows blank.
    fn request_reveal(&self) {
        let handle = self.hwnd().0 as isize;
        let post = move || {
            // SAFETY: posting to a window that may already be gone only fails.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(handle as *mut _)),
                    WM_REVEAL,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        };
        crate::commit::after(&self.compositor, move |commit| {
            if let Some(line) = commit.note("menu") {
                crate::log::note(&line);
            }
            post();
        });
    }

    /// Shows the window and slides it in from its anchor's side, fading up, on the user tier.
    fn reveal(&self) -> Result<()> {
        if self.revealed.replace(true) {
            return Ok(());
        }
        // Shown at the top of the topmost windows, above its owner's other topmost windows too (the preview card
        // draws in a topmost window beside the one that owns the menu, which covered the menu on 2026-11-16).
        // SAFETY: the menu's own window. Should the move fail, the menu still shows, only perhaps lower.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd(),
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        if !motion::animations_enabled() {
            return self.root.SetOpacity(1.0);
        }
        let c = &self.compositor;
        let (x1, y1, x2, y2) = motion::CARD_EASE;
        let ease =
            c.CreateCubicBezierEasingFunction(Vector2 { X: x1, Y: y1 }, Vector2 { X: x2, Y: y2 })?;
        let slide = OPEN_SLIDE * self.scale * if self.opens == Opens::Down { -1.0 } else { 1.0 };
        let duration = motion::time_span(motion::USER_OPEN_MS);
        let offset = c.CreateVector3KeyFrameAnimation()?;
        offset.InsertKeyFrame(
            0.0,
            Vector3 {
                X: 0.0,
                Y: slide,
                Z: 0.0,
            },
        )?;
        offset.InsertKeyFrameWithEasingFunction(1.0, Vector3::zero(), &ease)?;
        offset.SetDuration(duration)?;
        let alpha = c.CreateScalarKeyFrameAnimation()?;
        alpha.InsertKeyFrame(0.0, 0.0)?;
        alpha.InsertKeyFrame(motion::CARD_OPEN_FADE_END, 1.0)?;
        alpha.InsertKeyFrame(1.0, 1.0)?;
        alpha.SetDuration(duration)?;
        self.root
            .StartAnimation(&HSTRING::from("Offset"), &offset)?;
        self.root.StartAnimation(&HSTRING::from("Opacity"), &alpha)
    }

    /// Lights `row` (pressed or hovered), or nothing.
    fn light(&self, row: Option<usize>, pressed: bool) -> Result<()> {
        let Some(row) = row else {
            return self.highlight.SetIsVisible(false);
        };
        self.highlight
            .SetBrush(if pressed { &self.press } else { &self.hover })?;
        self.highlight.SetOffset(Vector3 {
            X: INSET * self.scale,
            Y: (self.plan.tops[row] * self.scale).round(),
            Z: 0.0,
        })?;
        self.highlight.SetIsVisible(true)
    }

    /// The pickable row under the screen point `pt`, and whether `pt` is on the menu at all.
    fn hit(&self, rows: &[Row], pt: POINT) -> (Option<usize>, bool) {
        let (x, y) = (pt.x - self.origin.0, pt.y - self.origin.1);
        let inside = x >= 0
            && y >= 0
            && (x as f32) < self.plan.w * self.scale
            && (y as f32) < self.plan.h * self.scale;
        let row = inside
            .then(|| self.plan.row_at(rows, y as f32 / self.scale))
            .flatten();
        (row, inside)
    }

    /// Fades the menu out on the user tier, then lets `WM_GONE` destroy it; at once when animations are off, it
    /// never showed, or the motion can't start.
    fn close(self) {
        if !self.revealed.get() || !motion::animations_enabled() {
            self.destroy();
            return;
        }
        let handle = self.hwnd().0 as isize;
        let faded = (|| -> Result<()> {
            let c = &self.compositor;
            let batch = c.CreateScopedBatch(CompositionBatchTypes::Animation)?;
            let alpha = c.CreateScalarKeyFrameAnimation()?;
            alpha.InsertKeyFrame(1.0, 0.0)?;
            alpha.SetDuration(motion::time_span(motion::USER_CLOSE_MS))?;
            self.root
                .StartAnimation(&HSTRING::from("Opacity"), &alpha)?;
            batch.End()?;
            batch.Completed(
                &TypedEventHandler::<_, CompositionBatchCompletedEventArgs>::new(move |_, _| {
                    // SAFETY: posting to a window that may already be gone only fails.
                    let _ = unsafe {
                        PostMessageW(Some(HWND(handle as *mut _)), WM_GONE, WPARAM(0), LPARAM(0))
                    };
                    Ok(())
                }),
            )?;
            Ok(())
        })();
        if faded.is_ok() {
            CLOSING.with_borrow_mut(|closing| closing.push(self));
        } else {
            self.destroy();
        }
    }

    /// Drops everything the menu made, then hands the heaps' freed memory back to Windows. Without that the heaps
    /// keep it committed: on a desktop PC a test process opening 25 menus held its live heap at 1 MiB while its committed
    /// heap climbed from 1 to 7 MiB (`sill::memory::release_free_heap`, which the idle releases also call).
    fn destroy(self) {
        drop(self);
        crate::memory::release_free_heap();
    }
}

/// What a key does to the open menu.
enum Key {
    Pick(usize),
    Dismiss,
    Select(Option<usize>),
    Nothing,
}

/// `repeat` is a key held down: the key that opened the menu (the Menu key, Shift+F10) repeating must not close it.
fn key(rows: &[Row], selected: Option<usize>, vk: VIRTUAL_KEY, repeat: bool) -> Key {
    match vk {
        VK_ESCAPE => Key::Dismiss,
        VK_MENU | VK_F10 | VK_APPS if repeat => Key::Nothing,
        VK_MENU | VK_F10 | VK_APPS => Key::Dismiss,
        VK_DOWN => Key::Select(step(rows, selected, true)),
        VK_UP => Key::Select(step(rows, selected, false)),
        VK_HOME => Key::Select(step(rows, None, true)),
        VK_END => Key::Select(step(rows, None, false)),
        VK_RETURN | VK_SPACE => match selected {
            Some(row) if rows[row].pickable() => Key::Pick(row),
            _ => Key::Nothing,
        },
        // Letters and digits: their virtual-key codes are their capital ASCII characters. Codes in the lowercase
        // range are other keys (the number pad, F1 to F11).
        VIRTUAL_KEY(code)
            if char::from_u32(u32::from(code))
                .is_some_and(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) =>
        {
            match jump(rows, selected, char::from(code as u8)) {
                Some(row) => Key::Select(Some(row)),
                None => Key::Nothing,
            }
        }
        _ => Key::Nothing,
    }
}

/// Runs the menu until a row is picked (its index) or it is dismissed (None).
fn run(surface: &Surface, rows: &[Row]) -> Option<usize> {
    let hwnd = surface.hwnd();
    OPEN.set(hwnd.0 as isize);
    // SAFETY: plain queries and the capture for the menu's own window, on its thread.
    FRONT.set(unsafe { GetForegroundWindow() }.0 as isize);
    DISMISSED.set(false);
    // SAFETY: an out-of-context hook on this thread; `foreground_changed` runs here while the loop waits.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    unsafe { SetCapture(hwnd) };
    let mut last = POINT::default();
    // SAFETY: a stack POINT for the call to fill. The first move Windows makes up for the new window is still.
    let _ = unsafe { GetCursorPos(&mut last) };
    let (mut selected, mut pressed): (Option<usize>, Option<usize>) = (None, None);
    let picked = loop {
        if DISMISSED.get() {
            break None;
        }
        let mut msg = MSG::default();
        // SAFETY: the thread's own message queue; `msg` outlives the call.
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) }.0;
        if got == 0 {
            // WM_QUIT belongs to the app's own loop: put it back and close.
            unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            break None;
        }
        if got == -1 {
            break None;
        }
        let lit = match msg.message {
            WM_REVEAL if msg.hwnd == hwnd => {
                if surface.reveal().is_err() {
                    // The open motion couldn't start: the menu shows at rest instead.
                    let _ = surface.root.SetOpacity(1.0);
                }
                continue;
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                // Bit 30 of the key message's lParam: the key was already down (a repeat). Alt closes, as in Windows.
                let repeat = msg.lParam.0 & (1 << 30) != 0;
                match key(rows, selected, VIRTUAL_KEY(msg.wParam.0 as u16), repeat) {
                    Key::Pick(row) => break Some(row),
                    Key::Dismiss => break None,
                    Key::Select(row) => {
                        selected = row;
                        pressed = None;
                        true
                    }
                    Key::Nothing => continue,
                }
            }
            // The rest of the keyboard belongs to the menu while it shows, so nothing types into the window under it.
            WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR => {
                continue;
            }
            WM_MOUSEMOVE => {
                if msg.pt.x == last.x && msg.pt.y == last.y {
                    continue;
                }
                last = msg.pt;
                let (row, _) = surface.hit(rows, msg.pt);
                if row == selected {
                    continue;
                }
                selected = row;
                true
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN
            | WM_NCMBUTTONDOWN | WM_NCXBUTTONDOWN => {
                let (row, inside) = surface.hit(rows, msg.pt);
                if !inside {
                    // A click elsewhere closes the menu and goes no further, as with Windows' menus.
                    break None;
                }
                pressed = row;
                selected = row;
                true
            }
            WM_LBUTTONUP | WM_RBUTTONUP => {
                let (row, _) = surface.hit(rows, msg.pt);
                if let Some(row) = row.filter(|&row| pressed == Some(row)) {
                    break Some(row);
                }
                pressed = None;
                true
            }
            m if (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&m)
                || (WM_NCMOUSEMOVE..=WM_NCXBUTTONDBLCLK).contains(&m) =>
            {
                continue;
            }
            _ => {
                // SAFETY: an ordinary message for one of this thread's windows.
                unsafe { DispatchMessageW(&msg) };
                continue;
            }
        };
        // Moving and recoloring a visual the menu owns; should it fail, the menu still works with the keys and
        // clicks, only without the highlight, so there is nothing to tell.
        if lit {
            let _ = surface.light(selected, pressed.is_some() && pressed == selected);
            // The highlight is a visual's change, committed as this loop next dispatches: its input is timed to here.
            let kind = match msg.message {
                WM_MOUSEMOVE => timed::HOVER,
                WM_KEYDOWN | WM_SYSKEYDOWN => timed::KEY,
                _ => timed::PRESS,
            };
            crate::latency::begin(kind, msg.message, msg.lParam.0);
            crate::latency::finish(kind);
        }
    };
    OPEN.set(0);
    // SAFETY: the capture is the menu's own; releasing it sends WM_CAPTURECHANGED, which `OPEN` now ignores.
    let _ = unsafe { ReleaseCapture() };
    if !hook.is_invalid() {
        let _ = unsafe { UnhookWinEvent(hook) };
    }
    picked
}

/// Closes the open menu when a window other than the one in front at its opening takes the foreground.
unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    front: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    let open = OPEN.get();
    if open == 0 || front.0 as isize == FRONT.get() || front.0 as isize == open {
        return;
    }
    dismiss(open);
}

/// Marks the open menu `open` dismissed and wakes its loop.
fn dismiss(open: isize) {
    DISMISSED.set(true);
    // SAFETY: the menu's own window; a failed post only leaves the flag for the next message.
    let _ = unsafe { PostMessageW(Some(HWND(open as *mut _)), WM_NULL, WPARAM(0), LPARAM(0)) };
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // A menu fading out lets the pointer through to what is under it.
        WM_NCHITTEST if OPEN.get() != hwnd.0 as isize => LRESULT(HTTRANSPARENT as isize),
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            if OPEN.get() == hwnd.0 as isize {
                dismiss(hwnd.0 as isize);
            }
            LRESULT(0)
        }
        WM_GONE => {
            let gone = CLOSING.with_borrow_mut(|closing| {
                let at = closing.iter().position(|surface| surface.hwnd() == hwnd)?;
                Some(closing.swap_remove(at))
            });
            // Destroyed outside the borrow: its window's destruction runs this procedure again.
            if let Some(surface) = gone {
                surface.destroy();
            }
            LRESULT(0)
        }
        // A fading menu's window destroyed before its `WM_GONE` (Windows destroys owned windows with their owner):
        // that message can no longer arrive, so the menu goes now instead of waiting in `CLOSING` for the thread's
        // end. A menu its own `destroy` takes down has already left `CLOSING`.
        WM_DESTROY => {
            let orphan = CLOSING.with_borrow_mut(|closing| {
                let at = closing.iter().position(|surface| surface.hwnd() == hwnd)?;
                Some(closing.swap_remove(at))
            });
            if let Some(mut surface) = orphan {
                crate::log::note("menu: its window was destroyed during the close motion");
                // The window is already being destroyed; the surface must not destroy it again.
                surface.window.0 = HWND::default();
                surface.destroy();
            }
            LRESULT(0)
        }
        // SAFETY: the default procedure, with the arguments this procedure was called with.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The menu's hidden window at `(x, y, w, h)` screen pixels, owned by `owner` so it stays above it, never taking
/// the foreground or a shadow and frame from Windows: the glass, corners, rim, and shadow are all drawn, the
/// shadow in the window's transparent margin around the menu.
fn create_window(owner: HWND, (x, y, w, h): (i32, i32, i32, i32)) -> Result<Window> {
    // SAFETY: plain class registration and window creation on the caller's thread; `proc` is this module's.
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        // Zero when the class is already registered (a second menu), which is fine.
        RegisterClassW(&class);
        let window = Window(CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            CLASS,
            w!("Menu"),
            WS_POPUP,
            x,
            y,
            w,
            h,
            Some(owner),
            None,
            Some(module.into()),
            None,
        )?);
        crate::backdrop::enable_host_backdrop(window.0);
        Ok(window)
    }
}

/// The work area and DPI scale of the monitor holding `at`, or the nearest one.
fn monitor_at(at: (i32, i32)) -> (Area, f32) {
    // SAFETY: plain monitor queries into stack structs that outlive the calls.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: at.0, y: at.1 }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            Area {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            }
        } else {
            // The primary screen, so a failed query never leaves a zero-sized area.
            Area {
                x: 0,
                y: 0,
                w: GetSystemMetrics(SM_CXSCREEN).max(1),
                h: GetSystemMetrics(SM_CYSCREEN).max(1),
            }
        };
        let (mut dx, mut dy) = (0u32, 0u32);
        let scale =
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
                dx as f32 / BASE_DPI
            } else {
                1.0
            };
        (work, scale)
    }
}

/// Makes a dispatcher queue for this thread when it has none; a compositor needs one. The suite's UI threads all
/// have one already.
fn ensure_queue() -> Result<()> {
    if DispatcherQueue::GetForCurrentThread().is_ok() {
        return Ok(());
    }
    // SAFETY: a queue for the current thread, kept in a thread-local for the thread's life.
    let controller = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })
    }?;
    QUEUE.with_borrow_mut(|queue| *queue = Some(controller));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_F1, VK_NUMPAD1, VK_Q};

    fn rows() -> Vec<Row<'static>> {
        vec![
            Row::item("Pin"),
            Row::disabled("Stash 0.1.0"),
            Row::item("Quit Stash"),
        ]
    }

    #[test]
    fn a_letter_jumps_but_function_and_number_pad_keys_dont() {
        let rows = rows();
        assert!(matches!(
            key(&rows, None, VK_Q, false),
            Key::Select(Some(2))
        ));
        // F1 is 0x70 ("p") and Numpad 1 is 0x61 ("a") in ASCII; neither is a letter key.
        assert!(matches!(key(&rows, None, VK_F1, false), Key::Nothing));
        assert!(matches!(key(&rows, None, VK_NUMPAD1, false), Key::Nothing));
    }

    #[test]
    fn enter_picks_only_a_pickable_row_and_a_held_menu_key_keeps_the_menu() {
        let rows = rows();
        assert!(matches!(
            key(&rows, Some(0), VK_RETURN, false),
            Key::Pick(0)
        ));
        assert!(matches!(key(&rows, None, VK_RETURN, false), Key::Nothing));
        assert!(matches!(key(&rows, None, VK_APPS, true), Key::Nothing));
        assert!(matches!(key(&rows, None, VK_APPS, false), Key::Dismiss));
        assert!(matches!(key(&rows, None, VK_ESCAPE, true), Key::Dismiss));
    }

    /// A hidden window to own the test's menus.
    fn owner() -> Result<HWND> {
        // SAFETY: a plain hidden popup of a system class, on the test's thread, which destroys it.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("owner"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                None,
                None,
            )
        }
    }

    /// A menu shown and closed with its fade running, as Esc or a pick leaves it, in `CLOSING`.
    fn fading(owner: HWND, rows: &[Row]) -> Result<()> {
        let surface = Surface::new(owner, (100, 100), Align::Left, rows)?;
        surface.revealed.set(true);
        surface.close();
        assert_eq!(CLOSING.with_borrow(Vec::len), 1, "the menu fades out");
        Ok(())
    }

    /// No menu may wait in `CLOSING` for the thread-local destructors: one left there was closed inside
    /// `ExitProcess`, which crashed `peep quit` with 0xC000000D (`shutdown`).
    #[test]
    fn desktop_a_fading_menu_goes_with_its_owner_and_at_shutdown() -> Result<()> {
        if !motion::animations_enabled() {
            eprintln!(
                "skipped: Windows' animation effects are off, so a menu closes without fading"
            );
            return Ok(());
        }
        let rows = rows();
        let first = owner()?;
        fading(first, &rows)?;
        // SAFETY: the test's own window; destroying it takes the menu's window with it.
        unsafe { DestroyWindow(first)? };
        assert_eq!(
            CLOSING.with_borrow(Vec::len),
            0,
            "the menu went with its owner"
        );

        let second = owner()?;
        fading(second, &rows)?;
        shutdown();
        assert_eq!(
            CLOSING.with_borrow(Vec::len),
            0,
            "shutdown took the fading menu"
        );
        // SAFETY: the test's own window.
        unsafe { DestroyWindow(second) }
    }
}
