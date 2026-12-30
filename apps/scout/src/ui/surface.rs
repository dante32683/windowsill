//! Composition surfaces for Scout’s glass popup.
use sill::palette::Rgba;
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, CompositionGraphicsDevice, Compositor, ContainerVisual, SpriteVisual,
        },
    },
    Win32::Foundation::HWND,
    core::{Interface, Result},
};
use windows_numerics::Vector2;
/// The popup draws text, fills, and icons, so it uses the software renderer: no GPU driver in the process
/// (`docs/performance.md`).
pub(crate) fn graphics_device(compositor: &Compositor) -> Result<CompositionGraphicsDevice> {
    sill::gfx::composition_device(compositor, sill::gfx::Renderer::for_popup())
}

pub(crate) fn sprite(
    compositor: &Compositor,
    root: &ContainerVisual,
    brush: &CompositionBrush,
    width_px: f32,
    height_px: f32,
) -> Result<SpriteVisual> {
    let s = compositor.CreateSpriteVisual()?;
    s.SetBrush(brush)?;
    s.SetSize(Vector2 {
        X: width_px,
        Y: height_px,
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

/// The popup has no frame from Windows: its corners and shadow are its own visuals (`sill::shadow::Body`, built in
/// `Popup::set_scale`), so its close fades them with everything else. DWM's corners and shadow of a captioned window
/// stayed at full strength while the contents faded, an empty frame through the whole fade (seen 2026-11-16), as
/// `sill::tip`'s did. Only the host backdrop is Windows': the glass samples it, inside the rounded body.
pub(crate) fn configure_popup(hwnd: HWND) {
    sill::backdrop::enable_host_backdrop(hwnd);
}

/// Cloaks or uncloaks the popup: a cloaked window is shown to Windows (it can take the foreground and the keyboard) but
/// DWM doesn't draw it, as the preview card does for its first frame (`preview_card::window::cloak`). A failed cloak
/// leaves the window visible, which costs only a held first frame.
pub(crate) fn cloak(hwnd: HWND, cloaked: bool) {
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    let value = i32::from(cloaked); // DWMWA_CLOAK takes a BOOL
    // SAFETY: the HWND is the popup's own; `value` is a local of the size given.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            (&raw const value).cast(),
            size_of::<i32>() as u32,
        )
    };
}
