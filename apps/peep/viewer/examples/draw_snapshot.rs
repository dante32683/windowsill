//! Draws a preview offscreen, the way a card draws it, and saves the frame as a PNG, so a viewer can be
//! checked by eye without opening a window on a screen someone is using.
//! Usage: `draw_snapshot <file> <out.png> [scale] [width] [height]`. It opens the file, lets it draw for about two seconds
//! so pages and thumbnails arrive, then saves the last frame at `scale` (default 1.5, a laptop's). Without a width
//! and height the preview gets the size it asks for in a 1200 x 760 DIP room. `DRAW_SNAPSHOT_HOVER=<x>,<y>` puts the
//! pointer at that point in DIPs before drawing, to show hover states.

use peep_viewer::{Gfx, Size};
use std::time::Duration;
use windows::Win32::{
    Graphics::{
        Direct2D::{
            Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
            D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
            D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_MAP_OPTIONS_READ,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
};

/// The room a card gets on a 1920 x 1200 DIP-ish screen, as `draw_timing` uses.
const ROOM: Size = Size { w: 1200.0, h: 760.0 };
/// Frames drawn before the snapshot, one 60 Hz frame apart: about two seconds, enough for a PDF's load, first pages, and
/// strip thumbnails, even on a slow debug build.
const FRAMES: usize = 120;
const FRAME: Duration = Duration::from_micros(16_667);

fn main() -> windows::core::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [file, out, rest @ ..] = args.as_slice() else {
        panic!("usage: draw_snapshot <file> <out.png> [scale] [width] [height]");
    };
    let number = |i: usize| rest.get(i).and_then(|s| s.parse::<f32>().ok());
    let scale = number(0).unwrap_or(1.5);
    // SAFETY: this thread's apartment for the life of the program.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let gfx = Gfx::new()?;
    let mut content = peep_viewer::open(&gfx, std::path::Path::new(file));
    let size = match (number(1), number(2)) {
        (Some(w), Some(h)) => Size { w, h },
        _ => content.fit(ROOM, scale),
    };
    // The loop below looks for the loaded content itself, so nothing needs waking.
    content.start_loading(Box::new(|| {}));
    let hover = std::env::var("DRAW_SNAPSHOT_HOVER").ok().and_then(|at| {
        let (x, y) = at.split_once(',')?;
        Some((x.trim().parse::<f32>().ok()?, y.trim().parse::<f32>().ok()?))
    });
    let pixels = D2D_SIZE_U { width: (size.w * scale).round() as u32, height: (size.h * scale).round() as u32 };
    let format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
    let dpi = 96.0 * scale;
    // SAFETY: plain creation calls over the context's live devices.
    let (dc, target, readback) = unsafe {
        let dc = gfx.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let props = |options| D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: format,
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: options,
            ..Default::default()
        };
        let target = dc.CreateBitmap(pixels, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET))?;
        let readback =
            dc.CreateBitmap(pixels, None, 0, &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW))?;
        dc.SetDpi(dpi, dpi);
        (dc, target, readback)
    };
    for _ in 0..FRAMES {
        if hover.is_some() {
            content.hover(hover, size);
        }
        // A slow SVG or a waited-for file fills in, as in a card, at the size the snapshot began with.
        if let Some(loaded) = content.take_loaded(&gfx) {
            content = loaded;
        }
        // SAFETY: BeginDraw and EndDraw bracket the draw on this thread's context.
        unsafe {
            dc.SetTarget(&target);
            dc.BeginDraw();
            content.draw(&gfx, &dc, size)?;
            dc.EndDraw(None, None)?;
        }
        std::thread::sleep(FRAME);
    }
    // SAFETY: copies the finished target into the CPU-readable bitmap, maps it for reading, and unmaps it after.
    let (rows, pitch) = unsafe {
        readback.CopyFromBitmap(None, &target, None)?;
        let mapped = readback.Map(D2D1_MAP_OPTIONS_READ)?;
        let pitch = mapped.pitch as usize;
        let rows = std::slice::from_raw_parts(mapped.bits, pitch * pixels.height as usize).to_vec();
        readback.Unmap()?;
        (rows, pitch)
    };
    // Premultiplied BGRA to straight RGBA; the card's background is opaque, so alpha is almost always 255.
    let mut rgba = Vec::with_capacity((pixels.width * pixels.height * 4) as usize);
    for row in rows.chunks(pitch).take(pixels.height as usize) {
        for px in row[..pixels.width as usize * 4].chunks(4) {
            let a = px[3];
            let straight =
                |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
            rgba.extend_from_slice(&[straight(px[2]), straight(px[1]), straight(px[0]), a]);
        }
    }
    let file = std::fs::File::create(out).expect("create the output PNG");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), pixels.width, pixels.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().and_then(|mut w| w.write_image_data(&rgba)).expect("write the PNG");
    println!("{out}: {} x {} px ({:.0} x {:.0} DIPs at {scale})", pixels.width, pixels.height, size.w, size.h);
    Ok(())
}
