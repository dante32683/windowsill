//! The graphics device a composition app draws its surfaces with, and the choice of what backs it.
//!
//! A hardware Direct3D device loads the GPU vendor's driver into the process. Measured on a desktop PC (RTX 4070
//! SUPER) with `tools/gfx-floor`: creating it takes 118 to 145 ms, and after the device and every surface are
//! released the process still holds about 18 MiB more private memory than before, for as long as it runs. The
//! laptop's Intel driver measured the same shape earlier (37 to 66 ms, about 20 MiB kept). Direct3D's software
//! rasterizer (WARP) takes 3 to 11 ms to create and leaves about 1.5 MiB behind. A popup draws text, fills, and a
//! few small images a handful of times while it is open, and Windows still composes the result on the GPU, so the
//! popup gains nothing from a GPU device of its own. `docs/performance.md` has the table and the cases that
//! should stay on hardware (video, large images, 3D).
//!
//! Apps call [`composition_device`] with [`Renderer::for_popup`] where they used to copy a `graphics_device`
//! helper.
//!
//! [`hardware_used`] tells `sill::recycle` that the driver's residue is in the process, so a supervised resident
//! may restart quietly once it is idle to give it back.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct2D::{
                D2D1_FACTORY_TYPE, D2D1_FACTORY_TYPE_MULTI_THREADED,
                D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1CreateFactory, ID2D1Device, ID2D1Factory1,
            },
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP},
            Direct3D11::{
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_SDK_VERSION,
                D3D11CreateDevice, ID3D11Device,
            },
            Dxgi::IDXGIDevice,
        },
        System::WinRT::Composition::ICompositorInterop,
    },
    core::{Interface, Result},
};

/// Set to `hardware` or `software` to override [`Renderer::for_popup`] for one run, to compare the two in the
/// same build or to work around a machine where one misbehaves.
pub const RENDERER_VARIABLE: &str = "WINDOWSILL_RENDERER";

/// Set once a hardware device has been created in this process; the vendor driver's residue stays from then on.
static HARDWARE_USED: AtomicBool = AtomicBool::new(false);

/// Records a hardware Direct3D device made outside [`d3d_device`] (Glimpse's recorder picks its adapter itself).
pub fn note_hardware_used() {
    HARDWARE_USED.store(true, Ordering::Relaxed);
}

/// Whether this process has created a hardware device, so the vendor driver's residue is in it.
pub fn hardware_used() -> bool {
    HARDWARE_USED.load(Ordering::Relaxed)
}

/// What executes an app's Direct2D drawing. Composition on screen is the system's and uses the GPU either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renderer {
    /// Direct3D's software rasterizer (WARP): no vendor driver in the process. For popups, panels, and cards.
    Software,
    /// The GPU, through the vendor's driver. For video, large images, and anything redrawn every frame.
    Hardware,
}

impl Renderer {
    /// The renderer for a small 2D window: software, unless [`RENDERER_VARIABLE`] says otherwise.
    pub fn for_popup() -> Self {
        Self::named(std::env::var(RENDERER_VARIABLE).ok().as_deref()).unwrap_or(Self::Software)
    }

    fn named(name: Option<&str>) -> Option<Self> {
        match name? {
            "hardware" => Some(Self::Hardware),
            "software" => Some(Self::Software),
            _ => None,
        }
    }
}

/// A Direct3D device able to back Direct2D (BGRA support), plus any `extra` creation flags such as
/// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`.
pub fn d3d_device(renderer: Renderer, extra: D3D11_CREATE_DEVICE_FLAG) -> Result<ID3D11Device> {
    let driver = match renderer {
        Renderer::Software => D3D_DRIVER_TYPE_WARP,
        Renderer::Hardware => D3D_DRIVER_TYPE_HARDWARE,
    };
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: the out-pointer is a live Option, and every other argument is a plain value or absent.
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | extra,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    if renderer == Renderer::Hardware {
        note_hardware_used();
    }
    Ok(device.expect("D3D11CreateDevice fills the device whenever it returns Ok"))
}

/// A single-threaded Direct2D device over `d3d`, for drawing that stays on one thread (a popup's own surfaces).
pub fn d2d_device(d3d: &ID3D11Device) -> Result<ID2D1Device> {
    d2d_device_of(d3d, D2D1_FACTORY_TYPE_SINGLE_THREADED)
}

/// A Direct2D device over `d3d` that other threads may use too. Needed wherever a system component draws with the
/// device: Windows' PDF renderer (`IPdfRendererNative`) draws parts of some pages, such as a printed web page, on its
/// own thread-pool threads, and on a single-threaded device that crashed inside d2d1.dll (2026-11-15).
pub fn d2d_device_multithreaded(d3d: &ID3D11Device) -> Result<ID2D1Device> {
    d2d_device_of(d3d, D2D1_FACTORY_TYPE_MULTI_THREADED)
}

fn d2d_device_of(d3d: &ID3D11Device, factory_type: D2D1_FACTORY_TYPE) -> Result<ID2D1Device> {
    let dxgi: IDXGIDevice = d3d.cast()?;
    // SAFETY: plain factory and device creation over a live DXGI device.
    unsafe {
        let factory: ID2D1Factory1 = D2D1CreateFactory(factory_type, None)?;
        factory.CreateDevice(&dxgi)?.cast()
    }
}

/// The device a compositor's drawing surfaces are created from and drawn with.
pub fn composition_device(
    compositor: &Compositor,
    renderer: Renderer,
) -> Result<CompositionGraphicsDevice> {
    let d2d = d2d_device(&d3d_device(renderer, D3D11_CREATE_DEVICE_FLAG(0))?)?;
    // SAFETY: `d2d` is a live Direct2D device; the compositor keeps its own reference to it.
    unsafe {
        compositor
            .cast::<ICompositorInterop>()?
            .CreateGraphicsDevice(&d2d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::{
        Direct2D::{
            Common::{
                D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                D2D1_PIXEL_FORMAT,
            },
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ,
            D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
            D2D1_MAP_OPTIONS_READ, ID2D1Bitmap1,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    };

    const SIDE: u32 = 16;
    /// Opaque orange as BGRA bytes, the layout of `DXGI_FORMAT_B8G8R8A8_UNORM`.
    const ORANGE_BGRA: [u8; 4] = [0, 128, 255, 255];

    #[test]
    fn the_variable_names_a_renderer() {
        assert_eq!(Renderer::named(Some("hardware")), Some(Renderer::Hardware));
        assert_eq!(Renderer::named(Some("software")), Some(Renderer::Software));
        assert_eq!(Renderer::named(Some("fast")), None);
        assert_eq!(Renderer::named(None), None);
    }

    /// The software device needs no GPU or desktop, so this runs anywhere: draw a fill, read the pixels back.
    #[test]
    fn the_software_device_draws() -> Result<()> {
        let d2d = d2d_device(&d3d_device(
            Renderer::Software,
            D3D11_CREATE_DEVICE_FLAG(0),
        )?)?;
        let bitmap = |options| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            bitmapOptions: options,
            ..Default::default()
        };
        let size = D2D_SIZE_U {
            width: SIDE,
            height: SIDE,
        };
        // SAFETY: every object is created and used on this thread, the draw is bracketed by BeginDraw and EndDraw,
        // and the mapped bytes are read only while the bitmap stays mapped.
        unsafe {
            let context = d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            let target: ID2D1Bitmap1 =
                context.CreateBitmap(size, None, 0, &bitmap(D2D1_BITMAP_OPTIONS_TARGET))?;
            context.SetTarget(&target);
            context.BeginDraw();
            context.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            let orange = context.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 1.0,
                    g: 128.0 / 255.0,
                    b: 0.0,
                    a: 1.0,
                },
                None,
            )?;
            context.FillRectangle(
                &D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: SIDE as f32,
                    bottom: SIDE as f32,
                },
                &orange,
            );
            context.EndDraw(None, None)?;
            let readable: ID2D1Bitmap1 = context.CreateBitmap(
                size,
                None,
                0,
                &bitmap(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW),
            )?;
            readable.CopyFromBitmap(None, &target, None)?;
            let mapped = readable.Map(D2D1_MAP_OPTIONS_READ)?;
            let middle = (SIDE / 2 * mapped.pitch + SIDE / 2 * 4) as usize;
            let pixel = std::slice::from_raw_parts(mapped.bits.add(middle), 4).to_vec();
            readable.Unmap()?;
            assert_eq!(pixel, ORANGE_BGRA);
        }
        Ok(())
    }
}
