//! The suite's hover tooltip: a small glass popup with the Smoke tint and rim, for controls that are glyphs only
//! (Glimpse's pill and card, Flip's card) or whose use isn't obvious (the preview card's drag handle). It never
//! takes focus or the pointer. Its owner makes it on its own compositor and graphics device, shows it once the
//! pointer has rested for `hover_delay`, and drops it with its own window.
//!
//! Its corners and shadow are its own visuals, WinUI's for a tooltip (`shadow::TOOLTIP`), in a window grown by the
//! shadow's room, rather than DWM's frame of a captioned window: a passing message (`flash`) fades only its visuals,
//! and DWM's shadow stayed at full strength through the fade and outlasted the words by a frame (seen 2026-11-16).

mod place;
mod rest;

pub use place::{Area, Side};
pub use rest::{Change, Rest};

use place::origin;

use crate::{palette::Rgba, shadow, shape::CONTROL_RADIUS, smoke::SmokeTokens};
use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use windows::{
    Foundation::{Size, TimeSpan},
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionGraphicsDevice, CompositionStretch, Compositor,
            ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
        },
    },
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_COLOR_F},
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ROUNDED_RECT, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_MEASURING_MODE_NATURAL,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_TEXT_METRICS, DWriteCreateFactory, IDWriteFactory,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::Composition::{ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop},
        },
        UI::{
            Controls::HOVER_DEFAULT,
            Input::KeyboardAndMouse::{TME_HOVER, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::*,
        },
    },
    core::{HSTRING, Interface, PCWSTR, Result, w},
};
use windows_numerics::{Matrix3x2, Vector2};

/// Popup height and text size in DIPs.
const HEIGHT: f32 = 30.0;
const FONT: f32 = 13.0;
/// Room left and right of the text.
const PAD: f32 = 12.0;
/// Space between the tooltip and what it labels: WinUI's gap for a tooltip placed against its control rather than the
/// pointer (12 DIPs, the keyboard offset in microsoft-ui-xaml `ToolTip_Partial.cpp`; its mouse tooltip sits 20 DIPs
/// from the pointer, which rests inside the control). 8 felt crowded under the PDF Contents pin (hand check,
/// 2026-11-23).
const GAP: f64 = 12.0;
/// Room a tooltip keeps from the work area's edge, in DIPs: Banners' default edge gap (9, `DEFAULT_EDGE_GAP_PX` in
/// Flip's and Glimpse's `theme.rs`), the room the suite's cards keep, so a tooltip clamped at the screen edge lines
/// up with the card it labels instead of touching the edge (Flip's Edit tip, ux review 2026-11-26).
const EDGE_GAP: f64 = 9.0;
/// Layout width limit in DIPs, far wider than any tooltip label, so text never wraps.
const MAX_TEXT_WIDTH: f32 = 1200.0;
/// The near-white text used on every glass surface (#F5F5F5).
pub(crate) const INK: D2D1_COLOR_F = D2D1_COLOR_F {
    r: 0.96,
    g: 0.96,
    b: 0.96,
    a: 1.0,
};
/// Windows' default hover time (`SPI_GETMOUSEHOVERTIME`), used only if the setting can't be read.
const DEFAULT_HOVER_MS: u32 = 400;
/// Where Windows itself parks minimized windows: far off every monitor, so the hidden popup never shows.
const OFFSCREEN: i32 = -32000;

/// The pointer's place on screen, or None when Windows won't say.
fn cursor() -> Option<POINT> {
    let mut at = POINT::default();
    // SAFETY: GetCursorPos writes one POINT through the pointer, which outlives the call.
    unsafe { GetCursorPos(&mut at) }.ok().map(|()| at)
}

/// Whether a press still holds a tooltip off after a leave: only while the pointer hasn't moved from the press.
fn still_pressed(pressed: bool, pressed_at: Option<POINT>, now: Option<POINT>) -> bool {
    pressed && pressed_at.is_some() && pressed_at == now
}

/// How long the pointer rests on a control before its tooltip shows: Windows' hover time.
pub fn hover_delay() -> Duration {
    let mut ms = 0u32;
    // SAFETY: SPI_GETMOUSEHOVERTIME writes one u32 through the pointer, which outlives the call.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEHOVERTIME,
            0,
            Some((&raw mut ms).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    Duration::from_millis(u64::from(if read.is_ok() && ms > 0 {
        ms
    } else {
        DEFAULT_HOVER_MS
    }))
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // The pointer passes through, so the tooltip can't take the hover from the control under it.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // SAFETY: the default procedure, with the arguments this procedure was called with.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Destroys a window when dropped, so a tooltip that fails halfway through construction leaves none behind.
pub(crate) struct Window(pub(crate) HWND);

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the window is this value's own. Teardown: nothing can retry a window that won't destroy.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// A hidden, off-screen popup of window class `class` that never takes focus, with the glass backdrop and no frame
/// from Windows: its corners and shadow are drawn (`Tip::new`).
fn create_popup(class: PCWSTR) -> Result<Window> {
    // SAFETY: plain window class registration and creation on the caller's UI thread; `proc` is this module's.
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        // Zero when the class is already registered (a second tooltip), which is fine.
        RegisterClassW(&wc);
        let window = Window(CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            w!("Tooltip"),
            WS_POPUP,
            OFFSCREEN,
            OFFSCREEN,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )?);
        crate::backdrop::enable_host_backdrop(window.0);
        Ok(window)
    }
}

pub(crate) fn solid(compositor: &Compositor, c: Rgba) -> Result<CompositionBrush> {
    compositor
        .CreateColorBrushWithColor(Color {
            A: (c.a * 255.0).round() as u8,
            R: c.r,
            G: c.g,
            B: c.b,
        })?
        .cast()
}

/// A sprite filling `root`'s top-left `1 x 1` until it is sized, painted with `brush`.
pub(crate) fn sprite(
    compositor: &Compositor,
    root: &ContainerVisual,
    brush: &CompositionBrush,
) -> Result<SpriteVisual> {
    let sprite = compositor.CreateSpriteVisual()?;
    sprite.SetBrush(brush)?;
    root.Children()?.InsertAtTop(&sprite)?;
    Ok(sprite)
}

/// A brush of a new `w` by `h` pixel surface that `draw` painted, one Direct2D unit per pixel.
pub(crate) fn painted_brush(
    compositor: &Compositor,
    device: &CompositionGraphicsDevice,
    (w, h): (f32, f32),
    draw: impl FnOnce(&ID2D1DeviceContext) -> Result<()>,
) -> Result<CompositionBrush> {
    let surface = device.CreateDrawingSurface(
        Size {
            Width: w,
            Height: h,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )?;
    // SAFETY: BeginDraw and EndDraw bracket the drawing on this thread; EndDraw runs even when drawing fails.
    unsafe {
        let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
        let mut offset = POINT::default();
        let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
        let pixel_dpi = USER_DEFAULT_SCREEN_DPI as f32;
        dc.SetDpi(pixel_dpi, pixel_dpi);
        dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
        dc.Clear(Some(&D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }));
        let drawn = draw(&dc);
        let ended = interop.EndDraw();
        drawn?;
        ended?;
    }
    let brush = compositor.CreateSurfaceBrushWithSurface(&surface)?;
    brush.SetStretch(CompositionStretch::Fill)?;
    brush.cast()
}

pub struct Tip {
    window: Window,
    _target: DesktopWindowTarget,
    compositor: Compositor,
    device: CompositionGraphicsDevice,
    /// The whole window: the shadow and, over it, the body. A `flash` fades it.
    root: ContainerVisual,
    /// The tooltip itself with its shadow, the shadow's room in from the window's corner.
    body: shadow::Body,
    glass: SpriteVisual,
    ink: SpriteVisual,
    rim: Rgba,
    scale: f64,
    /// The body's size in pixels from the last `show`, for `move_to`; zero before the first.
    size: Cell<(i32, i32)>,
    /// Bumped by every show and hide, so a reveal still waiting on the compositor can tell it is stale.
    showing: Arc<AtomicUsize>,
}

impl Drop for Tip {
    fn drop(&mut self) {
        // A reveal still waiting on the compositor must not show a window that is about to be destroyed.
        self.showing.fetch_add(1, Ordering::Relaxed);
    }
}

impl Tip {
    /// A hidden tooltip drawn at `scale` (the owner's DPI scale), in a window of class `class` (one name per
    /// app). COM must be initialized on this thread, which must be the one that owns `compositor`.
    pub fn new(
        class: PCWSTR,
        scale: f64,
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
    ) -> Result<Tip> {
        let window = create_popup(class)?;
        let smoke = SmokeTokens::NEUTRAL;
        // SAFETY: the window is this tooltip's own, on this COM-initialized UI thread.
        let target: DesktopWindowTarget = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(window.0, false)
        }?;
        let root = compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        let body = shadow::Body::new(
            compositor,
            &root,
            shadow::TOOLTIP,
            CONTROL_RADIUS * scale as f32,
            scale as f32,
        )?;
        let glass = sprite(
            compositor,
            &body.visual,
            &crate::glass::glass_brush(compositor, &solid(compositor, smoke.tint)?)?,
        )?;
        let ink = sprite(
            compositor,
            &body.visual,
            &solid(
                compositor,
                Rgba {
                    r: 0,
                    g: 0,
                    b: 0,
                    a: 0.0,
                },
            )?,
        )?;
        Ok(Tip {
            window,
            _target: target,
            compositor: compositor.clone(),
            device: device.clone(),
            root,
            body,
            glass,
            ink,
            rim: smoke.rim,
            scale,
            size: Cell::new((0, 0)),
            showing: Arc::default(),
        })
    }

    /// The tooltip's window, for an owner that sets more on it (Glimpse keeps it out of screen captures).
    pub fn hwnd(&self) -> HWND {
        self.window.0
    }

    pub fn hide(&self) {
        self.showing.fetch_add(1, Ordering::Relaxed);
        // SAFETY: the window is this tooltip's own. ShowWindow returns the previous visibility, not an error.
        let _ = unsafe { ShowWindow(self.window.0, SW_HIDE) };
    }

    /// Shows `words` centered on `side` of `anchor` (screen pixels), or on the other side when there's no room,
    /// inside `work`.
    pub fn show(&self, words: &str, anchor: Area, work: Area, side: Side) -> Result<()> {
        self.show_at(words, anchor, work, side, None)
    }

    /// `show`, taking the other side when `side` would cover `clear_of` and the other side has room: for a control
    /// on a card with a close chip (`close_chip::place`), so its tip never lands on the chip.
    pub fn show_clear_of(
        &self,
        words: &str,
        anchor: Area,
        work: Area,
        side: Side,
        clear_of: Area,
    ) -> Result<()> {
        self.show_at(words, anchor, work, side, Some(clear_of))
    }

    fn show_at(
        &self,
        words: &str,
        anchor: Area,
        work: Area,
        side: Side,
        clear_of: Option<Area>,
    ) -> Result<()> {
        let label: Vec<u16> = words.encode_utf16().collect();
        let scale = self.scale as f32;
        // SAFETY: DirectWrite copies the text; the factory, format, and layout live through the measuring and
        // drawing below, and `metrics` is the size GetMetrics writes.
        let (format, w, h) = unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = factory.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                FONT * scale,
                w!("en-us"),
            )?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            let h = (HEIGHT * scale).round();
            let layout = factory.CreateTextLayout(&label, &format, MAX_TEXT_WIDTH * scale, h)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            (
                format,
                (metrics.widthIncludingTrailingWhitespace.ceil() + 2.0 * PAD * scale).round(),
                h,
            )
        };

        // SAFETY: draw calls on the open drawing session `painted_brush` hands over.
        let brush = painted_brush(&self.compositor, &self.device, (w, h), |dc| unsafe {
            let ink = dc.CreateSolidColorBrush(&INK, None)?;
            let area = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: w,
                bottom: h,
            };
            dc.DrawText(
                &label,
                &format,
                &area,
                &ink,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
            let rim = self.rim;
            let half = 0.5 * scale;
            let color = D2D1_COLOR_F {
                r: f32::from(rim.r) / 255.0,
                g: f32::from(rim.g) / 255.0,
                b: f32::from(rim.b) / 255.0,
                a: rim.a as f32,
            };
            let edge = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: half,
                    top: half,
                    right: w - half,
                    bottom: h - half,
                },
                radiusX: CONTROL_RADIUS * scale - half,
                radiusY: CONTROL_RADIUS * scale - half,
            };
            dc.DrawRoundedRectangle(&edge, &dc.CreateSolidColorBrush(&color, None)?, scale, None);
            Ok(())
        })?;
        self.ink.SetBrush(&brush)?;
        let size = Vector2 { X: w, Y: h };
        self.body.resize(size)?;
        self.glass.SetSize(size)?;
        self.ink.SetSize(size)?;

        let (w, h) = (w as i32, h as i32);
        self.size.set((w, h));
        let (x, y, w, h) = self.window_rect(anchor, work, side, clear_of);
        self.root.SetSize(Vector2 {
            X: w as f32,
            Y: h as f32,
        })?;
        // SAFETY: the window is this tooltip's own.
        unsafe {
            SetWindowPos(
                self.window.0,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE,
            )
        }?;
        // The words are drawn, so the window's title is the only place outside the pixels that holds them: UI
        // Automation reads it as the tooltip's name, and screen tests read the words from it
        // A title that won't set only loses that.
        // SAFETY: the window is this tooltip's own; Windows copies the string.
        let _ = unsafe { SetWindowTextW(self.window.0, &HSTRING::from(words)) };

        // Shown once the compositor has the new text and size, so it never appears stale.
        let token = self.showing.fetch_add(1, Ordering::Relaxed) + 1;
        let (showing, handle) = (self.showing.clone(), self.window.0.0 as isize);
        let show = move || {
            if showing.load(Ordering::Relaxed) == token {
                // SAFETY: `Tip::drop` and `hide` make this token stale before the window goes, so the handle is
                // live here. ShowWindowAsync returns the previous visibility, not an error.
                let _ = unsafe { ShowWindowAsync(HWND(handle as *mut _), SW_SHOWNOACTIVATE) };
            }
        };
        crate::commit::after(&self.compositor, move |commit| {
            if let Some(line) = commit.note("tooltip") {
                crate::log::note(&line);
            }
            show();
        });
        Ok(())
    }

    /// Moves the tooltip `show` last drew to `side` of `anchor` inside `work`, without drawing it again: for a tip
    /// that follows the pointer every frame while its words change only now and then (Glimpse's capture timer).
    /// Does nothing before the first `show`, and keeps clear of nothing (`show_clear_of`): that timer has no chip.
    pub fn move_to(&self, anchor: Area, work: Area, side: Side) -> Result<()> {
        if self.size.get().0 == 0 {
            return Ok(());
        }
        let (x, y, _, _) = self.window_rect(anchor, work, side, None);
        // SAFETY: the window is this tooltip's own. Its size and z-order stay as `show` set them.
        unsafe {
            SetWindowPos(
                self.window.0,
                None,
                x,
                y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            )
        }
    }

    /// The window for the body `show` last sized, placed on `side` of `anchor` inside `work`, `EDGE_GAP` in from its
    /// edges, and clear of `clear_of` when it can be: the body's place (`origin`) grown by the shadow's room. The
    /// shadow may reach past `work`, as the dropdown's does.
    fn window_rect(
        &self,
        anchor: Area,
        work: Area,
        side: Side,
        clear_of: Option<Area>,
    ) -> (i32, i32, i32, i32) {
        let gap = (GAP * self.scale).round() as i32;
        let edge = (EDGE_GAP * self.scale).round() as i32;
        self.body.room.window(
            origin(
                anchor,
                work.inset(edge),
                self.size.get(),
                gap,
                side,
                clear_of,
            ),
            self.size.get(),
        )
    }

    /// Shows `words` as a passing message (`show`), fading in over `FLASH_FADE_IN`, staying for `hold`, then
    /// fading out over `FLASH_FADE_OUT`, all on the compositor, so nothing runs meanwhile. Returns how long it takes
    /// in all, `DROP_SLACK` included; the owner drops the tip after that (or calls `fade_now` to end it early). The
    /// shadow is one of its visuals, so it fades with the words and nothing is left. Without `animate`
    /// (Windows' animation effects off, `motion::animations_enabled`) it appears at once, stays for the same
    /// `hold`, and goes at once when the owner drops it (cohesion rule 5: no motion, same timing).
    pub fn flash(
        &self,
        words: &str,
        anchor: Area,
        work: Area,
        side: Side,
        hold: Duration,
        animate: bool,
    ) -> Result<Duration> {
        self.show(words, anchor, work, side)?;
        if !animate {
            self.set_opacity(1.0)?;
            return Ok(hold);
        }
        let total = FLASH_FADE_IN + hold + FLASH_FADE_OUT;
        let share = |d: Duration| (d.as_secs_f64() / total.as_secs_f64()) as f32;
        let alpha = self.compositor.CreateScalarKeyFrameAnimation()?;
        alpha.InsertKeyFrame(0.0, 0.0)?;
        alpha.InsertKeyFrame(share(FLASH_FADE_IN), 1.0)?;
        alpha.InsertKeyFrame(share(FLASH_FADE_IN + hold), 1.0)?;
        alpha.InsertKeyFrame(1.0, 0.0)?;
        alpha.SetDuration(time_span(total))?;
        self.root
            .StartAnimation(&HSTRING::from("Opacity"), &alpha)?;
        Ok(total + DROP_SLACK)
    }

    /// Fades a `flash` out from wherever it is now, over `FLASH_FADE_EARLY`: its card is closing, at the user's
    /// word. Returns how long that takes, `DROP_SLACK` included. Without `animate` it goes at once.
    pub fn fade_now(&self, animate: bool) -> Result<Duration> {
        if !animate {
            self.set_opacity(0.0)?;
            return Ok(Duration::ZERO);
        }
        let alpha = self.compositor.CreateScalarKeyFrameAnimation()?;
        alpha.InsertExpressionKeyFrame(0.0, &HSTRING::from("this.StartingValue"))?;
        alpha.InsertKeyFrame(1.0, 0.0)?;
        alpha.SetDuration(time_span(FLASH_FADE_EARLY))?;
        self.root
            .StartAnimation(&HSTRING::from("Opacity"), &alpha)?;
        Ok(FLASH_FADE_EARLY + DROP_SLACK)
    }

    /// Sets the tip's opacity at once, stopping a fade still running on it (a set value holds only then).
    fn set_opacity(&self, opacity: f32) -> Result<()> {
        self.root.StopAnimation(&HSTRING::from("Opacity"))?;
        self.root.SetOpacity(opacity)
    }
}

/// Asks Windows for one `WM_MOUSEHOVER` once the pointer rests over `hwnd` for the system's hover time
/// (`SPI_GETMOUSEHOVERTIME`). Call it on each pointer move over a control with a `Hover`; a move cancels and restarts
/// the wait, so the message comes only after a real rest.
pub fn arm_hover(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_HOVER,
        hwndTrack: hwnd,
        dwHoverTime: HOVER_DEFAULT,
    };
    // SAFETY: the structure lives through the call. Without it the tooltip just doesn't appear this rest.
    let _ = unsafe { TrackMouseEvent(&mut track) };
}

/// The work area of the monitor nearest `anchor`, for a tooltip's `work`; the anchor itself if Windows can't say.
pub fn work_area(anchor: Area) -> Area {
    let rect = windows::Win32::Foundation::RECT {
        left: anchor.x,
        top: anchor.y,
        right: anchor.x + anchor.w,
        bottom: anchor.y + anchor.h,
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries; `info` is this frame's and sized as the call requires.
    let read =
        unsafe { GetMonitorInfoW(MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST), &mut info) };
    if !read.as_bool() {
        return anchor;
    }
    let r = info.rcWork;
    Area {
        x: r.left,
        y: r.top,
        w: r.right - r.left,
        h: r.bottom - r.top,
    }
}

/// One control's tooltip, timed by Windows' hover message instead of the owner's own clock: the owner calls
/// `arm_hover` on each pointer move over the control, and passes on the `WM_MOUSEHOVER` that follows (`rest`), a
/// press on the control (`press`), each pointer move in its window with whether it is on the control (`moved`), and
/// the pointer leaving the window (`leave`). A press hides the tooltip and keeps it away
/// until the pointer leaves, so it doesn't come back over the menu the press opened (`docs/design.md`, Shared
/// plumbing). The tooltip's window exists only while it shows, so a control that is rarely hovered keeps nothing
/// around, an owner that drops its graphics device when idle (Banners) holds none of it, and a move to a monitor
/// at another scale needs nothing: each tooltip is made at the scale `rest` is given.
pub struct Hover {
    class: PCWSTR,
    tip: Option<Tip>,
    /// Pressed since the pointer came onto the control.
    pressed: bool,
    /// Where the pointer was at that press (screen pixels), when Windows said.
    pressed_at: Option<POINT>,
    /// Keep the tooltip out of screen captures, as the control it labels is (Glimpse's card chip).
    hidden_from_capture: bool,
}

/// Where a `Hover`'s tooltip goes and what it draws with, for `Hover::rest`.
pub struct Place<'a> {
    /// The control, in screen pixels.
    pub anchor: Area,
    pub side: Side,
    /// The control's DPI scale.
    pub scale: f64,
    pub compositor: &'a Compositor,
    pub device: &'a CompositionGraphicsDevice,
}

impl Hover {
    /// No tooltip yet; it will be a window of class `class` (one name per control kind).
    pub const fn new(class: PCWSTR) -> Hover {
        Hover {
            class,
            tip: None,
            pressed: false,
            pressed_at: None,
            hidden_from_capture: false,
        }
    }

    /// Keeps every tooltip this shows out of screen captures and recordings (`WDA_EXCLUDEFROMCAPTURE`).
    pub fn hide_from_capture(&mut self) {
        self.hidden_from_capture = true;
    }

    /// The pointer has rested on the control: shows `words` at `place`, unless the control was pressed since the
    /// pointer came onto it or the tooltip already shows.
    pub fn rest(&mut self, words: &str, place: Place) -> Result<()> {
        if self.pressed || self.tip.is_some() {
            return Ok(());
        }
        let tip = Tip::new(self.class, place.scale, place.compositor, place.device)?;
        if self.hidden_from_capture {
            // SAFETY: a plain setter on the tooltip's own live, still hidden window. A failure shows no tooltip
            // rather than one a recording would catch.
            unsafe { SetWindowDisplayAffinity(tip.hwnd(), WDA_EXCLUDEFROMCAPTURE) }?;
        }
        tip.show(words, place.anchor, work_area(place.anchor), place.side)?;
        self.tip = Some(tip);
        Ok(())
    }

    /// A press on the control: the tooltip goes, and stays away until the pointer leaves the control.
    pub fn press(&mut self) {
        self.press_at(cursor());
    }

    fn press_at(&mut self, at: Option<POINT>) {
        self.pressed = true;
        self.pressed_at = at;
        self.hide();
    }

    /// The pointer left the control: the tooltip goes, and the next rest may show it again. A leave reported with
    /// the pointer still where it pressed is the menu the press opened taking the pointer (its capture, or the move
    /// Windows makes up when it closes), not the pointer leaving, so the press keeps holding the tooltip off: after
    /// Esc on Scout's More menu the tip came back over the button (desktop check, 2026-11-24).
    pub fn leave(&mut self) {
        self.leave_at(cursor());
    }

    fn leave_at(&mut self, now: Option<POINT>) {
        self.pressed = still_pressed(self.pressed, self.pressed_at, now);
        self.hide();
    }

    /// The pointer moved in the control's window (or Windows says it did), `over` the control or not. Every move off
    /// the control is a leave, whatever the owner last saw, so a press a held leave kept (`leave`) goes once the
    /// pointer has really gone: owners that called `leave` only when their own "over" flag cleared never forgot it,
    /// since the window's leave had already cleared the flag, and More's tip stayed off after its menu closed until
    /// the pointer left the whole panel (OutlierStash, 2026-11-24 to 2026-11-26).
    pub fn moved(&mut self, over: bool) {
        self.moved_at(over, cursor);
    }

    /// `moved`, reading the pointer only when the move is a leave with something to forget.
    fn moved_at(&mut self, over: bool, now: impl FnOnce() -> Option<POINT>) {
        if !over && (self.pressed || self.tip.is_some()) {
            self.leave_at(now());
        }
    }

    /// The control went away or moved (its window hid, a card left): the tooltip goes.
    pub fn hide(&mut self) {
        self.tip = None;
    }

    /// The window holding the control hid (a panel or popup closed): the tooltip goes and any press is forgotten, so
    /// a rest on its next showing shows it. `leave` would keep a press whose pointer never moved, and Stash's More
    /// stayed without its tooltip after the panel closed from its menu (desktop check, 2026-11-24).
    pub fn reset(&mut self) {
        self.pressed = false;
        self.pressed_at = None;
        self.hide();
    }

    pub fn is_shown(&self) -> bool {
        self.tip.is_some()
    }

    /// The tooltip's window while it shows, for an owner that sets more on it (Glimpse keeps it out of captures).
    pub fn hwnd(&self) -> Option<HWND> {
        self.tip.as_ref().map(Tip::hwnd)
    }
}

/// A `flash`'s fades, from the motion tiers (`docs/design.md`, rule 5): it comes in answer to the user (the user
/// tier's open), leaves on its own (the system tier's out), and goes with a closing card (the user tier's close).
pub const FLASH_FADE_IN: Duration = Duration::from_millis(crate::motion::USER_OPEN_MS as u64);
pub const FLASH_FADE_OUT: Duration = Duration::from_millis(crate::motion::SYSTEM_OUT_MS as u64);
pub const FLASH_FADE_EARLY: Duration = Duration::from_millis(crate::motion::USER_CLOSE_MS as u64);

/// How long past a fade's end its owner keeps the window: the fade starts on the compositor's next commit, after
/// the call that asks for it, and the owner wakes for the drop on its own loop, so a drop right at the computed end
/// cut the last part of the fade (measured on a desktop PC, 2026-11-16: the words still at a third of their contrast when
/// the window went). Six frames at 60 Hz; the window is invisible by then, so the slack costs nothing on screen.
const DROP_SLACK: Duration = Duration::from_millis(100);

/// `TimeSpan` counts 100 ns ticks.
fn time_span(d: Duration) -> TimeSpan {
    TimeSpan {
        Duration: (d.as_nanos() / 100) as i64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_press_holds_the_tooltip_off_through_a_leave_until_the_pointer_moves() {
        let at = Some(POINT { x: 10, y: 20 });
        assert!(still_pressed(true, at, at));
        assert!(!still_pressed(true, at, Some(POINT { x: 11, y: 20 })));
        assert!(!still_pressed(true, None, None));
        assert!(!still_pressed(false, at, at));
    }

    #[test]
    fn a_press_a_held_leave_kept_goes_once_the_pointer_moves_off_the_control() {
        let (on, elsewhere) = (Some(POINT { x: 10, y: 20 }), Some(POINT { x: 200, y: 20 }));
        let mut hover = Hover::new(windows::core::w!("TestTip"));
        hover.press_at(on);
        // The menu the press opened takes the pointer: the window's leave comes with it still at the press point.
        hover.leave_at(on);
        assert!(hover.pressed, "a leave at the press point keeps the press");
        // Moves over the control (the menu's closing move, a jiggle) keep it too.
        hover.moved_at(true, || on);
        assert!(hover.pressed);
        // A move elsewhere in the window (the search field) is the pointer leaving: the next rest back on the
        // control shows the tooltip, even at the press point.
        hover.moved_at(false, || elsewhere);
        assert!(!hover.pressed, "a move off the control forgets the press");
        hover.moved_at(true, || on);
        assert!(!hover.pressed);
    }

    #[test]
    fn a_move_off_the_control_reads_the_pointer_only_with_a_press_to_forget() {
        let mut hover = Hover::new(windows::core::w!("TestTip"));
        hover.moved_at(false, || {
            panic!("nothing to forget: the pointer isn't read")
        });
    }

    #[test]
    fn a_reset_forgets_the_press() {
        let mut hover = Hover::new(windows::core::w!("TestTip"));
        hover.press();
        assert!(hover.pressed);
        hover.reset();
        assert!(!hover.pressed && hover.pressed_at.is_none());
    }
}
