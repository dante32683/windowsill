//! Stash composition helpers for the history panel and preview.
use sill::palette::Rgba;
use windows::{
    UI::{
        Color,
        Composition::{CompositionBrush, CompositionGraphicsDevice, Compositor, ContainerVisual, SpriteVisual},
    },
    Win32::Foundation::HWND,
    core::{Interface, Result},
};
use windows_numerics::Vector2;
/// The panel draws text, fills, and thumbnails, so it uses the software renderer: no GPU driver in the process
/// (`docs/performance.md`).
pub(crate) fn graphics_device(compositor: &Compositor) -> Result<CompositionGraphicsDevice> {
    sill::gfx::composition_device(compositor, sill::gfx::Renderer::for_popup())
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
    s.SetSize(Vector2 { X: w as f32, Y: h as f32 })?;
    root.Children()?.InsertAtTop(&s)?;
    Ok(s)
}

pub(crate) fn solid(compositor: &Compositor, c: Rgba) -> Result<CompositionBrush> {
    compositor.CreateColorBrushWithColor(Color { A: (c.a * f64::from(u8::MAX)).round() as u8, R: c.r, G: c.g, B: c.b })?.cast()
}

/// The panel has no frame from Windows: its corners and shadow are its own visuals (`sill::shadow::Body`, built in
/// `Panel::set_scale`), so its hide fades them with everything else. DWM's corners and shadow of a captioned window
/// stayed at full strength while the contents faded, an empty frame through the whole fade (seen 2026-11-16), as
/// `sill::tip`'s did. Only the host backdrop is Windows': the glass samples it, inside the rounded body.
pub(crate) fn configure_popup(hwnd: HWND) {
    sill::backdrop::enable_host_backdrop(hwnd);
}
