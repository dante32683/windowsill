//! Times WIC's ways of decoding a large photo at display size, without a window: the scaler alone, a whole decode,
//! and the decoder's own reduced-size decode (`IWICBitmapSourceTransform`, JPEG's DCT scaling). Usage:
//! `decode_timing <file> [width]` (default 1520, a fitted card on a 1.5x screen).

use std::time::Instant;
use windows::{
    Win32::{
        Graphics::Imaging::*,
        System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
    },
    core::{HSTRING, Interface, Result},
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: decode_timing <file> [width]");
    let want: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1520);
    // SAFETY: plain COM and WIC calls on objects made here; out-parameters are locals.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let step = Instant::now();
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let lap = |label: &str, at: &mut Instant| {
            println!("first open, {label}: {:.1} ms", at.elapsed().as_secs_f64() * 1e3);
            *at = Instant::now();
        };
        let mut at = step;
        lap("factory", &mut at);
        {
            let d = wic.CreateDecoderFromFilename(
                &HSTRING::from(path.as_str()),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            lap("decoder (codec activation)", &mut at);
            let _ = d.GetContainerFormat()?;
            let count = d.GetFrameCount()?;
            lap(&format!("container and frame count ({count})"), &mut at);
            let f = d.GetFrame(0)?;
            lap("frame", &mut at);
            let _ = f.GetMetadataQueryReader();
            lap("metadata reader", &mut at);
            let mut contexts = [Some(wic.CreateColorContext()?)];
            let mut actual = 0;
            let _ = f.GetColorContexts(&mut contexts, &mut actual);
            lap(&format!("color contexts ({actual})"), &mut at);
            let _ = wic.CreateBitmapFromSource(&f, WICBitmapCacheOnLoad)?;
            lap("whole decode", &mut at);
        }
        let frame = || -> Result<IWICBitmapFrameDecode> {
            let d = wic.CreateDecoderFromFilename(
                &HSTRING::from(path.as_str()),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )?;
            d.GetFrame(0)
        };
        let (mut w, mut h) = (0, 0);
        frame()?.GetSize(&mut w, &mut h)?;
        let wh = ((f64::from(want) * f64::from(h) / f64::from(w)).round() as u32).max(1);
        println!("{path}: {w} x {h}, want {want} x {wh}");
        let time = |label: &str, run: &dyn Fn() -> Result<IWICBitmap>| {
            let started = Instant::now();
            match run() {
                Ok(b) => {
                    let (mut bw, mut bh) = (0, 0);
                    let _ = b.GetSize(&mut bw, &mut bh);
                    println!("{label}: {:.1} ms ({bw} x {bh})", started.elapsed().as_secs_f64() * 1e3)
                }
                Err(e) => println!("{label}: failed {e}"),
            }
        };
        time("scaler (cubic)", &|| {
            let s = wic.CreateBitmapScaler()?;
            s.Initialize(&frame()?, want, wh, WICBitmapInterpolationModeHighQualityCubic)?;
            wic.CreateBitmapFromSource(&s, WICBitmapCacheOnLoad)
        });
        time("scaler (fant)", &|| {
            let s = wic.CreateBitmapScaler()?;
            s.Initialize(&frame()?, want, wh, WICBitmapInterpolationModeFant)?;
            wic.CreateBitmapFromSource(&s, WICBitmapCacheOnLoad)
        });
        time("whole decode", &|| wic.CreateBitmapFromSource(&frame()?, WICBitmapCacheOnLoad));
        for shrink in [2u32, 4, 8] {
            time(&format!("source transform 1/{shrink}"), &|| {
                let f = frame()?;
                let t: IWICBitmapSourceTransform = f.cast()?;
                let (mut tw, mut th) = (w.div_ceil(shrink), h.div_ceil(shrink));
                t.GetClosestSize(&mut tw, &mut th)?;
                let mut format = GUID_WICPixelFormat32bppPBGRA;
                t.GetClosestPixelFormat(&mut format)?;
                let bpp = if format == GUID_WICPixelFormat24bppBGR { 3 } else { 4 };
                let stride = tw * bpp;
                let mut buf = vec![0u8; (stride * th) as usize];
                t.CopyPixels(std::ptr::null(), tw, th, &format, WICBitmapTransformRotate0, stride, &mut buf)?;
                wic.CreateBitmapFromMemory(tw, th, &format, stride, &buf)
            });
        }
    }
    Ok(())
}
