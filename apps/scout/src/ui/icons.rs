//! Shell file and folder icons for search result rows.
//! Icons come back as premultiplied BGRA so the panel can make Direct2D bitmaps from them.

use std::path::Path;
use windows::{
    Win32::{
        Graphics::Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource,
            IWICImagingFactory, WICBitmapDitherTypeNone,
            WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
        UI::{
            Controls::{IImageList, ILD_TRANSPARENT},
            Shell::{
                SHFILEINFOW, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
                SHGetImageList, SHIL_EXTRALARGE,
            },
            WindowsAndMessaging::{DestroyIcon, HICON},
        },
    },
    core::{HSTRING, Interface},
};

/// Width and height of the icons handed back, in pixels.
// SHIL_EXTRALARGE is nominally 48 px at base DPI; normalize scaled shell output to it.
pub const SIZE: u32 = 48;
// WIC 32bppPBGRA stores four one-byte channels per pixel.
pub const BYTES_PER_PIXEL: u32 = 4;

/// BGRA pixels, premultiplied, `SIZE` square.
#[derive(Clone)]
pub struct Icon {
    pub bgra: Vec<u8>,
}

fn to_pixels(icon: HICON) -> Option<Icon> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let bitmap = factory.CreateBitmapFromHICON(icon).ok()?;
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &bitmap,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        // The shell's "extra large" list follows the display scale (60 px at 125%), so scale to SIZE
        // instead of rejecting other sizes, which left every row without its icons.
        let (mut w, mut h) = (0, 0);
        converter.GetSize(&mut w, &mut h).ok()?;
        let source: IWICBitmapSource = if w == SIZE && h == SIZE {
            converter.cast().ok()?
        } else {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(
                    &converter,
                    SIZE,
                    SIZE,
                    WICBitmapInterpolationModeHighQualityCubic,
                )
                .ok()?;
            scaler.cast().ok()?
        };
        let mut bgra = vec![0u8; (SIZE * SIZE * BYTES_PER_PIXEL) as usize];
        source
            .CopyPixels(std::ptr::null(), SIZE * BYTES_PER_PIXEL, &mut bgra)
            .ok()?;
        Some(Icon { bgra })
    }
}

/// Files whose icon lives in the file itself, so it can't be shared by type.
const OWN_ICON: [&str; 10] = [
    "exe",
    "ico",
    "lnk",
    "url",
    "cur",
    "ani",
    "scr",
    "msc",
    "cpl",
    "appref-ms",
];

/// What an icon can be shared by: "folder", or a file's extension. `None` means the file
/// carries its own icon and the shell has to read it.
pub fn type_key(path: &Path, folder: bool) -> Option<String> {
    if folder {
        return Some("folder".into());
    }
    let ext = path
        .extension()
        .map_or(String::new(), |e| e.to_string_lossy().to_lowercase());
    (!OWN_ICON.contains(&ext.as_str())).then(|| format!(".{ext}"))
}

/// The shell's icon for `path`. `exists` false asks by type alone (folder or extension) without
/// touching the disk, which is near instant; true reads the item itself.
pub fn for_path(path: &Path, exists: bool, folder: bool) -> Option<Icon> {
    unsafe {
        let mut info = SHFILEINFOW::default();
        let (attributes, flags) = if exists {
            (FILE_FLAGS_AND_ATTRIBUTES(0), SHGFI_SYSICONINDEX)
        } else if folder {
            (
                FILE_ATTRIBUTE_DIRECTORY,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            )
        } else {
            (
                FILE_ATTRIBUTE_NORMAL,
                SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
            )
        };
        let found = SHGetFileInfoW(
            &HSTRING::from(path.as_os_str()),
            attributes,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        if found == 0 {
            return None;
        }
        let list: IImageList = SHGetImageList(SHIL_EXTRALARGE as i32).ok()?;
        let icon = list.GetIcon(info.iIcon, ILD_TRANSPARENT.0).ok()?;
        let pixels = to_pixels(icon);
        // Pixels have been copied; this is best-effort cleanup of the shell-owned handle copy.
        let _ = DestroyIcon(icon);
        pixels
    }
}
