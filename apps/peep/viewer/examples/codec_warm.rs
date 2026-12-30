//! Times the first WIC decoder for a file in a fresh process, by how it is made: `stream` (a shared-read stream that
//! WIC sniffs against every codec, as the viewer did), `hinted` (the decoder for the extension's container made
//! first, then given the stream), `filename`, or `warm` (an empty decoder for the container made first, as a
//! warm-up, then the stream), or `thread` (both Store codecs warmed on a worker that ends, as the viewer does, with
//! the memory it costs). Then the same open again, after the process waits. Usage:
//! `codec_warm <file> stream|hinted|filename|warm|thread [wait seconds]`.

use std::time::{Duration, Instant};
use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::Imaging::*,
        Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, STGM_READ, STGM_SHARE_DENY_NONE,
        },
        UI::Shell::SHCreateStreamOnFileEx,
    },
    core::{GUID, HSTRING, Result},
};

fn container(path: &str) -> GUID {
    match path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("webp") => GUID_ContainerFormatWebp,
        Some("png") => GUID_ContainerFormatPng,
        Some("heic" | "heif") => GUID_ContainerFormatHeif,
        _ => GUID_ContainerFormatJpeg,
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: codec_warm <file> stream|hinted|filename|warm [wait seconds]");
    let mode = args.next().unwrap_or_else(|| "stream".to_owned());
    let wait: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(5);
    // SAFETY: plain COM and WIC calls on objects made here.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = || {
            SHCreateStreamOnFileEx(
                &HSTRING::from(path.as_str()),
                (STGM_READ | STGM_SHARE_DENY_NONE).0,
                FILE_ATTRIBUTE_NORMAL.0,
                false,
                None,
            )
        };
        let open = |label: &str| -> Result<()> {
            let at = Instant::now();
            let decoder = match mode.as_str() {
                "filename" => wic.CreateDecoderFromFilename(
                    &HSTRING::from(path.as_str()),
                    None,
                    GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )?,
                "hinted" => {
                    let d = wic.CreateDecoder(&container(&path), std::ptr::null())?;
                    d.Initialize(&stream()?, WICDecodeMetadataCacheOnDemand)?;
                    d
                }
                _ => wic.CreateDecoderFromStream(&stream()?, std::ptr::null(), WICDecodeMetadataCacheOnDemand)?,
            };
            let made = at.elapsed();
            let _ = wic.CreateBitmapFromSource(&decoder.GetFrame(0)?, WICBitmapCacheOnLoad)?;
            println!(
                "{mode} {label}: decoder {:.1} ms, with decode {:.1} ms",
                made.as_secs_f64() * 1e3,
                at.elapsed().as_secs_f64() * 1e3
            );
            Ok(())
        };
        if mode == "thread" {
            let before = sill::memory::usage();
            let at = Instant::now();
            let name = path.clone();
            // As `image::warm_codecs` does: the worker's own apartment, its decoders dropped before it ends.
            std::thread::spawn(move || {
                let _ = CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
                let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
                let _ = wic.CreateDecoder(&container(&name), std::ptr::null());
                let _ = wic.CreateDecoder(&GUID_ContainerFormatHeif, std::ptr::null());
            })
            .join()
            .ok();
            let after = sill::memory::usage();
            println!(
                "warm-up on a worker {:.1} ms; before {}, after {}",
                at.elapsed().as_secs_f64() * 1e3,
                before.map(|u| u.label()).unwrap_or_default(),
                after.map(|u| u.label()).unwrap_or_default()
            );
        }
        if mode == "warm" {
            let at = Instant::now();
            let made = wic.CreateDecoder(&container(&path), std::ptr::null());
            println!("warm-up decoder {:.1} ms ({})", at.elapsed().as_secs_f64() * 1e3, made.is_ok());
        }
        open("first")?;
        std::thread::sleep(Duration::from_secs(wait));
        open(&format!("after {wait} s"))?;
    }
    Ok(())
}
