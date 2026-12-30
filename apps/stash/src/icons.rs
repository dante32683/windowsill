//! Shell icons for rows (the program a copy came from, and the files in a file entry) and the shell's thumbnails of
//! copied picture files. Both come back as premultiplied BGRA so the panel can make Direct2D bitmaps from them.
//! Everything here may block on the disk, so only the panel's loader worker calls it (`panel/loader.rs`).

use std::path::Path;
use windows::{
    Win32::{
        Foundation::SIZE as PixelSize,
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits,
            GetObjectW, HBITMAP,
        },
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
            WICBitmapDitherTypeNone, WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
        },
        Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES, GetDriveTypeW},
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Controls::{IImageList, ILD_TRANSPARENT},
            Shell::{
                IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES,
                SHGetFileInfoW, SHGetImageList, SHIL_EXTRALARGE, SIIGBF_THUMBNAILONLY,
            },
            WindowsAndMessaging::{DestroyIcon, HICON},
        },
    },
    core::{HSTRING, Interface},
};

/// `GetDriveTypeW`'s return value for a network drive (Win32 API reference).
const DRIVE_REMOTE: u32 = 4;

/// Width and height of the icons handed back, in pixels.
pub const SIZE: u32 = 48;

/// BGRA pixels, premultiplied, `SIZE` square.
pub struct Icon {
    pub bgra: Vec<u8>,
}

fn to_pixels(icon: HICON) -> Option<Icon> {
    unsafe {
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let bitmap = factory.CreateBitmapFromHICON(icon).ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(&bitmap, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .ok()?;
        // The shell's "extra large" list follows the display scale (60 px at 125%), so scale to SIZE
        // instead of rejecting other sizes, which left every row without its icons.
        let (mut w, mut h) = (0, 0);
        converter.GetSize(&mut w, &mut h).ok()?;
        let source: IWICBitmapSource = if w == SIZE && h == SIZE {
            converter.cast().ok()?
        } else {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler.Initialize(&converter, SIZE, SIZE, WICBitmapInterpolationModeHighQualityCubic).ok()?;
            scaler.cast().ok()?
        };
        let mut bgra = vec![0u8; (SIZE * SIZE * 4) as usize];
        source.CopyPixels(std::ptr::null(), SIZE * 4, &mut bgra).ok()?;
        Some(Icon { bgra })
    }
}

/// The drive root (`C:\`) a path starts with, in plain or `\\?\` form, or None for a UNC path.
fn drive_root(text: &str) -> Option<String> {
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    let b = text.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| format!("{}:\\", b[0] as char))
}

/// True for a UNC path or a drive letter mapped to a share. Asking the drive type doesn't touch the server.
pub fn is_remote(path: &Path) -> bool {
    let text = path.to_string_lossy();
    match drive_root(&text) {
        Some(root) => unsafe { GetDriveTypeW(&HSTRING::from(root)) == DRIVE_REMOTE },
        None => text.starts_with(r"\\"),
    }
}

/// The shell's icon for `path`. `exists` false asks by file type alone, for a file that's gone. A path on a network
/// share is always asked by file type, since touching the file can block for as long as the server is unreachable.
pub fn for_path(path: &Path, exists: bool) -> Option<Icon> {
    let exists = exists && !is_remote(path);
    unsafe {
        let mut info = SHFILEINFOW::default();
        let wide_path = HSTRING::from(path.as_os_str());
        let query = |info: &mut SHFILEINFOW, attributes, flags| {
            SHGetFileInfoW(&wide_path, attributes, Some(info), size_of::<SHFILEINFOW>() as u32, flags)
        };
        let by_type = (FILE_ATTRIBUTE_NORMAL, SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES);
        // The panel can draw before the existence check answers, so a file that's gone answers 0 here: ask by type then,
        // or the empty answer would be cached for the path for the whole session.
        let found = if exists {
            query(&mut info, FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_SYSICONINDEX) != 0 || query(&mut info, by_type.0, by_type.1) != 0
        } else {
            query(&mut info, by_type.0, by_type.1) != 0
        };
        if !found {
            return None;
        }
        let list: IImageList = SHGetImageList(SHIL_EXTRALARGE as i32).ok()?;
        let icon = list.GetIcon(info.iIcon, ILD_TRANSPARENT.0).ok()?;
        let pixels = to_pixels(icon);
        // GetIcon returned our independent handle; the copied pixels no longer refer to it.
        // No useful recovery exists if final native-handle cleanup fails.
        let _ = DestroyIcon(icon);
        pixels
    }
}

/// A shell thumbnail: premultiplied BGRA, `width` by `height`, rows top to bottom.
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The shell's thumbnail of `path`, shrunk to fit `width` by `height` pixels with its shape kept, the way Explorer
/// shows it (its thumbnail cache and every installed codec). None for a path on a network share (never touched: it
/// can block for as long as the server is unreachable), a file with no thumbnail, or a failure; the row then shows
/// the file's icon. `SIIGBF_THUMBNAILONLY` keeps the shell from answering with the type's icon instead.
pub fn thumbnail(path: &Path, width: u32, height: u32) -> Option<Thumbnail> {
    if is_remote(path) || width == 0 || height == 0 {
        return None;
    }
    let size = PixelSize { cx: width as i32, cy: height as i32 };
    // SAFETY: plain shell calls on the loader's COM apartment; the bitmap is ours and freed below.
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let bitmap = factory.GetImage(size, SIIGBF_THUMBNAILONLY).ok()?;
        let pixels = bitmap_pixels(bitmap);
        // No useful recovery exists if freeing the copied-from bitmap fails.
        let _ = DeleteObject(bitmap.into());
        pixels
    }
}

/// Copies a bitmap into 32-bit top-down BGRA and makes it valid premultiplied alpha. `GetImage` documents neither its
/// row order nor its alpha, so `GetDIBits` fixes the order, and the alpha follows ImageGlass's and Chromium's rule:
/// a bitmap with fewer than 32 bits, or whose alpha is zero everywhere (an RGB thumbnail's unused byte), is opaque.
fn bitmap_pixels(bitmap: HBITMAP) -> Option<Thumbnail> {
    // SAFETY: `bitmap` is a live GDI bitmap; every output buffer below is sized for what GDI writes.
    unsafe {
        let mut info = BITMAP::default();
        if GetObjectW(bitmap.into(), size_of::<BITMAP>() as i32, Some(&mut info as *mut BITMAP as *mut _)) == 0 {
            return None;
        }
        let (width, height) = (info.bmWidth.unsigned_abs(), info.bmHeight.unsigned_abs());
        if width == 0 || height == 0 {
            return None;
        }
        let mut header = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: rows top to bottom.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        let dc = CreateCompatibleDC(None);
        let rows = GetDIBits(dc, bitmap, 0, height, Some(bgra.as_mut_ptr() as *mut _), &mut header, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        if rows != height as i32 {
            return None;
        }
        premultiply_in_place(&mut bgra, info.bmBitsPixel < 32);
        Some(Thumbnail { width, height, bgra })
    }
}

/// Makes 32-bit BGRA valid premultiplied alpha: opaque when `no_alpha` or when no pixel has any alpha, and otherwise
/// no color channel above its pixel's alpha (Direct2D's premultiplied rule; the shell's own alpha thumbnails already
/// obey it).
fn premultiply_in_place(bgra: &mut [u8], no_alpha: bool) {
    let (pixels, _) = bgra.as_chunks_mut::<4>();
    if no_alpha || pixels.iter().all(|p| p[3] == 0) {
        pixels.iter_mut().for_each(|p| p[3] = u8::MAX);
        return;
    }
    for p in pixels {
        let alpha = p[3];
        p[..3].iter_mut().for_each(|c| *c = (*c).min(alpha));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_without_alpha_turn_opaque_and_alpha_ones_stay_valid() {
        let mut rgb = vec![10, 20, 30, 0, 40, 50, 60, 0];
        premultiply_in_place(&mut rgb, false);
        assert_eq!(rgb, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        let mut argb = vec![10, 20, 200, 128, 0, 0, 0, 0];
        premultiply_in_place(&mut argb, false);
        assert_eq!(argb, vec![10, 20, 128, 128, 0, 0, 0, 0]);
        let mut short = vec![1, 2, 3, 77];
        premultiply_in_place(&mut short, true);
        assert_eq!(short, vec![1, 2, 3, 255]);
    }

    /// Needs the shell's thumbnail handlers, so it runs only in a signed-in session (`--desktop`).
    #[test]
    fn desktop_a_picture_file_gets_a_fitted_opaque_thumbnail() {
        let _com =
            unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        let (width, height) = (300, 200);
        let rgba = [200u8, 30, 30, 255].repeat((width * height) as usize);
        let png = crate::image::encode_png(&crate::image::Pixels { width, height, rgba }).unwrap();
        std::fs::write(&path, png).unwrap();
        let thumb = thumbnail(&path, 120, 79).expect("the shell made a thumbnail");
        // The shell rounds the fitted side, so it may come back a pixel over (120x80 for 120x79 on Windows 11);
        // the panel fits whatever arrives into the slot.
        assert!(thumb.width <= 121 && thumb.height <= 80, "{}x{}", thumb.width, thumb.height);
        // Its shape is kept (3:2), within a pixel of rounding.
        assert!((thumb.width as f32 / thumb.height as f32 - 1.5).abs() < 0.05, "{}x{}", thumb.width, thumb.height);
        let center = ((thumb.height / 2 * thumb.width + thumb.width / 2) * 4) as usize;
        let [b, g, r, a] = thumb.bgra[center..center + 4] else { unreachable!() };
        assert_eq!(a, 255);
        assert!(r > 150 && g < 80 && b < 80, "{r} {g} {b}");
    }

    #[test]
    fn network_paths_get_no_thumbnail_without_touching_the_share() {
        assert!(thumbnail(Path::new(r"\\nohost\share\photo.jpg"), 100, 100).is_none());
        assert!(thumbnail(Path::new(r"C:\no\such\photo.jpg"), 0, 100).is_none());
    }

    #[test]
    fn drive_letters_are_found_and_unc_paths_are_not_drives() {
        assert_eq!(drive_root(r"C:\Users\x.txt").as_deref(), Some(r"C:\"));
        assert_eq!(drive_root(r"\\?\d:\long").as_deref(), Some(r"d:\"));
        assert_eq!(drive_root(r"\\nohost\share\x.txt"), None);
        assert!(is_remote(Path::new(r"\\nohost\share\x.txt")));
        assert!(is_remote(Path::new(r"\\?\UNC\nohost\share\x.txt")));
        assert!(!is_remote(Path::new("relative.txt")));
    }
}
