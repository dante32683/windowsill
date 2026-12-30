//! A text mark's appearance in a PDF: a picture of the letters drawn by the card's own `Painter` (DirectWrite) at
//! `PIXELS_PER_POINT`, so every script, fallback font, and color emoji comes out as on screen with no font embedding
//! (`crates/preview-card/docs/canvas.md`, section 13.3). Runs on the save worker, with COM initialized.

use crate::editor::export::{draw_on, read_pixels};
use crate::editor::painter::{Painter, d2d_factory};
use crate::model::{Mark, Model, Point, Rect, inflate};
use windows::{
    Win32::{
        Foundation::E_INVALIDARG,
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapCacheOnLoad, WICRect,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::Result,
};
use windows_numerics::Matrix3x2;

/// 288 dpi: sharp in print and up to about 300% zoom, and a 300 x 40 pt text box is still under 1 MiB while encoding.
pub(crate) const PIXELS_PER_POINT: f32 = 4.0;
/// Room around the measured letters, in text sizes, for overhangs DirectWrite's layout box leaves out (italics,
/// some emoji and diacritics).
const OVERHANG_PER_SIZE: f32 = 0.15;

/// The text drawn in RGB with a separate alpha channel (straight, not premultiplied), as a PDF image with an
/// `/SMask` takes it, and the model rectangle it covers.
pub(crate) struct Picture {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgb: Vec<u8>,
    pub(crate) alpha: Vec<u8>,
    pub(crate) bounds: Rect,
}

/// Draws `mark` (a text mark) at `PIXELS_PER_POINT` pixels per point, with `points_per_unit` points per model unit.
pub(crate) fn render(mark: &Mark, points_per_unit: f32) -> Result<Picture> {
    let painter = Painter::new(d2d_factory()?)?;
    let bounds = inflate(painter.text_bounds(mark)?, mark.thickness.max(1.0) * OVERHANG_PER_SIZE);
    let per_unit = PIXELS_PER_POINT * points_per_unit;
    let width = (bounds.width() * per_unit).ceil() as u32;
    let height = (bounds.height() * per_unit).ceil() as u32;
    crate::shot::pixel_count(width as i32, height as i32)?;
    if width == 0 || height == 0 {
        return Err(E_INVALIDARG.into());
    }
    let mut moved = mark.clone();
    moved.points = vec![Point::new(mark.points[0].x - bounds.left, mark.points[0].y - bounds.top)];
    let mut model = Model::new(bounds.width().ceil() as u32, bounds.height().ceil() as u32);
    model.marks.push(moved);
    let pixels = unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmap(width, height, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
        draw_on(&bitmap, &model, Matrix3x2::scale(per_unit, per_unit))?;
        read_pixels(&bitmap, WICRect { X: 0, Y: 0, Width: width as i32, Height: height as i32 })?
    };
    let mut rgb = Vec::with_capacity(pixels.len() * 3);
    let mut alpha = Vec::with_capacity(pixels.len());
    for pixel in pixels {
        let [b, g, r, a] = pixel.to_le_bytes();
        let straight = |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
        rgb.extend_from_slice(&[straight(r), straight(g), straight(b)]);
        alpha.push(a);
    }
    Ok(Picture { width, height, rgb, alpha, bounds })
}
