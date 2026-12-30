//! Local composition surfaces for Flip's batch card and its tooltip.
use sill::palette::Rgba;
use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionGraphicsDevice, CompositionStretch, Compositor,
            ContainerVisual, SpriteVisual,
        },
    },
    Win32::{
        Foundation::{HMODULE, HWND, POINT},
        Graphics::{
            Direct2D::{Common::D2D1_COLOR_F, ID2D1DeviceContext},
            Dwm::{
                DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
                DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
            },
        },
        System::{
            LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositionDrawingSurfaceInterop,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IDC_ARROW, LoadCursorW, RegisterClassW, WNDCLASSW,
            WNDPROC, WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::{Interface, PCWSTR, Result, w},
};
use windows_numerics::Vector2;

// Win32's conventional hidden/minimized window position, before placement.
const OFFSCREEN_ORIGIN: i32 = -32_000;

/// The device the card is painted with: the software renderer, which is ready in a few milliseconds where a GPU
/// device takes over a hundred (`sill::gfx`, `docs/performance.md`).
pub(crate) fn graphics_device(compositor: &Compositor) -> Result<CompositionGraphicsDevice> {
    sill::gfx::composition_device(compositor, sill::gfx::Renderer::for_popup())
}

/// Runs `draw` on a new transparent surface and returns a brush that shows it.
pub(crate) fn painted_brush(
    compositor: &Compositor,
    device: &CompositionGraphicsDevice,
    w: f64,
    h: f64,
    draw: impl FnOnce(&ID2D1DeviceContext) -> Result<()>,
) -> Result<CompositionBrush> {
    let surface = device.CreateDrawingSurface(
        Size {
            Width: w as f32,
            Height: h as f32,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )?;
    unsafe {
        let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
        let mut offset = POINT::default();
        let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
        dc.SetDpi(96.0, 96.0);
        dc.SetTransform(&windows_numerics::Matrix3x2::translation(
            offset.x as f32,
            offset.y as f32,
        ));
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

pub(crate) fn sprite(
    compositor: &Compositor,
    root: &ContainerVisual,
    brush: &CompositionBrush,
    w: f64,
    h: f64,
) -> Result<SpriteVisual> {
    let s = compositor.CreateSpriteVisual()?;
    s.SetBrush(brush)?;
    s.SetSize(Vector2 {
        X: w as f32,
        Y: h as f32,
    })?;
    root.Children()?.InsertAtTop(&s)?;
    Ok(s)
}

pub(crate) fn solid(compositor: &Compositor, c: Rgba) -> Result<CompositionBrush> {
    compositor
        .CreateColorBrushWithColor(Color {
            A: (c.a * f64::from(u8::MAX)).round() as u8,
            R: c.r,
            G: c.g,
            B: c.b,
        })?
        .cast()
}

/// Owns a popup until its fully constructed card or tooltip takes ownership.
/// This local construction guard also covers failures in configure_popup.
pub(crate) struct PendingPopup(pub HWND);
impl PendingPopup {
    pub fn release(mut self) -> HWND {
        std::mem::take(&mut self.0)
    }
}
impl Drop for PendingPopup {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            unsafe {
                // Construction failed; the guard owns this hidden window and
                // Drop cannot report teardown errors to the original caller.
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

/// A hidden, off-screen popup that never takes focus, with the requested DWM corners, shadow, and glass backdrop.
/// Its window procedure should answer `WM_NCCALCSIZE` with 0 to drop the caption the corners need.
pub(crate) fn create_popup(
    class: PCWSTR,
    proc: WNDPROC,
    corner: DWM_WINDOW_CORNER_PREFERENCE,
) -> Result<HWND> {
    unsafe {
        let module: HMODULE = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: module.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            w!("Flip"),
            WS_CAPTION | WS_POPUP,
            OFFSCREEN_ORIGIN,
            OFFSCREEN_ORIGIN,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let pending = PendingPopup(hwnd);
        configure_popup(hwnd, corner)?;
        Ok(pending.release())
    }
}

pub(crate) fn configure_popup(hwnd: HWND, corner: DWM_WINDOW_CORNER_PREFERENCE) -> Result<()> {
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &raw const corner as *const _,
            size_of_val(&corner) as u32,
        )?;
        let none = DWMWA_COLOR_NONE;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &raw const none as *const _,
            size_of_val(&none) as u32,
        )?;
    }
    sill::backdrop::enable_host_backdrop(hwnd);
    Ok(())
}
