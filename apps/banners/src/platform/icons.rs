//! Shell app icons and the AppsFolder name catalog.
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, SIZE, WPARAM},
        Graphics::{
            Gdi::{
                BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
                GetDIBits, GetObjectW, HDC, ReleaseDC,
            },
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource,
                IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
                WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
            },
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            BHID_EnumItems, IEnumShellItems, IShellItem, IShellItemImageFactory,
            SHCreateItemFromParsingName, SHCreateMemStream, SIGDN_NORMALDISPLAY,
            SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY,
        },
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{HSTRING, Interface},
};

/// Posted to the owner window when a full AppsFolder snapshot is available.
pub use super::messages::controller::ICONS_READY as READY_MESSAGE;

static CATALOG: OnceLock<Arc<Mutex<CatalogState>>> = OnceLock::new();

/// BGRA pixels in the premultiplied form Direct2D expects.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

// Toast pictures occupy the app-icon slot. 256 px leaves room for high-DPI
// rendering while limiting each retained BGRA image to 256 KiB.
const MAX_IMAGE_EDGE: u32 = 256;
const MAX_IMAGE_BYTES: usize = MAX_IMAGE_EDGE as usize * MAX_IMAGE_EDGE as usize * 4;
// Reject source frames above 64 MiB of BGRA before asking a codec to decode them.
const MAX_SOURCE_PIXELS: u64 = 16 * 1024 * 1024;

fn decode_dimensions(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
        return None;
    }
    let edge = width.max(height);
    if edge <= MAX_IMAGE_EDGE {
        return Some((width, height));
    }
    Some((
        (u64::from(width) * u64::from(MAX_IMAGE_EDGE) / u64::from(edge)).max(1) as u32,
        (u64::from(height) * u64::from(MAX_IMAGE_EDGE) / u64::from(edge)).max(1) as u32,
    ))
}

fn pixel_bytes(width: u32, height: u32) -> Option<usize> {
    let len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (width > 0 && height > 0 && len <= MAX_IMAGE_BYTES).then_some(len)
}

/// Decode an image from memory into premultiplied BGRA pixels.
pub fn decode(bytes: &[u8]) -> Option<Pixels> {
    if bytes.is_empty() {
        return None;
    }
    unsafe {
        let stream = SHCreateMemStream(Some(bytes))?;
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height).ok()?;
        let (target_width, target_height) = decode_dimensions(width, height)?;
        let source: IWICBitmapSource = if (width, height) != (target_width, target_height) {
            let scaler = factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(
                    &frame,
                    target_width,
                    target_height,
                    WICBitmapInterpolationModeFant,
                )
                .ok()?;
            scaler.cast().ok()?
        } else {
            frame.cast().ok()?
        };
        let converter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;
        let source: IWICBitmapSource = converter.cast().ok()?;
        pixels_from_source(&source)
    }
}

// The size the C# LogoCache asks the shell for (LogoCache.cs:29,37).
const SHELL_ICON_PX: i32 = 64;

/// Resolve the shell-rendered icon for an AppsFolder application ID.
pub fn shell_icon(aumid: &str) -> Option<Pixels> {
    unsafe {
        let item: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(format!("shell:AppsFolder\\{aumid}")), None)
                .ok()?;
        let bitmap = item
            .GetImage(
                SIZE {
                    cx: SHELL_ICON_PX,
                    cy: SHELL_ICON_PX,
                },
                SIIGBF_ICONONLY,
            )
            .ok()?;
        let result = shell_bitmap_pixels(bitmap);
        // The pixels are already copied; a failed delete can only leak this bitmap.
        let _ = DeleteObject(bitmap.into());
        result
    }
}

unsafe fn shell_bitmap_pixels(bitmap: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<Pixels> {
    unsafe {
        let mut bitmap_object = BITMAP::default();
        let copied = GetObjectW(
            bitmap.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bitmap_object as *mut BITMAP).cast()),
        );
        if copied == 0 || bitmap_object.bmWidth <= 0 || bitmap_object.bmHeight <= 0 {
            return None;
        }
        let (width, height) = (bitmap_object.bmWidth as u32, bitmap_object.bmHeight as u32);
        let len = pixel_bytes(width, height)?;
        let mut bgra = vec![0; len];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down, matching the C# shell adapter
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc: HDC = GetDC(None);
        if dc.is_invalid() {
            return None;
        }
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        // A screen DC release can't fail in a way this function could act on.
        let _ = ReleaseDC(None, dc);
        if lines == 0 {
            return None;
        }
        // Some shell icons have no alpha channel. Preserve the C# adapter's opaque fallback.
        if !bgra.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0) {
            for pixel in bgra.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        Some(Pixels {
            width,
            height,
            bgra,
        })
    }
}

unsafe fn pixels_from_source(source: &IWICBitmapSource) -> Option<Pixels> {
    unsafe {
        let (mut width, mut height) = (0, 0);
        source.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let len = pixel_bytes(width, height)?;
        let stride = width.checked_mul(4)?;
        let mut bgra = vec![0; len];
        source
            .CopyPixels(std::ptr::null(), stride, &mut bgra)
            .ok()?;
        Some(Pixels {
            width,
            height,
            bgra,
        })
    }
}

#[derive(Default)]
struct Apps {
    // Lowercased keys preserve the case-insensitive lookup of the source catalog.
    by_name: HashMap<String, (String, String)>,
    by_id: HashMap<String, String>,
}

#[derive(Default)]
struct CatalogState {
    apps: Apps,
    next_refresh: Option<Instant>,
    next_miss_refresh: Option<Instant>,
    refreshing: bool,
    ready: bool,
    notify_hwnd: isize,
}

/// Cached AppsFolder entries. Shell enumeration runs on a worker; callers see the last full snapshot.
pub struct Catalog {
    state: Arc<Mutex<CatalogState>>,
}

impl Catalog {
    pub fn new(hwnd: HWND) -> Self {
        let state = Arc::clone(CATALOG.get_or_init(|| {
            Arc::new(Mutex::new(CatalogState {
                notify_hwnd: hwnd.0 as isize,
                ..Default::default()
            }))
        }));
        let catalog = Self { state };
        catalog.refresh_if_needed(false);
        catalog
    }

    /// Whether the initial shell enumeration has completed, successfully or not.
    pub fn is_ready(&self) -> bool {
        lock(&self.state).ready
    }

    /// Return the AppsFolder ID for a display name, scheduling a refresh on a cache miss.
    pub fn find_app(&mut self, name: &str) -> Option<String> {
        let key = name.to_lowercase();
        let found = lock(&self.state)
            .apps
            .by_name
            .get(&key)
            .map(|(_, id)| id.clone());
        self.refresh_if_needed(found.is_none());
        found
    }

    /// Return the AppsFolder display name for an application ID.
    pub fn find_name(&mut self, aumid: &str) -> Option<String> {
        let found = lock(&self.state)
            .apps
            .by_id
            .get(&aumid.to_lowercase())
            .cloned();
        self.refresh_if_needed(found.is_none());
        found
    }

    fn refresh_if_needed(&self, miss: bool) {
        let now = Instant::now();
        {
            let mut state = lock(&self.state);
            let due = state.next_refresh.is_none_or(|next| now >= next)
                || (miss && state.next_miss_refresh.is_none_or(|next| now >= next));
            if state.refreshing || !due {
                return;
            }
            state.next_refresh = Some(now + Duration::from_secs(60));
            state.next_miss_refresh = Some(now + Duration::from_secs(10));
            state.refreshing = true;
        }

        let state = Arc::clone(&self.state);
        if thread::Builder::new()
            .name("banners-apps-catalog".into())
            .spawn(move || {
                let apps = read_apps_folder();
                let hwnd = {
                    let mut state = lock(&state);
                    if let Some(apps) = apps {
                        state.apps = apps;
                    }
                    state.refreshing = false;
                    state.ready = true;
                    state.notify_hwnd
                };
                notify_ready(hwnd);
            })
            .is_err()
        {
            let hwnd = {
                let mut state = lock(&self.state);
                state.refreshing = false;
                state.ready = true;
                state.notify_hwnd
            };
            notify_ready(hwnd);
        }
    }
}

fn notify_ready(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            // Fails only when the controller is gone (shutdown) or its queue is full;
            // the catalog is still marked ready for the next lookup.
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                READY_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_apps_folder() -> Option<Apps> {
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized.is_err() {
        return None;
    }
    let apps = unsafe { read_apps_folder_inner() };
    unsafe { CoUninitialize() };
    apps
}

unsafe fn read_apps_folder_inner() -> Option<Apps> {
    unsafe {
        let folder: IShellItem =
            SHCreateItemFromParsingName(&HSTRING::from("shell:AppsFolder"), None).ok()?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems).ok()?;
        let mut apps = Apps::default();
        loop {
            let mut next = [None];
            if items.Next(&mut next, None).is_err() {
                break;
            }
            let Some(item) = next[0].take() else { break };
            let Some(name) = display_name(&item, SIGDN_NORMALDISPLAY) else {
                continue;
            };
            let Some(parsing) = display_name(&item, SIGDN_PARENTRELATIVEPARSING) else {
                continue;
            };
            let id = parsing;
            if name.is_empty() || id.is_empty() {
                continue;
            }
            apps.by_name
                .entry(name.to_lowercase())
                .or_insert_with(|| (name.clone(), id.clone()));
            apps.by_id.entry(id.to_lowercase()).or_insert(name);
        }
        Some(apps)
    }
}

unsafe fn display_name(
    item: &IShellItem,
    kind: windows::Win32::UI::Shell::SIGDN,
) -> Option<String> {
    let value = unsafe { item.GetDisplayName(kind).ok()? };
    let text = unsafe { value.to_string().ok() };
    unsafe { CoTaskMemFree(Some(value.as_ptr().cast())) };
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_limits_reject_hostile_dimensions_and_bound_scaled_buffers() {
        for size in [(0, 1), (1, 0), (u32::MAX, u32::MAX), (8192, 8192)] {
            assert!(decode_dimensions(size.0, size.1).is_none());
        }
        assert_eq!(decode_dimensions(64, 32), Some((64, 32)));
        assert_eq!(decode_dimensions(4096, 2048), Some((256, 128)));
        assert_eq!(decode_dimensions(1, 4096), Some((1, 256)));
        assert_eq!(pixel_bytes(256, 256), Some(MAX_IMAGE_BYTES));
        assert!(pixel_bytes(0, 1).is_none());
        assert!(pixel_bytes(u32::MAX, u32::MAX).is_none());
        assert!(pixel_bytes(257, 256).is_none());
    }
}
