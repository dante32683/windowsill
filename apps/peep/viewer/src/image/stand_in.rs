//! The stand-in for a picture whose decode runs long: Windows' cached thumbnail of the file (the one Explorer's
//! large icons show), drawn soft in the picture's place until the sharp decode lands. Only the thumbnail cache is
//! read (`SIIGBF_INCACHEONLY`), so asking never decodes the file a second time, and a file with no cached thumbnail
//! gets no stand-in. The lookup runs on its own thread: the shell's first call in a process took 190 ms on the card's
//! thread on a desktop PC (2026-11-16). The index sheet's worker (`sheet/thumbs.rs`) asks the shell the same way, without
//! the cache-only flag, since its tiles may wait.

use super::BGRA_BYTES_PER_PIXEL;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
};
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
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_INCACHEONLY, SIIGBF_THUMBNAILONLY,
        },
    },
    core::{HSTRING, Result},
};

/// The thumbnail sizes asked for, largest first: Windows caches thumbnails at fixed sizes up to 2560 pixels
/// (`thumbcache_*.db`), and Explorer's large and extra large icons fill the 256 and 1024 ones.
const SIDES: [i32; 2] = [1024, 256];

/// A cached thumbnail's premultiplied BGRA pixels, `width * 4` bytes a row.
pub(super) struct Thumb {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// A lookup under way on its thread.
pub(super) struct Lookup {
    reply: Receiver<Option<Thumb>>,
    done: Arc<AtomicBool>,
    /// Set before `done` when the answer is a thumbnail, so the card can tell without taking it.
    found: Arc<AtomicBool>,
}

impl Lookup {
    /// Starts looking up `path`'s cached thumbnail; None when the thread couldn't start (no stand-in).
    pub fn start(path: &Path) -> Option<Lookup> {
        let path: PathBuf = path.to_path_buf();
        let (send, reply) = mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let found = Arc::new(AtomicBool::new(false));
        let (worker_done, worker_found) = (Arc::clone(&done), Arc::clone(&found));
        std::thread::Builder::new()
            .name("peep-stand-in".into())
            .spawn(move || {
                let thumb = sill::supervise::catch_panic(|| look_up(&path)).ok().flatten();
                // A picture that closed or already decoded dropped the receiver.
                worker_found.store(thumb.is_some(), Ordering::Release);
                let _ = send.send(thumb);
                worker_done.store(true, Ordering::Release);
            })
            .ok()?;
        Some(Lookup { reply, done, found })
    }

    /// Whether the lookup has answered with a thumbnail.
    pub fn found(&self) -> bool {
        self.found.load(Ordering::Acquire)
    }

    /// Whether the lookup has answered.
    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// The thumbnail once the lookup has answered with one.
    pub fn take(&self) -> Option<Thumb> {
        self.reply.try_recv().ok().flatten()
    }
}

fn look_up(path: &Path) -> Option<Thumb> {
    // SAFETY: this thread's own apartment, closed after its last COM object is gone.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let thumb = cached_thumbnail(path).ok();
    if com.is_ok() {
        // SAFETY: balances the successful CoInitializeEx above; `cached_thumbnail` dropped its COM objects.
        unsafe { CoUninitialize() };
    }
    thumb
}

fn cached_thumbnail(path: &Path) -> Result<Thumb> {
    // SAFETY: COM calls on this thread's objects; the HBITMAP is deleted once WIC has copied it.
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        let mut last = windows::core::Error::empty();
        for side in SIDES {
            let flags = SIIGBF_THUMBNAILONLY | SIIGBF_INCACHEONLY | SIIGBF_BIGGERSIZEOK;
            let hbitmap = match item.GetImage(SIZE { cx: side, cy: side }, flags) {
                Ok(hbitmap) => hbitmap,
                Err(error) => {
                    last = error;
                    continue;
                }
            };
            let bitmap = wic.CreateBitmapFromHBITMAP(hbitmap, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
            let _ = DeleteObject(hbitmap.into());
            let converter = wic.CreateFormatConverter()?;
            converter.Initialize(
                &bitmap?,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            let (mut width, mut height) = (0, 0);
            converter.GetSize(&mut width, &mut height)?;
            let stride = width as usize * BGRA_BYTES_PER_PIXEL;
            let mut bgra = vec![0; stride * height as usize];
            converter.CopyPixels(std::ptr::null(), stride as u32, &mut bgra)?;
            return Ok(Thumb { width, height, bgra });
        }
        Err(last)
    }
}
