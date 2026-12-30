//! Composition surfaces copied from Glimpse and Stash.
use banners::themes::{AccentPalette, Rgba};
use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionGraphicsDevice, CompositionStretch, Compositor,
            ContainerVisual, SpriteVisual,
        },
        ViewManagement::{UIColorType, UISettings},
    },
    Win32::{
        Foundation::{HWND, POINT},
        Graphics::{
            Direct2D::{Common::D2D1_COLOR_F, ID2D1DeviceContext},
            Dwm::{
                DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                DwmSetWindowAttribute,
            },
        },
        System::WinRT::Composition::ICompositionDrawingSurfaceInterop,
    },
    core::{Interface, Result},
};
use windows_numerics::Vector2;

/// Keep UISettings alive for its background ColorValuesChanged subscription.
pub struct AccentSource {
    ui: UISettings,
    token: i64,
}
impl AccentSource {
    pub fn new(hwnd: HWND) -> Result<Self> {
        let ui = UISettings::new()?;
        let target = hwnd.0 as isize;
        let token =
            ui.ColorValuesChanged(&windows::Foundation::TypedEventHandler::new(move |_, _| {
                unsafe {
                    // Fails only at shutdown or with a full queue; WM_SETTINGCHANGE also
                    // reloads the theme when the accent changes.
                    let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                        Some(HWND(target as *mut _)),
                        windows::Win32::UI::WindowsAndMessaging::WM_DWMCOLORIZATIONCOLORCHANGED,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
                Ok(())
            }))?;
        Ok(Self { ui, token })
    }
}
impl Drop for AccentSource {
    fn drop(&mut self) {
        // Drop has no caller to report to; the subscription dies with the process.
        let _ = self.ui.RemoveColorValuesChanged(self.token);
    }
}

pub(crate) fn accents() -> Result<AccentPalette> {
    // Existing port's light/dark heuristic: midpoint of an 8-bit background channel.
    const DARK_BACKGROUND_CHANNEL_LIMIT: u8 = 128;
    let ui = UISettings::new()?;
    let ladder = sill::palette::read_accent_ladder()?;
    Ok(AccentPalette {
        dark3: opaque(ladder.dark3),
        dark2: opaque(ladder.dark2),
        dark1: opaque(ladder.dark1),
        accent: opaque(ladder.accent),
        light1: opaque(ladder.light1),
        light2: opaque(ladder.light2),
        light3: opaque(ladder.light3),
        is_dark_mode: ui.GetColorValue(UIColorType::Background)?.R < DARK_BACKGROUND_CHANNEL_LIMIT,
    })
}

fn opaque(c: sill::palette::Rgba) -> Rgba {
    Rgba::new(c.r, c.g, c.b, 255)
}

/// The device banners are painted with: the software renderer, so no GPU driver loads into a process that stays
/// resident all day (`sill::gfx`, `docs/performance.md`).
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
        dc.SetDpi(
            banners::placement::LOGICAL_DPI as f32,
            banners::placement::LOGICAL_DPI as f32,
        );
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
            A: c.a,
            R: c.r,
            G: c.g,
            B: c.b,
        })?
        .cast()
}

pub(crate) fn configure_popup(hwnd: HWND) -> Result<()> {
    unsafe {
        let corner = DWMWCP_ROUND;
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
