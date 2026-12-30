//! The full-size output, away from any window: `decode` reads an image file into a premultiplied BGRA bitmap,
//! and `render` draws a model's marks onto it and returns the crop as a `Shot`. Both run on a worker thread with COM
//! initialized (the preview card's Markup jobs, `crates/preview-card/src/markup_save.rs`).

use super::model::Model;
use super::painter::{Painter, d2d_factory};
use crate::Shot;
use std::path::Path;
use windows::{
    Win32::{
        Foundation::{E_FAIL, E_INVALIDARG, GENERIC_READ},
        Graphics::{
            Direct2D::{
                Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
                D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
                D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, ID2D1DeviceContext,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmap, IWICImagingFactory, WICBitmapCacheOnLoad,
                WICBitmapDitherTypeNone, WICBitmapLockRead, WICBitmapPaletteTypeCustom, WICBitmapTransformOptions,
                WICBitmapTransformRotate90, WICBitmapTransformRotate180, WICBitmapTransformRotate270,
                WICDecodeMetadataCacheOnLoad, WICRect,
            },
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::{Error, HSTRING, Interface, Result},
};
use windows_numerics::Matrix3x2;

/// 96 DPI (`USER_DEFAULT_SCREEN_DPI`) makes one Direct2D unit one image pixel.
const PIXEL_DPI: f32 = windows::Win32::UI::WindowsAndMessaging::USER_DEFAULT_SCREEN_DPI as f32;
/// Bytes in one premultiplied BGRA pixel.
const BYTES_PER_PIXEL: usize = 4;

/// Decodes `path`'s first frame, as stored (no orientation tag applied), into premultiplied BGRA: the pixels the
/// editor window shows and draws on. The calling thread needs COM initialized.
pub fn decode(path: &Path) -> Result<IWICBitmap> {
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder =
            wic.CreateDecoderFromFilename(&HSTRING::from(path.as_os_str()), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)?;
        let frame = decoder.GetFrame(0)?;
        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let decoded = wic.CreateBitmapFromSource(&converter, WICBitmapCacheOnLoad)?;
        let (mut width, mut height) = (0, 0);
        decoded.GetSize(&mut width, &mut height)?;
        if width == 0 || height == 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(decoded)
    }
}

/// Draws `model`'s marks into `source` (premultiplied BGRA, upright, as `decode` makes it) and returns its crop. A
/// model the editor turned (`Model::turns`) turns the source first, into a bitmap of its own. The marks go straight
/// onto the pixels, so a transparent image stays transparent and there is only one full-size copy besides the
/// result (two for a moment while a turn copies the source). The calling thread needs COM initialized.
///
/// A WIC bitmap target is Direct2D's software rasterizer. Its pixels match a GPU's except on antialiased edges, which
/// differ by up to 47/255 (measured against the editor window's GPU output, 2026-11-16; canvas.md, section 8), so
/// a host shows marks with the same renderer it saves them with where the difference could matter.
pub fn render(source: IWICBitmap, model: &Model) -> Result<Shot> {
    let source = turned(source, model.turns())?;
    let crop = model.crop;
    let width = crop.width().round() as u32;
    let height = crop.height().round() as u32;
    crate::shot::pixel_count(width as i32, height as i32)?;
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err(E_INVALIDARG.into());
    }
    unsafe {
        let (mut full_width, mut full_height) = (0, 0);
        source.GetSize(&mut full_width, &mut full_height)?;
        if (full_width as f32, full_height as f32) != (model.full.width(), model.full.height()) {
            return Err(Error::new(E_INVALIDARG, "the image is no longer the size it was when it was opened"));
        }
        draw_on(&source, model, Matrix3x2::identity())?;
        let area =
            WICRect { X: crop.left.round() as i32, Y: crop.top.round() as i32, Width: width as i32, Height: height as i32 };
        let pixels = read_pixels(&source, area)?;
        Shot::new(width as i32, height as i32, pixels)
    }
}

/// `source` turned `turns` quarter turns clockwise, as `Model::turn` turned the marks: WIC's flip-rotator (whose
/// Rotate90 is a clockwise quarter turn) read once into a bitmap of its own. The source is in memory, so the
/// rotator's column-by-column reads cost nothing extra (`IWICBitmapFlipRotator`'s documentation warns of them over
/// a decoder). No turn gives the source back as it is.
fn turned(source: IWICBitmap, turns: u8) -> Result<IWICBitmap> {
    let transform: WICBitmapTransformOptions = match turns % 4 {
        0 => return Ok(source),
        1 => WICBitmapTransformRotate90,
        2 => WICBitmapTransformRotate180,
        _ => WICBitmapTransformRotate270,
    };
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let rotator = wic.CreateBitmapFlipRotator()?;
        rotator.Initialize(&source, transform)?;
        wic.CreateBitmapFromSource(&rotator, WICBitmapCacheOnLoad)
    }
}

/// Draws `model`'s marks into `bitmap` (premultiplied BGRA) under `transform`, on Direct2D's software rasterizer.
/// The calling thread needs COM initialized.
pub(crate) fn draw_on(bitmap: &IWICBitmap, model: &Model, transform: Matrix3x2) -> Result<()> {
    unsafe {
        let factory = d2d_factory()?;
        let painter = Painter::new(factory.clone())?;
        // Its context is a full ID2D1DeviceContext (PushLayer included, which the highlighter needs), as
        // `rendering_a_known_model_draws_the_marks_into_the_crop` checks.
        let target = factory.CreateWicBitmapRenderTarget(
            bitmap,
            &D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: PIXEL_DPI,
                dpiY: PIXEL_DPI,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            },
        )?;
        let dc: ID2D1DeviceContext = target.cast()?;
        // A bitmap with alpha can't take ClearType's per-channel coverage; grayscale keeps text edges right in it.
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        dc.SetTransform(&transform);
        dc.BeginDraw();
        let drawn = painter.draw_marks(&dc, model, None);
        let ended = dc.EndDraw(None, None);
        drawn?;
        ended
        // The target holds the bitmap until it's released (here, as it goes out of scope), and a held bitmap can't
        // be locked.
    }
}

/// `area` of `bitmap` (premultiplied BGRA) as 0xAARRGGBB pixels, row by row.
pub(crate) fn read_pixels(bitmap: &IWICBitmap, area: WICRect) -> Result<Vec<u32>> {
    let (width, height) = (area.Width.max(0) as usize, area.Height.max(0) as usize);
    if width == 0 || height == 0 {
        return Err(E_INVALIDARG.into());
    }
    unsafe {
        let lock = bitmap.Lock(&area, WICBitmapLockRead.0 as u32)?;
        let stride = lock.GetStride()? as usize;
        let (mut size, mut data) = (0u32, std::ptr::null_mut());
        lock.GetDataPointer(&mut size, &mut data)?;
        let row_bytes = width * BYTES_PER_PIXEL;
        if data.is_null() || (size as usize) < stride * (height - 1) + row_bytes {
            return Err(E_FAIL.into());
        }
        let mut pixels = Vec::with_capacity(width * height);
        for row in 0..height {
            // The lock covers `size` bytes from `data`, checked above to hold every row of the area.
            let bytes = std::slice::from_raw_parts(data.add(row * stride), row_bytes);
            pixels.extend(bytes.as_chunks::<BYTES_PER_PIXEL>().0.iter().map(|p| u32::from_le_bytes(*p)));
        }
        Ok(pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::super::layer::{Ask, Layer};
    use super::super::model::{Point, Tool};
    use super::super::tool_row::{Action, Preferences};
    use super::super::view_map::ViewMap;
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    const SIZE: (u32, u32) = (64, 48);
    /// Opaque mid gray, and a fully transparent column at `x < CLEAR_COLUMNS`.
    const GRAY: [u8; 4] = [128, 128, 128, 255];
    const CLEAR_COLUMNS: u32 = 8;

    /// A `SIZE` PNG: gray, with its leftmost columns transparent, written beside the test's other temp files.
    fn sample_png(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("markup-render-{}-{name}.png", std::process::id()));
        let mut rgba = Vec::new();
        for _ in 0..SIZE.1 {
            for x in 0..SIZE.0 {
                rgba.extend_from_slice(if x < CLEAR_COLUMNS { &[0, 0, 0, 0] } else { &GRAY });
            }
        }
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, SIZE.0, SIZE.1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header().unwrap().write_image_data(&rgba).unwrap();
        std::fs::write(&path, encoded).unwrap();
        path
    }

    /// 0xAARRGGBB of a premultiplied pixel, split into (a, r, g, b).
    fn channels(pixel: u32) -> [u32; 4] {
        [pixel >> 24, (pixel >> 16) & 255, (pixel >> 8) & 255, pixel & 255]
    }

    /// Drags `tool` from `from` to `to` on `layer`, as a pointer would.
    fn drag(layer: &mut Layer, painter: &Painter, tool: Tool, from: (f32, f32), to: (f32, f32)) {
        let view = ViewMap::new((0., 0.), 1., 1.);
        let _ = layer.action(Action::Tool(tool));
        let _ = layer.down(Point::new(from.0, from.1), view, painter);
        let _ = layer.move_to(Point::new(to.0, to.1), false);
        let _ = layer.up(Point::new(to.0, to.1), false);
    }

    #[test]
    fn rendering_a_known_model_draws_the_marks_into_the_crop() {
        // S_FALSE when this thread already has COM; either way it's ready.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let path = sample_png("known");
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::new(SIZE.0, SIZE.1, Preferences::default());
        // A black out over the middle, the (yellow) highlighter across the bottom, and a crop that cuts off two
        // columns on the left (still inside the transparent band) and the last row.
        drag(&mut layer, &painter, Tool::Blackout, (20., 10.), (40., 30.));
        drag(&mut layer, &painter, Tool::Highlighter, (10., 40.), (60., 40.));
        drag(&mut layer, &painter, Tool::Crop, (2., 0.), (SIZE.0 as f32, (SIZE.1 - 1) as f32));
        assert_eq!(layer.key(VK_RETURN.0, false, false, &|| None), Ask::Redraw, "Enter applies the pending crop");
        assert_eq!(layer.model().marks.len(), 2);
        let shot = render(decode(&path).unwrap(), layer.model()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((shot.width, shot.height), (SIZE.0 as i32 - 2, SIZE.1 as i32 - 1));
        // Shot coordinates are the image's minus the crop's top left.
        let at = |x: u32, y: u32| channels(shot.pixels[(y as usize) * shot.width as usize + (x - 2) as usize]);
        assert_eq!(at(30, 20), [255, 0, 0, 0], "the black out is opaque black");
        assert_eq!(at(50, 5), [255, 128, 128, 128], "untouched pixels are the image's own");
        assert_eq!(at(3, 5), [0, 0, 0, 0], "a transparent pixel stays transparent");
        // The highlighter is one layer at 35% over gray: yellow (0xffdf00) lifts red and green and drops blue, and
        // the pixel stays opaque. 128 * 0.65 + 255 * 0.35 is about 172; 128 * 0.65 is about 83.
        let [a, r, g, b] = at(50, 40);
        assert_eq!(a, 255);
        assert!(r.abs_diff(172) <= 2 && g > r - 20 && b.abs_diff(83) <= 2, "highlighter pixel {:?}", [a, r, g, b]);
    }

    #[test]
    fn a_turned_model_renders_the_turned_picture_with_its_marks() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let path = sample_png("turned");
        let painter = Painter::new(d2d_factory().unwrap()).unwrap();
        let mut layer = Layer::new(SIZE.0, SIZE.1, Preferences::default());
        // A black out before the turn, at the top right, lands at the bottom right once turned clockwise.
        drag(&mut layer, &painter, Tool::Blackout, (50., 4.), (60., 12.));
        assert_eq!(layer.rotate(true, &painter), Ask::Redraw);
        // One drawn after the turn sits where it was drawn, in the turned picture's pixels.
        drag(&mut layer, &painter, Tool::Blackout, (20., 30.), (30., 40.));
        let shot = render(decode(&path).unwrap(), layer.model()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!((shot.width, shot.height), (SIZE.1 as i32, SIZE.0 as i32), "the turned picture is upright and sideways");
        let at = |x: usize, y: usize| channels(shot.pixels[y * shot.width as usize + x]);
        // The transparent left columns are now the top rows: (x, y) went to (H - y, x).
        assert_eq!(at(20, 3), [0, 0, 0, 0], "the transparent band turned with the picture");
        assert_eq!(at(20, 50), [255, 128, 128, 128]);
        assert_eq!(at(25, 35), [255, 0, 0, 0], "the mark drawn after the turn");
        // (55, 8) turned is (48 - 8, 55) = (40, 55).
        assert_eq!(at(40, 55), [255, 0, 0, 0], "the mark drawn before the turn turned with it");
    }

    #[test]
    fn rendering_refuses_an_image_that_changed_size() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let path = sample_png("resized");
        let source = decode(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(render(source, &Model::new(SIZE.0 + 1, SIZE.1)).is_err());
    }
}
