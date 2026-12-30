//! The start of a drawing session on one of the card's composition surfaces.
//!
//! `BeginDraw` hands back where the surface sits in its atlas, in pixels, and that offset can change from one draw
//! to the next: a small surface (a folded card's title row, a short audio card) shares an atlas with others. The
//! card used to translate by that offset in DIPs (`offset / scale`), which at any scale but 100% is a fraction of a
//! DIP. Direct2D's text snapping in DIP mode then put glyphs on a different sub-pixel row for each offset while
//! geometry landed exactly, so the name, the facts, and the icon-font buttons wiggled by up to 0.7 px on a redraw
//! that only changed a hover (seen 2026-11-16; measured on a desktop PC: the pin glyph's ink centroid took five
//! positions between 22.03 and 22.76 px across offsets at 125%). In pixel unit mode with the scale in the
//! transform, the offset is a whole number of pixels and every offset draws what offset 0 drew.
//!
//! `SetUnitMode(D2D1_UNIT_MODE_PIXELS)` is like a 96 DPI context, except that Direct2D still reads the DPI for its
//! text antialiasing threshold (learn.microsoft.com, D2D1_UNIT_MODE), so the DPI stays set: the viewers read it with
//! `GetDpi` to decode at the screen's resolution, and the text keeps the look it had at offset 0.

use windows::Win32::{
    Foundation::POINT,
    Graphics::Direct2D::{D2D1_UNIT_MODE_PIXELS, ID2D1DeviceContext},
};
use windows_numerics::Matrix3x2;

/// Windows expresses logical dimensions at 96 DPI.
const LOGICAL_DPI: f32 = 96.0;

/// Readies `dc`, just returned by `BeginDraw` with `offset`, for drawing in DIPs at `scale`, and returns the base
/// transform (DIPs from the surface's top-left corner to its pixels), which every later transform composes onto.
pub(crate) fn begin(dc: &ID2D1DeviceContext, offset: POINT, scale: f32) -> Matrix3x2 {
    let base = Matrix3x2 { M11: scale, M12: 0.0, M21: 0.0, M22: scale, M31: offset.x as f32, M32: offset.y as f32 };
    // SAFETY: state calls on the open drawing session's context.
    unsafe {
        dc.SetDpi(LOGICAL_DPI * scale, LOGICAL_DPI * scale);
        dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
        dc.SetTransform(&base);
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use peep_viewer::{Gfx, rect, style};
    use windows::Win32::{
        Graphics::{
            Direct2D::{
                Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET,
                D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_MAP_OPTIONS_READ,
            },
            DirectWrite::{DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER},
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    };

    /// The target's size in pixels: room for the drawing at the largest offset tried.
    const W: u32 = 120;
    const H: u32 = 60;
    /// Atlas offsets tried: every residue of 5 px, the period of whole DIPs at 125%.
    const OFFSETS: i32 = 10;

    /// Draws the kept pin (an icon-font glyph in the strip's square) at each atlas offset, at 125%, and returns its
    /// pixels as seen from the offset: a session that lands on whole pixels gives the same pixels every time.
    fn pin_at_offsets(scale: f32) -> Vec<Vec<u8>> {
        // SAFETY: COM for this test thread; a second call on the thread only reports it is already initialized.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let gfx = Gfx::new().expect("a Direct2D device");
        let glyphs = gfx.format(style::ICON_FONT, 16.0, DWRITE_FONT_WEIGHT_NORMAL).unwrap();
        let pf = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
        let props = |options| D2D1_BITMAP_PROPERTIES1 { pixelFormat: pf, bitmapOptions: options, ..Default::default() };
        let size = D2D_SIZE_U { width: W, height: H };
        // SAFETY: an offscreen context and bitmaps on the test's own device, drawn and read on this thread.
        unsafe {
            glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).unwrap();
            glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER).unwrap();
            let dc = gfx.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).unwrap();
            let target = dc.CreateBitmap(size, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET)).unwrap();
            let read =
                dc.CreateBitmap(size, None, 0, &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)).unwrap();
            dc.SetTarget(&target);
            (0..OFFSETS)
                .map(|o| {
                    let offset = POINT { x: o * 3 % 7, y: o };
                    dc.BeginDraw();
                    begin(&dc, offset, scale);
                    dc.Clear(Some(&D2D1_COLOR_F::default()));
                    // The kept pin's square on the title row (`actions::place`).
                    peep_viewer::draw_text(&dc, "\u{E718}", &glyphs, rect(14.0, 6.0, 38.0, 30.0), style::TEXT).unwrap();
                    dc.EndDraw(None, None).unwrap();
                    read.CopyFromBitmap(None, &target, None).unwrap();
                    let mapped = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
                    let (w, h) = ((40.0 * scale) as usize, (36.0 * scale) as usize);
                    let mut pixels = Vec::with_capacity(w * h);
                    for y in 0..h {
                        let row = mapped.bits.add((y + offset.y as usize) * mapped.pitch as usize + offset.x as usize * 4);
                        pixels.extend((0..w).map(|x| *row.add(x * 4 + 3)));
                    }
                    read.Unmap().unwrap();
                    pixels
                })
                .collect()
        }
    }

    #[test]
    fn the_title_rows_glyphs_land_on_the_same_pixels_at_every_atlas_offset() {
        for scale in [1.25, 1.5] {
            let shots = pin_at_offsets(scale);
            assert!(shots[0].iter().any(|&a| a > 0), "the pin drew at {scale}");
            for (o, shot) in shots.iter().enumerate() {
                assert!(shot == &shots[0], "offset {o} at {scale} moved the glyph");
            }
        }
    }
}
