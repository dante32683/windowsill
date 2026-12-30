//! Encodes a shot as PNG or lossless WebP, saves a file atomically, and puts an image or text on the clipboard.

use crate::{Shot, outcome};
use std::{
    borrow::Cow,
    fs,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, E_FAIL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_INVALID_FUNCTION,
            ERROR_NOT_SUPPORTED, ERROR_SHARING_VIOLATION, GlobalFree, HANDLE, HGLOBAL, HWND, WIN32_ERROR,
        },
        Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER},
        Storage::FileSystem::{MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, GetOpenClipboardWindow, OpenClipboard,
                RegisterClipboardFormatW, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{CF_DIB, CF_UNICODETEXT},
            Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::WindowsAndMessaging::GetWindowThreadProcessId,
    },
    core::{HSTRING, PWSTR, Result, w},
};

/// How long to wait for another program to let go of the clipboard before giving up. A clipboard manager (Stash)
/// can still be reading the last capture's tens-of-megabytes DIB when the next copy starts. The wait is paced by
/// `next_clipboard_delay`; most of it is spent only when the holder is stuck.
const CLIPBOARD_WAIT: Duration = Duration::from_secs(3);
/// The first pause between tries; each later one doubles up to `CLIPBOARD_MAX_DELAY`, so a short hold is
/// noticed within milliseconds and a long one costs few wake-ups.
const CLIPBOARD_FIRST_DELAY: Duration = Duration::from_millis(10);
const CLIPBOARD_MAX_DELAY: Duration = Duration::from_millis(200);
/// Room for a program's full image path when naming the clipboard's holder (the limit is a few thousand
/// characters; a longer path just means the holder goes unnamed).
const IMAGE_PATH_CAPACITY: usize = 1024;
/// Retries for the final rename when another program has the new or the reserved file open (a sync client or
/// antivirus looking at a fresh file): `MOVE_RETRIES` more tries `MOVE_RETRY_DELAY` apart, about a second.
const MOVE_RETRIES: u32 = 10;
const MOVE_RETRY_DELAY: Duration = Duration::from_millis(100);
/// Win32's classic path limit in UTF-16 units; at or above it `MoveFileExW` needs a `\\?\` path.
const MAX_PATH: usize = 260;
const VERBATIM_PREFIX: &str = r"\\?\";
const VERBATIM_UNC_PREFIX: &str = r"\\?\UNC\";
/// A DIB with one 32-bit BGRA value per pixel, the format `Shot` already holds.
const DIB_BITS_PER_PIXEL: u16 = 32;
/// `CanUploadToCloudClipboard` = 0 keeps the item off Windows' cloud clipboard (Win32 clipboard formats docs).
pub const CLOUD_UPLOAD_NO: u32 = 0;
/// Extension of the file saved in the screenshots folder. The clipboard and the private temp copy stay PNG.
pub const SAVED_EXTENSION: &str = "webp";
/// libwebp lossless settings, measured on 24 real screenshots (2026-11-12): `method` 5 at `quality` 75
/// (lossless effort) gave 24.8% of the PNG size at about 50 ms per shot; method 6 at quality 100 gave only 24.0% but
/// took about 1.3 s per shot.
const WEBP_METHOD: i32 = 5;
const WEBP_LOSSLESS_EFFORT: f32 = 75.0;

/// Writes `bytes` to a temp file beside `path`, then replaces `path` with it in one step, so a reader sees the
/// old file or the whole new one, never a partial write.
pub fn atomic_save(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_save_using(path, bytes, replace_file)
}

pub fn atomic_save_using(path: &Path, bytes: &[u8], replace: impl FnOnce(&Path, &Path) -> Result<()>) -> Result<()> {
    use std::io::Write;
    let name = path.file_name().ok_or_else(|| windows::core::Error::new(E_FAIL, "Missing output filename"))?.to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(io_error)?;
    let result = (|| {
        f.write_all(bytes).map_err(io_error)?;
        f.sync_all().map_err(io_error)?;
        drop(f);
        replace(&temp, path)
    })();
    // A direct-write fallback leaves the temp behind; cleanup must not mask the save result.
    let _ = fs::remove_file(temp);
    result
}

/// Writes `bytes` under the first of `names` that doesn't exist yet, in one step (a temp file beside it, moved into
/// place without replacing anything), so a file that appears under a name meanwhile is never overwritten and a
/// reader never sees a partial write. The name it used; an error when every name is taken.
pub fn save_new(names: &[PathBuf], bytes: &[u8]) -> Result<PathBuf> {
    let first = names.first().ok_or_else(|| windows::core::Error::new(E_FAIL, "No name to save under"))?;
    let mut used = None;
    atomic_save_using(first, bytes, |temp, _| {
        for name in names {
            match move_file(temp, name, MOVEFILE_WRITE_THROUGH) {
                Err(error) if is_name_taken(&error) => continue,
                Err(error) => return Err(error),
                Ok(()) => {
                    used = Some(name.clone());
                    return Ok(());
                }
            }
        }
        Err(windows::core::Error::new(ERROR_FILE_EXISTS.to_hresult(), "every name is taken"))
    })?;
    used.ok_or_else(|| windows::core::Error::new(E_FAIL, "the file was not saved"))
}

/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` refuses an existing target with one of these.
fn is_name_taken(error: &windows::core::Error) -> bool {
    outcome::win32_code(error.code().0).is_some_and(|code| code == ERROR_ALREADY_EXISTS.0 || code == ERROR_FILE_EXISTS.0)
}

/// Keeps Win32 causes (disk full, access denied) so the card can name them.
fn io_error(error: std::io::Error) -> windows::core::Error {
    match error.raw_os_error() {
        Some(code) => windows::core::Error::new(WIN32_ERROR(code as u32).to_hresult(), error.to_string()),
        None => windows::core::Error::new(E_FAIL, error.to_string()),
    }
}

/// Only for the saver’s empty, owned reservation. Existing markup files must keep atomic replacement.
pub fn replace_reserved(from: &Path, to: &Path, bytes: &[u8], replace: impl FnOnce(&Path, &Path) -> Result<()>) -> Result<()> {
    use std::io::Write;
    match replace(from, to) {
        Err(error) if is_replace_refusal(&error) => {
            // No create: if the reservation disappeared, report the error instead of making another file.
            let mut file = fs::OpenOptions::new().write(true).open(to).map_err(io_error)?;
            file.write_all(bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)
        }
        result => result,
    }
}

/// Win32 system error codes: providers can refuse rename-over-existing while still allowing a write.
fn is_replace_refusal(error: &windows::core::Error) -> bool {
    outcome::win32_code(error.code().0)
        .is_some_and(|code| code == ERROR_ACCESS_DENIED.0 || code == ERROR_NOT_SUPPORTED.0 || code == ERROR_INVALID_FUNCTION.0)
}

/// Moves `from` over `to` and waits for the disk, retrying while another program has either file open.
pub fn replace_file(from: &Path, to: &Path) -> Result<()> {
    move_file(from, to, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
}

/// `MoveFileExW` with `flags`, retrying while another program has either file open (`replace_file`).
fn move_file(from: &Path, to: &Path, flags: MOVE_FILE_FLAGS) -> Result<()> {
    let (from, to) = (HSTRING::from(extended_path(from).as_os_str()), HSTRING::from(extended_path(to).as_os_str()));
    let mut retries = 0;
    loop {
        // SAFETY: both arguments are NUL-terminated wide strings that live until the call returns.
        match unsafe { MoveFileExW(&from, &to, flags) } {
            Err(error) if retries < MOVE_RETRIES && is_transient_move_error(&error) => {
                retries += 1;
                sleep(MOVE_RETRY_DELAY);
            }
            result => return result,
        }
    }
}

/// A sharing violation, or an access denial: both show up briefly while a sync client or antivirus has the file.
/// A permanent denial costs only the retry time before it is reported.
fn is_transient_move_error(error: &windows::core::Error) -> bool {
    outcome::win32_code(error.code().0).is_some_and(|code| code == ERROR_SHARING_VIOLATION.0 || code == ERROR_ACCESS_DENIED.0)
}

/// `path` as a `\\?\` path when it is too long for the plain form (`MoveFileExW` rejects those, though Rust's `fs`
/// calls accept them). Shorter paths are returned as given, since `\\?\` also switches off `/` and `..` handling.
fn extended_path(path: &Path) -> PathBuf {
    if path.as_os_str().encode_wide().count() < MAX_PATH {
        return path.to_owned();
    }
    let Ok(full) = std::path::absolute(path) else { return path.to_owned() };
    let Some(text) = full.to_str() else { return path.to_owned() };
    if text.starts_with(VERBATIM_PREFIX) {
        full
    } else if let Some(share) = text.strip_prefix(r"\\") {
        PathBuf::from(format!("{VERBATIM_UNC_PREFIX}{share}"))
    } else {
        PathBuf::from(format!("{VERBATIM_PREFIX}{text}"))
    }
}

const OPAQUE: u8 = u8::MAX;

/// Whether every pixel of the shot is opaque (every screenshot is): it then saves as RGB, as it always has.
fn is_opaque(shot: &Shot) -> bool {
    shot.pixels.iter().all(|p| p.to_le_bytes()[3] == OPAQUE)
}

/// The shot as packed RGB, dropping alpha, for an opaque shot.
fn rgb_bytes(shot: &Shot) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(shot.pixels.len() * 3);
    for p in &shot.pixels {
        let [b, g, r, _] = p.to_le_bytes();
        rgb.extend_from_slice(&[r, g, b]);
    }
    rgb
}

/// One premultiplied channel back to straight alpha, rounded: what PNG and WebP store.
fn unpremultiply(channel: u8, alpha: u8) -> u8 {
    if alpha == 0 {
        return 0;
    }
    let (channel, alpha) = (u32::from(channel), u32::from(alpha));
    ((channel * u32::from(OPAQUE) + alpha / 2) / alpha).min(u32::from(OPAQUE)) as u8
}

/// The shot as packed straight RGBA, for a shot with transparency (its pixels are premultiplied, as Direct2D draws).
fn rgba_bytes(shot: &Shot) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(shot.pixels.len() * 4);
    for p in &shot.pixels {
        let [b, g, r, a] = p.to_le_bytes();
        rgba.extend_from_slice(&[unpremultiply(r, a), unpremultiply(g, a), unpremultiply(b, a), a]);
    }
    rgba
}

/// PNG of the shot: RGB when it is opaque, RGBA when some pixel isn't (a transparent image marked up).
pub fn encode_png(shot: &Shot) -> std::result::Result<Vec<u8>, png::EncodingError> {
    let (color, bytes) =
        if is_opaque(shot) { (png::ColorType::Rgb, rgb_bytes(shot)) } else { (png::ColorType::Rgba, rgba_bytes(shot)) };
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, shot.width as u32, shot.height as u32);
    encoder.set_color(color);
    encoder.set_compression(png::Compression::Fast);
    encoder.write_header().and_then(|mut w| w.write_image_data(&bytes))?;
    Ok(out)
}

/// Lossless WebP of the shot, with alpha only when some pixel isn't opaque (as in `encode_png`).
pub fn encode_webp(shot: &Shot) -> std::result::Result<Vec<u8>, String> {
    let mut config = webp::WebPConfig::new().map_err(|_| "encoder configuration".to_owned())?;
    config.lossless = 1;
    config.method = WEBP_METHOD;
    config.quality = WEBP_LOSSLESS_EFFORT;
    let (width, height) = (shot.width as u32, shot.height as u32);
    let bytes = if is_opaque(shot) { rgb_bytes(shot) } else { rgba_bytes(shot) };
    let encoder = if is_opaque(shot) {
        webp::Encoder::from_rgb(&bytes, width, height)
    } else {
        webp::Encoder::from_rgba(&bytes, width, height)
    };
    encoder.encode_advanced(&config).map(|bytes| bytes.to_vec()).map_err(|e| format!("{e:?}"))
}

/// The bytes to write at `path`: lossless WebP for `.webp`, otherwise the PNG already encoded (so an older `.png`
/// shot opened in markup stays PNG).
pub fn bytes_for_path<'a>(shot: &Shot, path: &Path, png: &'a [u8]) -> std::result::Result<Cow<'a, [u8]>, String> {
    if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(SAVED_EXTENSION)) {
        encode_webp(shot).map(Cow::Owned)
    } else {
        Ok(Cow::Borrowed(png))
    }
}

/// A bottom-up 32-bit DIB, the layout `CF_DIB` readers expect.
fn dib_bytes(shot: &Shot) -> Vec<u8> {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: shot.width,
        biHeight: shot.height,
        biPlanes: 1,
        biBitCount: DIB_BITS_PER_PIXEL,
        biCompression: BI_RGB.0,
        biSizeImage: (shot.pixels.len() * size_of::<u32>()) as u32,
        ..Default::default()
    };
    let mut bytes = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + shot.pixels.len() * 4);
    bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(&raw const header as *const u8, size_of::<BITMAPINFOHEADER>()) });
    for row in shot.pixels.chunks_exact(shot.width as usize).rev() {
        for p in row {
            bytes.extend_from_slice(&over_white(*p).to_le_bytes());
        }
    }
    bytes
}

/// A premultiplied pixel composited over white, opaque: most `CF_DIB` readers ignore alpha, so a transparent
/// image pastes as it looked over white (Glimpse's editor always saved over white), while the clipboard's PNG keeps
/// the alpha. An opaque pixel is unchanged.
fn over_white(pixel: u32) -> u32 {
    let [b, g, r, a] = pixel.to_le_bytes();
    let clear = OPAQUE - a;
    // Premultiplied, so each channel is at most `a` and the sum fits; saturating only guards a malformed pixel.
    u32::from_le_bytes([b.saturating_add(clear), g.saturating_add(clear), r.saturating_add(clear), OPAQUE])
}

/// Owns an allocation until SetClipboardData transfers it to Windows.
pub struct GlobalData(HGLOBAL);

impl Drop for GlobalData {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // Nothing can be done about a block Windows won't free; it's ours alone and small.
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }
}

pub fn global_copy(bytes: &[u8]) -> Result<GlobalData> {
    unsafe {
        let handle = GlobalData(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
        let target = GlobalLock(handle.0);
        if target.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target as *mut u8, bytes.len());
        // GlobalUnlock reports an "error" when the lock count reaches zero, which is the expected outcome here.
        let _ = GlobalUnlock(handle.0);
        Ok(handle)
    }
}

/// A failed multi-format write must not leave partial or unprotected clipboard data.
fn replace_contents<E>(
    mut empty: impl FnMut() -> std::result::Result<(), E>,
    fill: impl FnOnce() -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
    empty()?;
    let result = fill();
    if result.is_err() {
        // The fill's error is the one to report; a second failure to empty can't be fixed from here.
        let _ = empty();
    }
    result
}

/// The pause after `delay`: doubled, up to `CLIPBOARD_MAX_DELAY`.
fn next_clipboard_delay(delay: Duration) -> Duration {
    (delay * 2).min(CLIPBOARD_MAX_DELAY)
}

/// The full image path of the program that has the clipboard open, if one does and Windows will say.
fn clipboard_holder() -> Option<String> {
    // SAFETY: Win32 calls with valid out-pointers; the buffer outlives the query, and the process handle is
    // closed before returning.
    unsafe {
        let window = GetOpenClipboardWindow().ok()?;
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; IMAGE_PATH_CAPACITY];
        let mut length = path.len() as u32;
        let queried = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        // The query's result is already in hand; a handle that won't close can't change it.
        let _ = CloseHandle(process);
        queried.ok()?;
        Some(String::from_utf16_lossy(&path[..length as usize]))
    }
}

/// A program's name for the card: its file name without the extension (`stash` for `...\stash.exe`).
fn holder_name(image_path: &str) -> String {
    Path::new(image_path).file_stem().map_or_else(|| image_path.to_owned(), |name| name.to_string_lossy().into_owned())
}

/// Another program may hold the clipboard for a moment, so retry for `CLIPBOARD_WAIT` with growing pauses. The
/// error that comes back names the holder when Windows says who it is.
pub fn with_clipboard(owner: HWND, fill: impl FnOnce() -> Result<()>) -> Result<()> {
    unsafe {
        let started = Instant::now();
        let mut delay = CLIPBOARD_FIRST_DELAY;
        let mut holder = None;
        let mut opened = OpenClipboard(Some(owner));
        while opened.is_err() && started.elapsed() < CLIPBOARD_WAIT {
            // Asked on every try: by the end the holder may already have let go.
            holder = clipboard_holder().or(holder);
            sleep(delay);
            delay = next_clipboard_delay(delay);
            opened = OpenClipboard(Some(owner));
        }
        if let Err(error) = opened {
            holder = clipboard_holder().or(holder);
            crate::log(&format!(
                "clipboard still busy after {} ms: {error}; held by {}",
                started.elapsed().as_millis(),
                holder.as_deref().unwrap_or("an unknown program")
            ));
            let message = match holder.as_deref() {
                Some(path) => format!("Clipboard held by {}", holder_name(path)),
                None => "Clipboard is busy".to_owned(),
            };
            return Err(windows::core::Error::new(error.code(), message));
        }
        let result = replace_contents(|| EmptyClipboard(), fill);
        // The contents are already set (or cleared); a failed close can't change that.
        let _ = CloseClipboard();
        result
    }
}

pub fn put(format: u32, bytes: &[u8]) -> Result<()> {
    put_prepared(format, global_copy(bytes)?)
}

/// Puts `text` on the clipboard as Unicode text (Glimpse's color hex and OCR, the card's Copy text).
pub fn copy_text(owner: HWND, text: &str) -> Result<()> {
    let wide: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    with_clipboard(owner, || put(u32::from(CF_UNICODETEXT.0), &wide))
}

pub fn put_prepared(format: u32, mut data: GlobalData) -> Result<()> {
    unsafe {
        SetClipboardData(format, Some(HANDLE(data.0.0)))?;
    }
    data.0 = HGLOBAL::default();
    Ok(())
}

pub fn copy_image(owner: HWND, shot: &Shot, png: &[u8]) -> Result<()> {
    // Allocate every block before replacing the clipboard, and publish privacy before content.
    let privacy = global_copy(&CLOUD_UPLOAD_NO.to_le_bytes())?;
    let dib = global_copy(&dib_bytes(shot))?;
    let png = global_copy(png)?;
    with_clipboard(owner, || unsafe {
        // Screenshots often hold private things, so they stay off the cloud clipboard.
        put_prepared(RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")), privacy)?;
        put_prepared(u32::from(CF_DIB.0), dib)?;
        put_prepared(RegisterClipboardFormatW(w!("PNG")), png)
    })
}

/// The clipboard's Unicode text, if it holds any, read with `owner` as the clipboard's window (Ctrl+V in a text mark).
pub fn clipboard_text(owner: HWND) -> Option<String> {
    // SAFETY: `owner` is the caller's live window; the clipboard is closed below on every path.
    unsafe { OpenClipboard(Some(owner)) }.ok()?;
    let result = (|| {
        // SAFETY: the clipboard is open; the handle stays the clipboard's (never freed here) and is valid until it closes.
        let handle = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }.ok()?;
        let global = HGLOBAL(handle.0);
        // SAFETY: CF_UNICODETEXT data is a global memory block; a null pointer (a failed lock) is checked next.
        let ptr = unsafe { GlobalLock(global) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: a size query on the block just locked.
        let size = unsafe { GlobalSize(global) } / size_of::<u16>();
        // SAFETY: the clipboard remains open and the block stays locked until the UTF-16 copy is complete, and `size`
        // is the block's own length in whole UTF-16 units.
        let data = unsafe { std::slice::from_raw_parts(ptr, size) };
        let end = data.iter().position(|c| *c == 0).unwrap_or(data.len());
        let text = String::from_utf16_lossy(&data[..end]);
        // SAFETY: pairs the GlobalLock above; `data` is not used after it. It reports an "error" when the lock count
        // reaches zero, which is the expected outcome.
        let _ = unsafe { GlobalUnlock(global) };
        Some(text)
    })();
    // SAFETY: pairs the OpenClipboard above. The text is already copied out, so a failed close can't change it.
    let _ = unsafe { CloseClipboard() };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn partial_clipboard_publication_is_cleared() {
        for fail_at in 0..3 {
            let mut empty_calls = 0;
            let mut published = Vec::new();
            let result = replace_contents(
                || {
                    empty_calls += 1;
                    Ok(())
                },
                || {
                    for format in 0..3 {
                        if format == fail_at {
                            return Err("publication failed");
                        }
                        published.push(format);
                    }
                    Ok(())
                },
            );
            assert_eq!(result, Err("publication failed"));
            assert_eq!(empty_calls, 2);
            assert_eq!(published.len(), fail_at);
        }
    }

    #[test]
    fn clipboard_fill_requires_a_successful_empty() {
        let mut filled = false;
        assert_eq!(
            replace_contents(
                || Err("busy"),
                || {
                    filled = true;
                    Ok(())
                }
            ),
            Err("busy")
        );
        assert!(!filled);
        let mut empty_calls = 0;
        assert_eq!(
            replace_contents(
                || {
                    empty_calls += 1;
                    Ok::<_, ()>(())
                },
                || Ok(())
            ),
            Ok(())
        );
        assert_eq!(empty_calls, 1);
    }

    #[test]
    fn clipboard_waits_double_up_to_a_cap_and_cover_the_budget() {
        let mut delay = CLIPBOARD_FIRST_DELAY;
        let mut total = Duration::ZERO;
        let mut delays = Vec::new();
        while total < CLIPBOARD_WAIT {
            delays.push(delay);
            total += delay;
            delay = next_clipboard_delay(delay);
        }
        assert_eq!(delays[..3], [Duration::from_millis(10), Duration::from_millis(20), Duration::from_millis(40)]);
        assert!(delays.iter().all(|d| *d <= CLIPBOARD_MAX_DELAY));
        assert_eq!(*delays.last().unwrap(), CLIPBOARD_MAX_DELAY);
    }

    #[test]
    fn the_holder_is_named_by_its_program() {
        assert_eq!(holder_name(r"C:\Program Files\Stash\stash.exe"), "stash");
        assert_eq!(holder_name("odd"), "odd");
    }

    #[test]
    fn long_paths_get_the_verbatim_prefix_and_short_ones_are_left_alone() {
        let short = Path::new(r"C:\Shots\a.webp");
        assert_eq!(extended_path(short), short);
        let deep = format!(r"C:\{}\a.webp", ["folder"; 60].join(r"\"));
        assert!(deep.len() > MAX_PATH);
        assert_eq!(extended_path(Path::new(&deep)), Path::new(&format!(r"\\?\{deep}")));
        let share = format!(r"\\server\share\{}\a.webp", ["folder"; 60].join(r"\"));
        assert_eq!(extended_path(Path::new(&share)), Path::new(&format!(r"\\?\UNC\{}", &share[2..])));
        let verbatim = format!(r"\\?\{deep}");
        assert_eq!(extended_path(Path::new(&verbatim)), Path::new(&verbatim));
    }

    #[test]
    fn only_sharing_and_access_errors_are_retried() {
        assert!(is_transient_move_error(&ERROR_SHARING_VIOLATION.to_hresult().into()));
        assert!(is_transient_move_error(&ERROR_ACCESS_DENIED.to_hresult().into()));
        assert!(!is_transient_move_error(&windows::Win32::Foundation::ERROR_DISK_FULL.to_hresult().into()));
        assert!(!is_transient_move_error(&E_FAIL.into()));
    }

    #[test]
    fn refused_replace_fills_only_a_reserved_file_and_cleans_up() {
        let dir = env::temp_dir().join(format!("glimpse-refused-replace-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.webp");
        for code in [ERROR_ACCESS_DENIED, ERROR_NOT_SUPPORTED, ERROR_INVALID_FUNCTION] {
            fs::write(&path, b"").unwrap();
            atomic_save_using(&path, b"webp", |from, to| {
                replace_reserved(from, to, b"webp", |_, _| Err(code.to_hresult().into()))
            })
            .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"webp");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "temporary file removed");
        }
        fs::write(&path, b"").unwrap();
        let disk_full = windows::Win32::Foundation::ERROR_DISK_FULL;
        assert!(replace_reserved(&path, &path, b"webp", |_, _| Err(disk_full.to_hresult().into())).is_err());
        assert!(fs::read(&path).unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        assert!(replace_reserved(&path, &path, b"webp", |_, _| Err(ERROR_NOT_SUPPORTED.to_hresult().into())).is_err());
        assert!(!path.exists(), "fallback does not create a missing reservation");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dib_is_bottom_up_after_its_header() {
        let shot = Shot { width: 1, height: 2, pixels: vec![0xFF00_0001, 0xFF00_0002] };
        let d = dib_bytes(&shot);
        assert_eq!(d.len(), size_of::<BITMAPINFOHEADER>() + 8);
        assert_eq!(d[size_of::<BITMAPINFOHEADER>()], 2);
    }

    /// A 2x1 shot with transparency, premultiplied as Direct2D draws it: opaque red, then green at half alpha
    /// (0x80 alpha, so a straight 0xFF green is stored as 0x80).
    fn translucent_shot() -> Shot {
        Shot { width: 2, height: 1, pixels: vec![0xFFFF_0000, 0x8000_8000] }
    }
    /// The same two pixels as straight RGBA.
    const TRANSLUCENT_RGBA: [u8; 8] = [0xFF, 0, 0, 0xFF, 0, 0xFF, 0, 0x80];

    #[test]
    fn a_shot_with_transparency_saves_straight_rgba_in_png_and_webp() {
        let shot = translucent_shot();
        let png = encode_png(&shot).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut rgba = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut rgba).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(&rgba[..info.buffer_size()], &TRANSLUCENT_RGBA);
        let webp = encode_webp(&shot).unwrap();
        let decoded = webp::Decoder::new(&webp).decode().expect("valid WebP");
        assert!(decoded.is_alpha());
        assert_eq!(&decoded[..], &TRANSLUCENT_RGBA, "lossless means exact");
    }

    #[test]
    fn the_clipboard_dib_shows_transparency_over_white_and_leaves_opaque_pixels_alone() {
        let d = dib_bytes(&translucent_shot());
        let header = size_of::<BITMAPINFOHEADER>();
        // One row: red unchanged, then half green over white (BGRA).
        assert_eq!(&d[header..], &[0, 0, 0xFF, 0xFF, 0x7F, 0xFF, 0x7F, 0xFF]);
        assert_eq!(over_white(0xFF11_2233), 0xFF11_2233);
        assert_eq!(over_white(0), 0xFFFF_FFFF);
    }

    #[test]
    fn png_decodes_to_the_shot_colors() {
        // BGRA as stored in a Shot (0xAARRGGBB), with an odd width to catch row-stride mistakes.
        let pixels = vec![0xFF11_2233, 0xFF44_5566, 0xFF77_8899, 0xFFAA_BBCC, 0xFFDD_EEFF, 0xFF00_0000];
        let shot = Shot { width: 3, height: 2, pixels: pixels.clone() };
        let png = encode_png(&shot).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut rgb = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut rgb).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (3, 2, png::ColorType::Rgb));
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| {
                let [b, g, r, _] = p.to_le_bytes();
                [r, g, b]
            })
            .collect();
        assert_eq!(&rgb[..info.buffer_size()], &expected[..]);
    }

    #[test]
    fn webp_round_trips_pixel_exact_and_follows_the_path_extension() {
        let pixels = vec![0xFF11_2233, 0xFF44_5566, 0xFF77_8899, 0xFFAA_BBCC, 0xFFDD_EEFF, 0xFF00_0000];
        let shot = Shot { width: 3, height: 2, pixels: pixels.clone() };
        let png = encode_png(&shot).unwrap();
        let bytes = bytes_for_path(&shot, Path::new(r"C:\Shots\a.WEBP"), &png).unwrap();
        let decoded = webp::Decoder::new(&bytes).decode().expect("valid WebP");
        assert_eq!((decoded.width(), decoded.height()), (3, 2));
        let expected: Vec<u8> = pixels
            .iter()
            .flat_map(|p| {
                let [b, g, r, _] = p.to_le_bytes();
                [r, g, b]
            })
            .collect();
        assert!(!decoded.is_alpha());
        assert_eq!(&decoded[..], &expected[..], "lossless means exact");
        let old = bytes_for_path(&shot, Path::new(r"C:\Shots\old.png"), &png).unwrap();
        assert_eq!(&old[..], &png[..]);
    }

    #[test]
    fn save_new_never_replaces_a_file_and_takes_the_next_free_name() {
        let dir = env::temp_dir().join(format!("glimpse-save-new-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let names: Vec<PathBuf> = ["shot.webp", "shot-2.webp", "shot-3.webp"].iter().map(|name| dir.join(name)).collect();
        fs::write(&names[0], b"someone else's").unwrap();
        assert_eq!(save_new(&names, b"mine").unwrap(), names[1]);
        assert_eq!(fs::read(&names[0]).unwrap(), b"someone else's");
        assert_eq!(fs::read(&names[1]).unwrap(), b"mine");
        fs::write(&names[2], b"").unwrap();
        assert!(save_new(&names, b"again").is_err(), "every name taken, an empty file included");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3, "no temp file is left behind");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_save_replaces_output_and_preserves_colliding_temp_files() {
        let dir = env::temp_dir().join(format!("glimpse-atomic-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let output = dir.join("output.png");
        let temp = dir.join(format!(".output.png.{}.tmp", std::process::id()));
        fs::write(&output, b"old").unwrap();
        atomic_save(&output, b"new").unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert!(!temp.exists());
        fs::write(&temp, b"someone else's file").unwrap();
        assert!(atomic_save(&output, b"replacement").is_err());
        assert_eq!(fs::read(&temp).unwrap(), b"someone else's file");
        assert_eq!(fs::read(&output).unwrap(), b"new");
        fs::remove_file(&temp).unwrap();
        fs::remove_file(&output).unwrap();
        fs::create_dir(&output).unwrap();
        assert!(atomic_save(&output, b"replacement").is_err());
        assert!(!temp.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
