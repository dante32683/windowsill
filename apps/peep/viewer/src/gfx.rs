//! The graphics objects every viewer draws with. The host makes one `Gfx` per open preview and hands each
//! content its device context inside `BeginDraw`/`EndDraw`.
//!
//! A preview draws with Direct3D's software renderer unless its content needs the GPU: a hardware device loads
//! the GPU driver into the process (`sill::gfx`, `docs/performance.md`). Video is the one content that does
//! (`Content::needs_hardware`); the host then makes a `Renderer::Hardware` context and moves the card onto it.

pub use sill::gfx::Renderer;
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
                D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                D2D1_ROUNDED_RECT, D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
            },
            Direct3D11::{D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, ID3D11Device, ID3D11Multithread},
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_MEASURING_MODE_NATURAL, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
                IDWriteTextLayout,
            },
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice},
            Imaging::{CLSID_WICImagingFactory, IWICImagingFactory},
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::{HSTRING, Interface, Result, w},
};

#[derive(Clone)]
pub struct Gfx {
    /// What `d3d` runs on. Content that needs the GPU checks it (`media::open`).
    pub renderer: Renderer,
    pub d3d: ID3D11Device,
    pub d2d_factory: ID2D1Factory1,
    pub d2d: ID2D1Device,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

pub fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F { left, top, right, bottom }
}

impl Gfx {
    /// A context on the renderer every popup uses (`Renderer::for_popup`: software unless `WINDOWSILL_RENDERER`
    /// says otherwise). COM must already be initialized on this thread.
    pub fn new() -> Result<Gfx> {
        Gfx::with(Renderer::for_popup())
    }

    /// A context on a new device of `renderer`. COM must already be initialized on this thread.
    pub fn with(renderer: Renderer) -> Result<Gfx> {
        Gfx::on(Gfx::create_d3d(renderer)?, renderer)
    }

    /// A graphics context on an existing Direct3D device of `renderer`, with fresh Direct2D, DirectWrite, and WIC
    /// objects. A host that keeps the device between previews must not keep the Direct2D device too: a
    /// composition graphics device made from a Direct2D device that served an earlier one drew nothing but black.
    pub fn on(d3d: ID3D11Device, renderer: Renderer) -> Result<Gfx> {
        crate::warm_up();
        unsafe {
            let dxgi: IDXGIDevice = d3d.cast()?;
            // Multithreaded: Media Foundation draws on its own threads, and a
            // single-threaded factory crashed d2d1.dll on real PDFs (a printed web page).
            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
            let d2d = d2d_factory.CreateDevice(&dxgi)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            Ok(Gfx { renderer, d3d, d2d_factory, d2d, dwrite, wic })
        }
    }

    /// A new GPU device, made the way `with(Renderer::Hardware)` makes one and then drawn on once offscreen (a
    /// picture scaled with the cubic filter, a rounded fill, a line of text), so the first frame a card draws on it
    /// doesn't also pay the driver's first-use work. For a worker thread with COM initialized: the card's thread keeps
    /// drawing in software meanwhile (`preview_card`'s `spare::start_warming`). Only the Direct3D device is returned;
    /// the Direct2D objects of the warm-up draw go with it (`on` says why a kept device needs fresh ones).
    pub fn warm_hardware_device() -> Result<ID3D11Device> {
        let d3d = Gfx::create_d3d(Renderer::Hardware)?;
        let gfx = Gfx::on(d3d.clone(), Renderer::Hardware)?;
        // A failed warm-up draw costs only the first frame's speed; the device is still good.
        let _ = gfx.warm_draw();
        Ok(d3d)
    }

    /// One offscreen frame of what a card draws, into a small target bitmap.
    fn warm_draw(&self) -> Result<()> {
        const TARGET_SIDE: u32 = 256;
        const SOURCE_SIDE: u32 = 64;
        const BGRA_BYTES: u32 = 4;
        let properties = |options| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: crate::style::DIPS_PER_INCH,
            dpiY: crate::style::DIPS_PER_INCH,
            bitmapOptions: options,
            ..Default::default()
        };
        // SAFETY: drawing calls on objects made here, inside one BeginDraw/EndDraw; `pixels` outlives its upload.
        unsafe {
            let dc = self.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let side = |s| D2D_SIZE_U { width: s, height: s };
            let target = dc.CreateBitmap(side(TARGET_SIDE), None, 0, &properties(D2D1_BITMAP_OPTIONS_TARGET))?;
            let pixels = vec![0x80u8; (SOURCE_SIDE * SOURCE_SIDE * BGRA_BYTES) as usize];
            let source = dc.CreateBitmap(
                side(SOURCE_SIDE),
                Some(pixels.as_ptr().cast()),
                SOURCE_SIDE * BGRA_BYTES,
                &properties(D2D1_BITMAP_OPTIONS_NONE),
            )?;
            dc.SetTarget(&target);
            let grey = D2D1_COLOR_F { r: 0.5, g: 0.5, b: 0.5, a: 1.0 };
            let fill = brush(&dc, grey)?;
            let format = self.format(crate::style::UI_FONT, crate::style::BODY_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
            let whole = rect(0.0, 0.0, TARGET_SIDE as f32, TARGET_SIDE as f32);
            dc.BeginDraw();
            dc.Clear(Some(&D2D1_COLOR_F::default()));
            dc.DrawBitmap(&source, Some(&whole), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: whole, radiusX: 8.0, radiusY: 8.0 }, &fill);
            text(&dc, "Peep", &format, whole, grey)?;
            dc.EndDraw(None, None)
        }
    }

    fn create_d3d(renderer: Renderer) -> Result<ID3D11Device> {
        // Only the GPU device decodes video (Media Foundation's device manager needs video support).
        let extra = match renderer {
            Renderer::Hardware => D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Renderer::Software => D3D11_CREATE_DEVICE_FLAG(0),
        };
        let d3d = sill::gfx::d3d_device(renderer, extra)?;
        // Media Foundation decodes video on its own threads with this device.
        if let Ok(mt) = d3d.cast::<ID3D11Multithread>() {
            // The BOOL is the previous protection state, not a success status.
            // SAFETY: a plain setter on the live device this thread just created.
            let _ = unsafe { mt.SetMultithreadProtected(true) };
        }
        Ok(d3d)
    }

    pub fn format(&self, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        unsafe {
            self.dwrite.CreateTextFormat(
                &HSTRING::from(family),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
        }
    }

    pub fn layout(&self, text: &str, format: &IDWriteTextFormat, max_w: f32, max_h: f32) -> Result<IDWriteTextLayout> {
        unsafe { self.dwrite.CreateTextLayout(&wide(text), format, max_w, max_h) }
    }
}

pub fn brush(dc: &ID2D1DeviceContext, color: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
    unsafe { dc.CreateSolidColorBrush(&color, None) }
}

/// Device pixels per DIP on `dc`: the DPI the host set on its drawing session over 96. Windows keeps one DPI for
/// both axes, so the vertical one is read and dropped.
pub fn scale(dc: &ID2D1DeviceContext) -> f32 {
    let (mut dpi_x, mut dpi_y) = (crate::style::DIPS_PER_INCH, crate::style::DIPS_PER_INCH);
    // SAFETY: a plain query on the open drawing session's context.
    unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
    dpi_x / crate::style::DIPS_PER_INCH
}

/// `area` (DIPs) with its edges on whole device pixels of `dc` (`sill::shape::snap_rect`). A control that takes a
/// focus ring fills this rect and passes it to `focus_ring`, so the fill is crisp and the gap even.
pub fn snapped(dc: &ID2D1DeviceContext, area: D2D_RECT_F) -> D2D_RECT_F {
    let [left, top, right, bottom] = sill::shape::snap_rect([area.left, area.top, area.right, area.bottom], scale(dc));
    rect(left, top, right, bottom)
}

/// Draws the keyboard focus ring, in the accent, of a control filling `control` (DIPs) with corner `radius`:
/// `sill::shape::focus_ring` places it (outside the control, or inside a row that touches its neighbors) and snaps
/// it to the device pixels of the DPI `dc` draws at. Every keyboard focus ring in the viewer and the card goes
/// through here.
pub fn focus_ring(dc: &ID2D1DeviceContext, control: D2D_RECT_F, radius: f32, place: sill::shape::RingPlace) -> Result<()> {
    let ring = sill::shape::focus_ring([control.left, control.top, control.right, control.bottom], radius, place, scale(dc));
    let rounded = D2D1_ROUNDED_RECT {
        rect: rect(ring.left, ring.top, ring.right, ring.bottom),
        radiusX: ring.radius,
        radiusY: ring.radius,
    };
    // SAFETY: a plain stroke on the open drawing session's context.
    unsafe { dc.DrawRoundedRectangle(&rounded, &brush(dc, crate::style::accent())?, ring.width, None) };
    Ok(())
}

/// Draws one run of text clipped to `area`.
pub fn text(
    dc: &ID2D1DeviceContext,
    text: &str,
    format: &IDWriteTextFormat,
    area: D2D_RECT_F,
    color: D2D1_COLOR_F,
) -> Result<()> {
    let b = brush(dc, color)?;
    unsafe { dc.DrawText(&wide(text), format, &area, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL) };
    Ok(())
}

/// The viewer's KB/MB/GB/TB labels use binary 1,024-byte steps.
const BYTES_PER_UNIT: u64 = 1024;
// Existing compact-label policy drops tenths when the quantity reaches three digits.
const WHOLE_UNIT_THRESHOLD: f64 = 100.0;

/// Human-readable byte count: "912 bytes", "48.2 KB", "3.1 MB".
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < BYTES_PER_UNIT {
        return format!("{n} bytes");
    }
    let mut v = n as f64 / BYTES_PER_UNIT as f64;
    let mut unit = 0;
    while v >= BYTES_PER_UNIT as f64 && unit < UNITS.len() - 1 {
        v /= BYTES_PER_UNIT as f64;
        unit += 1;
    }
    if v >= WHOLE_UNIT_THRESHOLD { format!("{v:.0} {}", UNITS[unit]) } else { format!("{v:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_counts_read_naturally() {
        assert_eq!(bytes(912), "912 bytes");
        assert_eq!(bytes(49_357), "48.2 KB");
        assert_eq!(bytes(3_250_000), "3.1 MB");
        assert_eq!(bytes(250 * 1024 * 1024), "250 MB");
    }
}
