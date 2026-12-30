//! The index sheet's thumbnail worker: the one thread of a `SheetThumbs` store asks the shell for each queued file's
//! thumbnail (the picture Explorer's own large icons show, from Windows' thumbnail cache, or the file's icon when it
//! has none) and hands its pixels back to the store (`store.rs`), which owns the queue and decides which requests
//! are still wanted. The thread ends when the store's last clone is dropped.

use super::store::{Pixels, Shared};
use std::{path::Path, sync::Arc};
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::{
            Gdi::{DeleteObject, HPALETTE},
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
                WICBitmapPaletteTypeCustom, WICBitmapUsePremultipliedAlpha,
            },
        },
        System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
        UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK},
    },
    core::{HSTRING, Result},
};

/// Bytes in one premultiplied BGRA pixel.
const BGRA: usize = 4;

/// Starts the worker for `shared`'s queue. A thread that can't start leaves the queue unserved: the sheet keeps its
/// placeholders, and its card stops waiting after `READY_AFTER`.
pub(super) fn spawn(shared: Arc<Shared>) {
    let worker = std::thread::Builder::new().name("peep-sheet-thumbs".into()).spawn(move || {
        // SAFETY: this thread's own apartment, closed after its last COM object is gone.
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        // SAFETY: a plain in-process COM creation on this thread.
        let wic: Option<IWICImagingFactory> =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.ok();
        if let Some(wic) = &wic {
            while let Some(job) = shared.next_job() {
                let pixels = thumbnail(wic, &job.key.path, job.key.pixels).unwrap_or_default();
                shared.finish(job, pixels);
            }
        }
        drop(wic);
        if initialized {
            // SAFETY: balances the CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    });
    drop(worker);
}

/// The shell's thumbnail for `path`, `pixels` square at most.
fn thumbnail(wic: &IWICImagingFactory, path: &Path, pixels: i32) -> Result<Pixels> {
    // SAFETY: COM calls on this thread's objects; the HBITMAP is deleted once WIC has copied it.
    unsafe {
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        let size = SIZE { cx: pixels, cy: pixels };
        let hbitmap = item.GetImage(size, SIIGBF_BIGGERSIZEOK)?;
        let bitmap = wic.CreateBitmapFromHBITMAP(hbitmap, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
        let _ = DeleteObject(hbitmap.into());
        let bitmap = bitmap?;
        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(
            &bitmap,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let (mut width, mut height) = (0, 0);
        converter.GetSize(&mut width, &mut height)?;
        let stride = width as usize * BGRA;
        let mut bgra = vec![0; stride * height as usize];
        converter.CopyPixels(std::ptr::null(), stride as u32, &mut bgra)?;
        Ok(Pixels { width, height, bgra })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs the shell: run with `--ignored` on a Windows desktop.
    #[test]
    #[ignore]
    fn the_shell_gives_a_wallpapers_thumbnail() {
        // SAFETY: test thread's own apartment.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok().unwrap();
        let wic: IWICImagingFactory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.unwrap();
        let path = Path::new(r"C:\Windows\Web\Wallpaper\Windows\img0.jpg");
        let Pixels { width, height, bgra } = thumbnail(&wic, path, 112).unwrap();
        assert!(width > 0 && height > 0 && width.max(height) >= 112, "{width}x{height}");
        assert_eq!(bgra.len(), width as usize * height as usize * BGRA);
    }
}
