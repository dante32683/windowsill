//! Measures what the graphics stack costs one process, stage by stage: private commit, heap, time, and the DLLs
//! each stage loads. It opens no window. `docs/performance.md` explains the numbers it produced.
//!
//! ```text
//! gfx-floor hardware|hardware-trim|warp|software [cycles]
//! ```
//!
//! - `hardware`: the Direct3D device every app creates today (the GPU vendor's driver loads into the process).
//! - `hardware-trim`: the same, but before release it calls `ClearState` and `Flush` on the immediate context and
//!   `IDXGIDevice3::Trim`, Microsoft's advice for an app going idle, to see whether that returns the driver's residue.
//! - `warp`: Direct3D's software rasterizer, WARP (no vendor driver).
//! - `software`: Direct2D drawing into a WIC bitmap, with no Direct3D device at all.
//!
//! Each cycle creates the device, draws a panel-sized surface of text, and releases everything, the way an app
//! opens and then goes idle; the "released" rows are the floor the app keeps.

use std::time::Instant;

use sill::gfx::Renderer;

use windows::{
    Foundation::Size,
    Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat},
    System::DispatcherQueueController,
    UI::Composition::{CompositionDrawingSurface, CompositionGraphicsDevice, Compositor},
    Win32::{
        Foundation::{HMODULE, POINT},
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
                D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1CreateFactory,
                ID2D1DeviceContext, ID2D1Factory1, ID2D1RenderTarget,
            },
            Direct3D11::{D3D11_CREATE_DEVICE_FLAG, ID3D11Device},
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_MEASURING_MODE_NATURAL, DWriteCreateFactory,
                IDWriteFactory, IDWriteTextFormat,
            },
            Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, IDXGIDevice3},
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapCacheOnLoad,
            },
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            Ole::OleInitialize,
            ProcessStatus::{
                EnumProcessModules, GetModuleBaseNameW, GetModuleInformation, MODULEINFO,
            },
            Threading::GetCurrentProcess,
            WinRT::{
                Composition::{ICompositionDrawingSurfaceInterop, ICompositorInterop},
                CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
                DispatcherQueueOptions,
            },
        },
        UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW},
    },
    core::{Interface, Result, w},
};

/// A surface the size of Stash's panel at 150% scale; what a typical popup draws.
const SURFACE_WIDTH: u32 = 630;
const SURFACE_HEIGHT: u32 = 900;
/// Rows of text drawn per frame, about one panel's worth.
const TEXT_ROWS: u32 = 30;
const ROW_HEIGHT: f32 = 28.0;
/// Releases finish on the compositor's own schedule; pump this long before reading memory so each row is settled.
const SETTLE_MS: u128 = 300;
const DEFAULT_CYCLES: u32 = 3;
const D2D_ALPHA_PREMULTIPLIED: i32 = 1;

fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "hardware".into());
    let cycles = std::env::args()
        .nth(2)
        .and_then(|n| n.parse().ok())
        .unwrap_or(DEFAULT_CYCLES);
    let mut stages = Stages::new();
    stages.row("process start");

    unsafe { OleInitialize(None)? };
    let _queue = dispatcher_queue()?;
    stages.row("OLE and dispatcher queue");

    let text = text_format()?;
    stages.row("DirectWrite factory and format");

    match mode.as_str() {
        "software" => {
            for cycle in 1..=cycles {
                software_cycle(&text, &mut stages, cycle)?;
            }
        }
        "hardware" | "hardware-trim" | "warp" => {
            let renderer = if mode == "warp" {
                Renderer::Software
            } else {
                Renderer::Hardware
            };
            let trim = mode == "hardware-trim";
            let compositor = Compositor::new()?;
            stages.row("compositor");
            for cycle in 1..=cycles {
                device_cycle(&compositor, renderer, trim, &text, &mut stages, cycle)?;
            }
            compositor.Close()?;
            drop(compositor);
            stages.row("compositor closed");
        }
        other => {
            eprintln!("unknown mode {other}; use hardware, hardware-trim, warp, or software");
            std::process::exit(2);
        }
    }
    Ok(())
}

/// One open-then-idle cycle on a Direct3D device: create, draw a composition surface, release. With `trim`, the
/// surface and composition device close first, then the device is cleared, flushed, and trimmed before release.
fn device_cycle(
    compositor: &Compositor,
    renderer: Renderer,
    trim: bool,
    text: &Text,
    stages: &mut Stages,
    cycle: u32,
) -> Result<()> {
    let d3d = sill::gfx::d3d_device(renderer, D3D11_CREATE_DEVICE_FLAG(0))?;
    stages.row(&format!("{cycle}: Direct3D device"));
    let d2d = sill::gfx::d2d_device(&d3d)?;
    stages.row(&format!("{cycle}: Direct2D device"));
    let device: CompositionGraphicsDevice = unsafe {
        compositor
            .cast::<ICompositorInterop>()?
            .CreateGraphicsDevice(&d2d)?
    };
    let surface = device.CreateDrawingSurface(
        Size {
            Width: SURFACE_WIDTH as f32,
            Height: SURFACE_HEIGHT as f32,
        },
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        DirectXAlphaMode::Premultiplied,
    )?;
    draw_surface(&surface, text)?;
    stages.row(&format!("{cycle}: surface drawn"));
    draw_surface(&surface, text)?;
    stages.row(&format!("{cycle}: surface redrawn (warm frame)"));
    surface.Close()?;
    device.Close()?;
    drop((surface, device, d2d));
    if trim {
        trim_device(&d3d)?;
        stages.row(&format!("{cycle}: cleared, flushed, trimmed"));
    }
    drop(d3d);
    stages.row(&format!("{cycle}: released"));
    sill::memory::release_free_heap();
    stages.row(&format!("{cycle}: released, heaps trimmed"));
    Ok(())
}

/// Microsoft's idle sequence for a live device: unbind everything (`ClearState`), submit pending work (`Flush`), then
/// `IDXGIDevice3::Trim`, which discards the driver's internal buffers for the app (Microsoft Learn,
/// `IDXGIDevice3::Trim`, Remarks).
fn trim_device(d3d: &ID3D11Device) -> Result<()> {
    // SAFETY: plain calls on a live device and its immediate context, on the thread that created them.
    unsafe {
        let context = d3d.GetImmediateContext()?;
        context.ClearState();
        context.Flush();
        d3d.cast::<IDXGIDevice3>()?.Trim();
    }
    Ok(())
}

/// One cycle with no Direct3D: Direct2D's software rasterizer drawing into a WIC bitmap.
fn software_cycle(text: &Text, stages: &mut Stages, cycle: u32) -> Result<()> {
    unsafe {
        let wic: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let bitmap = wic.CreateBitmap(
            SURFACE_WIDTH,
            SURFACE_HEIGHT,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        )?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: windows::Win32::Graphics::Direct2D::Common::D2D1_ALPHA_MODE(
                    D2D_ALPHA_PREMULTIPLIED,
                ),
            },
            ..Default::default()
        };
        let target = factory.CreateWicBitmapRenderTarget(&bitmap, &properties)?;
        stages.row(&format!("{cycle}: software render target"));
        draw(&target, text)?;
        stages.row(&format!("{cycle}: bitmap drawn"));
        draw(&target, text)?;
        stages.row(&format!("{cycle}: bitmap redrawn (warm frame)"));
        drop((target, factory, bitmap, wic));
    }
    stages.row(&format!("{cycle}: released"));
    sill::memory::release_free_heap();
    stages.row(&format!("{cycle}: released, heaps trimmed"));
    Ok(())
}

fn dispatcher_queue() -> Result<DispatcherQueueController> {
    let options = DispatcherQueueOptions {
        dwSize: size_of::<DispatcherQueueOptions>() as u32,
        threadType: DQTYPE_THREAD_CURRENT,
        apartmentType: DQTAT_COM_NONE,
    };
    // SAFETY: `options` is fully initialized with its own size, as the call requires.
    unsafe { CreateDispatcherQueueController(options) }
}

struct Text {
    format: IDWriteTextFormat,
}

fn text_format() -> Result<Text> {
    // SAFETY: plain DirectWrite factory and format creation with static strings.
    unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let format = factory.CreateTextFormat(
            w!("Segoe UI Variable Text"),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            14.0,
            w!("en-us"),
        )?;
        Ok(Text { format })
    }
}

fn draw_surface(surface: &CompositionDrawingSurface, text: &Text) -> Result<()> {
    let interop: ICompositionDrawingSurfaceInterop = surface.cast()?;
    let mut offset = POINT::default();
    // SAFETY: BeginDraw and EndDraw are paired, and the context is used only between them.
    unsafe {
        let context: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
        let drawn = draw(&context, text);
        interop.EndDraw()?;
        drawn
    }
}

/// A frame like a popup's: a clear, a rounded panel, and rows of text.
fn draw(target: &impl Interface, text: &Text) -> Result<()> {
    let target: ID2D1RenderTarget = target.cast()?;
    let white = D2D1_COLOR_F {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    let line: Vec<u16> = "The quick brown fox jumps over the lazy dog 0123456789"
        .encode_utf16()
        .collect();
    // SAFETY: the target is live and inside a BeginDraw (the surface's, or the one opened here for a bitmap).
    unsafe {
        let owns_draw = target.cast::<ID2D1DeviceContext>().is_err();
        if owns_draw {
            target.BeginDraw();
        }
        target.Clear(Some(&D2D1_COLOR_F {
            r: 0.1,
            g: 0.1,
            b: 0.12,
            a: 0.75,
        }));
        let brush = target.CreateSolidColorBrush(&white, None)?;
        for row in 0..TEXT_ROWS {
            let top = row as f32 * ROW_HEIGHT;
            let rect = D2D_RECT_F {
                left: 12.0,
                top,
                right: SURFACE_WIDTH as f32 - 12.0,
                bottom: top + ROW_HEIGHT,
            };
            target.DrawText(
                &line,
                &text.format,
                &rect,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        if owns_draw {
            target.EndDraw(None, None)?;
        }
    }
    Ok(())
}

/// Prints one row per stage: time since the last row, private commit and its change, heap commit, working set,
/// and the DLLs that loaded during the stage.
struct Stages {
    last: Instant,
    last_private: u64,
    modules: Vec<String>,
}

impl Stages {
    fn new() -> Self {
        println!(
            "{:<38} {:>8} {:>10} {:>9} {:>9} {:>9}  new DLLs (image KiB)",
            "stage", "ms", "private", "change", "heap", "resident"
        );
        Self {
            last: Instant::now(),
            last_private: 0,
            modules: Vec::new(),
        }
    }

    fn row(&mut self, name: &str) {
        let elapsed = self.last.elapsed();
        settle();
        let usage = sill::memory::usage().expect("this process's counters are readable");
        let heap = sill::memory::heap_usage();
        let loaded = modules();
        let new: Vec<String> = loaded
            .iter()
            .filter(|(module, _)| !self.modules.contains(module))
            .map(|(module, bytes)| format!("{module} ({})", bytes / 1024))
            .collect();
        let unloaded: Vec<String> = self
            .modules
            .iter()
            .filter(|module| !loaded.iter().any(|(name, _)| name == *module))
            .map(|m| format!("-{m}"))
            .collect();
        let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
        let change = if self.last_private == 0 {
            0.0
        } else {
            mib(usage.private_bytes) - mib(self.last_private)
        };
        println!(
            "{name:<38} {:>8.1} {:>10.2} {:>+9.2} {:>9.2} {:>9.2}  {}",
            elapsed.as_secs_f64() * 1000.0,
            mib(usage.private_bytes),
            change,
            mib(heap.committed_bytes),
            mib(usage.working_set_bytes),
            if name == "process start" {
                format!("{} at start", loaded.len())
            } else {
                [new, unloaded].concat().join(", ")
            },
        );
        self.modules = loaded.into_iter().map(|(module, _)| module).collect();
        self.last_private = usage.private_bytes;
        self.last = Instant::now();
    }
}

/// Runs the message loop for `SETTLE_MS` so queued releases and compositor work finish.
fn settle() {
    let start = Instant::now();
    let mut message = MSG::default();
    while start.elapsed().as_millis() < SETTLE_MS {
        // SAFETY: an ordinary message pump on this thread.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Loaded modules as (file name, image size in bytes).
fn modules() -> Vec<(String, u64)> {
    const MAX_MODULES: usize = 512;
    let mut handles = [HMODULE::default(); MAX_MODULES];
    let mut needed = 0u32;
    let process = unsafe { GetCurrentProcess() };
    // SAFETY: `handles` is a live buffer whose byte size is passed; `needed` receives the bytes written.
    if unsafe {
        EnumProcessModules(
            process,
            handles.as_mut_ptr(),
            size_of_val(&handles) as u32,
            &mut needed,
        )
    }
    .is_err()
    {
        return Vec::new();
    }
    let count = (needed as usize / size_of::<HMODULE>()).min(MAX_MODULES);
    handles[..count]
        .iter()
        .map(|module| {
            let mut name = [0u16; 260];
            // SAFETY: `module` came from EnumProcessModules; the buffers are live and sized as passed.
            let length = unsafe { GetModuleBaseNameW(process, Some(*module), &mut name) } as usize;
            let mut info = MODULEINFO::default();
            let _ = unsafe {
                GetModuleInformation(process, *module, &mut info, size_of::<MODULEINFO>() as u32)
            };
            (
                String::from_utf16_lossy(&name[..length]).to_lowercase(),
                u64::from(info.SizeOfImage),
            )
        })
        .collect()
}
