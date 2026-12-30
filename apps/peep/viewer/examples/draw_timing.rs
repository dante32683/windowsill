//! Times a preview's draws offscreen, the way a card draws it, so a slow kind can be measured on a slow machine
//! without a window or a screen recording. Usage: `draw_timing <file> [scale] [frames]`. It opens the file on the
//! renderer popups use, then draws it `frames` times (default 40) about one display frame apart at `scale` (default
//! 1.5, a laptop's), printing each draw's time; a code file's syntax colors arrive on a worker partway through.
//! Each draw's time includes waiting for the device to finish its pixels (an event query), since both renderers
//! return from `EndDraw` before they exist. `WINDOWSILL_RENDERER=hardware` times the GPU instead.
//! `DRAW_TIMING_WHEEL=<notches>` turns the wheel down that many notches before each draw, to time scrolling.

use peep_viewer::{Gfx, Size};
use std::time::{Duration, Instant};
use windows::Win32::{
    Graphics::{
        Direct2D::{
            Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
};

/// One 60 Hz frame.
const FRAME: Duration = Duration::from_micros(16_667);
/// The room a card gets on a 1920 x 1200 DIP-ish screen; the content asks for what it wants inside it.
const ROOM: Size = Size { w: 1200.0, h: 760.0 };

fn main() -> windows::core::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(args.next().expect("usage: draw_timing <file> [scale] [frames]"));
    let scale: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1.5);
    let frames: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(40);
    // SAFETY: this thread's apartment for the life of the program.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let gfx = Gfx::new()?;
    let opened = Instant::now();
    let mut content = peep_viewer::open(&gfx, &path);
    // DRAW_TIMING_BESIDE=<code file>: opens it too, undrawn, so its syntax loader runs beside these draws.
    let _beside = std::env::var_os("DRAW_TIMING_BESIDE").map(|other| peep_viewer::open(&gfx, std::path::Path::new(&other)));
    let size = content.fit(ROOM, scale);
    let wheel: f32 = std::env::var("DRAW_TIMING_WHEEL").ok().and_then(|n| n.parse().ok()).unwrap_or(0.0);
    println!("{}: open {:.1} ms, size {:.0} x {:.0} DIPs", path.display(), opened.elapsed().as_secs_f64() * 1e3, size.w, size.h);
    // SAFETY: plain creation calls over the context's live devices.
    let (dc, target) = unsafe {
        let dc = gfx.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let dpi = 96.0 * scale;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        let pixels = D2D_SIZE_U { width: (size.w * scale) as u32, height: (size.h * scale) as u32 };
        let target = dc.CreateBitmap(pixels, None, 0, &props)?;
        dc.SetDpi(dpi, dpi);
        (dc, target)
    };
    let mut times = Vec::new();
    for frame in 0..frames {
        let started = Instant::now();
        if wheel != 0.0 {
            // A negative turn scrolls down, as a wheel turned toward the user does.
            content.wheel(-wheel, size);
        }
        // SAFETY: BeginDraw and EndDraw bracket the draw on this thread's context.
        unsafe {
            dc.SetTarget(&target);
            dc.BeginDraw();
            content.draw(&gfx, &dc, size)?;
            dc.EndDraw(None, None)?;
            finish(&gfx)?;
        }
        let took = started.elapsed();
        times.push(took.as_secs_f64() * 1e3);
        println!("frame {frame:2} at {:6.1} ms: draw {:6.2} ms", opened.elapsed().as_secs_f64() * 1e3, took.as_secs_f64() * 1e3);
        std::thread::sleep(FRAME.saturating_sub(took));
    }
    times.sort_by(f64::total_cmp);
    println!("median {:.2} ms, worst {:.2} ms", times[times.len() / 2], times[times.len() - 1]);
    if let Some(usage) = sill::memory::usage() {
        println!("memory with the preview drawn: {}", usage.label());
    }
    Ok(())
}

/// Waits until the device has executed everything queued so far.
fn finish(gfx: &Gfx) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Direct3D11::{D3D11_QUERY_DESC, D3D11_QUERY_EVENT};
    // SAFETY: an event query on the context's own device, polled until the device reports it reached.
    unsafe {
        let context = gfx.d3d.GetImmediateContext()?;
        let mut query = None;
        gfx.d3d.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut query))?;
        let query = query.expect("CreateQuery returned no query");
        context.End(&query);
        context.Flush();
        let mut done = 0i32;
        while context.GetData(&query, Some((&raw mut done).cast()), size_of::<i32>() as u32, 0).is_err() || done == 0 {
            std::thread::yield_now();
        }
    }
    Ok(())
}
