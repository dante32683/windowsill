//! The cursors the viewers set themselves: the arrow, the link hand, the grab hand for panning, the I-beam over the
//! find box's query, and, for the card's markup edit mode, the cross and the move and resize shapes (Windows' own).
//! Windows ships
//! no grab hand, so the open hand and the closed fist are this crate's own (`assets/grab.cur`, `grabbing.cur`,
//! drawn by `tools/cursors/make_grab_cursors.py`), loaded once per thread at the size Windows is showing its own
//! arrow: the user's pointer size times the display scale (`pointer_size`), since the arrow's own bitmap reports
//! the legacy 32 pixels whatever the pointer size. They follow the arrow's color too: the files hold a dark hand
//! with a white rim, shown when the user's arrow is dark, and a light arrow (Windows' default) gets the same hand
//! with its colors inverted, a white glove with a dark outline. A cursor scheme or pointer size changed while the app
//! runs is picked up the next time the app starts.
//!
//! A window gets `WM_SETCURSOR` before every pointer move and must answer it with the same cursor, or the cursor
//! flickers between the window class's arrow and the one set here. `current` is what the host answers with
//! (the preview card's `window.rs`), and `forget` is for when the pointer leaves the content.
//!
//! The viewers set their cursor whenever they draw, not only on a move (a zoom that makes the picture pannable
//! turns the arrow into the grab hand). A host that shows its own cursor over the content, the card's Markup tools,
//! `hold`s it instead: while held, the viewers' `set` shows the held shape. Setting it on each move alone lost to
//! the redraw each stroke's move makes, so the arrow came back for the whole stroke (hand check, 2026-11-23).

use std::cell::{Cell, OnceCell};
use windows::{
    Win32::{
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits,
            GetObjectW, HBITMAP,
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        UI::HiDpi::GetDpiForSystem,
        UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, GetIconInfo, HCURSOR, HICON, ICONINFO, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM,
            IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, LR_DEFAULTCOLOR, LoadCursorW, SetCursor,
        },
    },
    core::{HSTRING, PCWSTR},
};

static GRAB: &[u8] = include_bytes!("../assets/grab.cur");
static GRABBING: &[u8] = include_bytes!("../assets/grabbing.cur");

/// The size of Windows' standard cursors at 100% scale and the default pointer size, in pixels.
const STANDARD_SIZE: u32 = 32;
/// A .cur file: a 6-byte header whose last two bytes count the images, then one 16-byte entry per image.
const CUR_HEADER: usize = 6;
const CUR_ENTRY: usize = 16;
/// The version `CreateIconFromResourceEx` requires for icon and cursor data (the Windows 3.x format, the only one).
const ICON_FORMAT_VERSION: u32 = 0x0003_0000;
/// A cursor image starts with a 40-byte BITMAPINFOHEADER; its 32-bit pixels (blue, green, red, alpha) follow.
const DIB_HEADER: usize = 40;
const BGRA_BYTES_PER_PIXEL: usize = 4;
/// An arrow whose opaque pixels average brighter than this (of 255) counts as light.
const LIGHT_ABOVE: u64 = 127;
/// Where Windows keeps the pointer size chosen in Settings > Accessibility > Mouse pointer and touch, in pixels at
/// 100% scale (32, the default, is the smallest). Windows draws its cursors at this size times the scale.
const CURSORS_KEY: &str = r"Control Panel\Cursors";
const CURSOR_BASE_SIZE: &str = "CursorBaseSize";
/// The DPI of 100% scale.
const BASE_DPI: u32 = 96;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Arrow,
    /// The pointing hand, over a link that a click opens.
    Link,
    /// The open hand: the view can be panned.
    Grab,
    /// The closed hand: it is being panned.
    Grabbing,
    /// Windows' crosshair, for drawing (the preview card's edit mode).
    Cross,
    /// The text cursor, over a text field's text (the find box's query), as over Scout's and Stash's search boxes.
    IBeam,
    /// The four-way arrow, over a mark that moves.
    Move,
    /// The resize arrows: top-left to bottom-right, top-right to bottom-left, up and down, left and right.
    SizeNwse,
    SizeNesw,
    SizeNs,
    SizeWe,
}

/// One image in a .cur file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    /// Width and height in pixels (the images are square).
    size: u32,
    hot: (u16, u16),
    /// Where the image's bitmap is in the file.
    offset: usize,
    len: usize,
}

/// The images in a .cur file. None if the file is cut short or isn't one.
fn entries(file: &[u8]) -> Option<Vec<Entry>> {
    let word = |at: usize| Some(u16::from_le_bytes(file.get(at..at + 2)?.try_into().ok()?));
    let long = |at: usize| Some(u32::from_le_bytes(file.get(at..at + 4)?.try_into().ok()?) as usize);
    let count = usize::from(word(4)?);
    (0..count)
        .map(|i| {
            let at = CUR_HEADER + i * CUR_ENTRY;
            // A width byte of zero means 256.
            let size = match *file.get(at)? {
                0 => 256,
                width => u32::from(width),
            };
            let entry = Entry { size, hot: (word(at + 4)?, word(at + 6)?), len: long(at + 8)?, offset: long(at + 12)? };
            file.get(entry.offset..entry.offset.checked_add(entry.len)?).map(|_| entry)
        })
        .collect()
}

/// The image to show at `want` pixels: the smallest one at least that big, or the biggest there is.
fn pick(entries: &[Entry], want: u32) -> Option<Entry> {
    entries.iter().copied().filter(|e| e.size >= want).min_by_key(|e| e.size).or(entries.iter().copied().max_by_key(|e| e.size))
}

/// What the hands copy from Windows' own arrow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Arrow {
    /// Its size in pixels: the monitor scale times the user's pointer size.
    size: u32,
    /// True for a light arrow with a dark outline (Windows' default), false for a dark one.
    light: bool,
}

/// Windows' default arrow, for when the real one can't be read.
const DEFAULT_ARROW: Arrow = Arrow { size: STANDARD_SIZE, light: true };

/// True if BGRA pixels are light on average, each weighted by its alpha, so the arrow's body outweighs its thin
/// outline. An image with no alpha at all (an old two-color cursor) reads as light, like Windows' default.
fn is_light(bgra: &[u8]) -> bool {
    let (mut light, mut weight) = (0u64, 0u64);
    for pixel in bgra.as_chunks::<BGRA_BYTES_PER_PIXEL>().0 {
        let alpha = u64::from(pixel[3]);
        light += alpha * (u64::from(pixel[0]) + u64::from(pixel[1]) + u64::from(pixel[2])) / 3;
        weight += alpha;
    }
    weight == 0 || light / weight > LIGHT_ABOVE
}

/// The pixels of a cursor's color bitmap, `width` by `height`, as BGRA. None if Windows won't hand them over.
fn color_pixels(color: HBITMAP, width: i32, height: i32) -> Option<Vec<u8>> {
    let mut pixels = vec![0u8; width as usize * height as usize * BGRA_BYTES_PER_PIXEL];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `pixels` has room for `height` rows of 32-bit pixels, which is what `info` asks for; the memory
    // device context is made and deleted here.
    let rows = unsafe {
        let dc = CreateCompatibleDC(None);
        let rows = GetDIBits(dc, color, 0, height as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        rows
    };
    (rows == height).then_some(pixels)
}

/// Reads the size and lightness of the arrow Windows is showing.
fn system_arrow() -> Arrow {
    // SAFETY: the stock arrow is a shared handle; GetIconInfo fills `info` and hands over two bitmaps, which are
    // deleted here; GetObjectW writes one BITMAP of the size given.
    unsafe {
        let Ok(arrow) = LoadCursorW(None, IDC_ARROW) else { return DEFAULT_ARROW };
        let mut info = ICONINFO::default();
        if GetIconInfo(HICON(arrow.0), &mut info).is_err() {
            return DEFAULT_ARROW;
        }
        let mut bitmap = BITMAP::default();
        let read = GetObjectW(info.hbmMask.into(), size_of::<BITMAP>() as i32, Some((&raw mut bitmap).cast()));
        let sized = read != 0 && bitmap.bmWidth > 0;
        // A two-color cursor has no color bitmap; it stays the default, light.
        let light = if sized && !info.hbmColor.is_invalid() {
            color_pixels(info.hbmColor, bitmap.bmWidth, bitmap.bmWidth).is_none_or(|pixels| is_light(&pixels))
        } else {
            DEFAULT_ARROW.light
        };
        // Cleanup of two GDI bitmaps this call was handed; nothing to do if it fails.
        let _ = DeleteObject(info.hbmColor.into());
        let _ = DeleteObject(info.hbmMask.into());
        Arrow { size: if sized { bitmap.bmWidth as u32 } else { STANDARD_SIZE }, light }
    }
}

/// The size in pixels Windows draws its own cursors at: the user's pointer size times the system DPI's scale. None
/// if the setting can't be read. A shared cursor from `LoadCursorW` reports 32 pixels (40 at 125%) whatever the
/// pointer size, so without this a larger pointer got a hand about half its size. The system DPI is the main
/// display's; a second monitor at another scale gets the main display's size, as Windows' own legacy cursors do.
fn pointer_size() -> Option<u32> {
    let mut base = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: `base` is a DWORD-sized buffer and `bytes` is its size, as RRF_RT_REG_DWORD requires.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(CURSORS_KEY),
            &HSTRING::from(CURSOR_BASE_SIZE),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut base).cast()),
            Some(&mut bytes),
        )
        .ok()
        .ok()?;
    }
    // SAFETY: no preconditions.
    let dpi = unsafe { GetDpiForSystem() };
    (base > 0).then(|| base * dpi / BASE_DPI)
}

/// Turns the dark hand in a cursor image into the light one: every color inverted, the alpha kept.
fn invert_colors(image: &mut [u8], size: u32) {
    let pixels = (size * size) as usize * BGRA_BYTES_PER_PIXEL;
    let Some(colors) = image.get_mut(DIB_HEADER..DIB_HEADER + pixels) else { return };
    for pixel in colors.as_chunks_mut::<BGRA_BYTES_PER_PIXEL>().0 {
        for channel in &mut pixel[..3] {
            *channel = u8::MAX - *channel;
        }
    }
}

/// Makes a cursor of about `arrow.size` pixels from a .cur file, light or dark as the arrow is.
fn load(file: &[u8], arrow: Arrow) -> Option<HCURSOR> {
    let entry = pick(&entries(file)?, arrow.size)?;
    // Cursor resource data is the hot spot, then the bitmap as the file has it.
    let mut data = Vec::with_capacity(4 + entry.len);
    data.extend_from_slice(&entry.hot.0.to_le_bytes());
    data.extend_from_slice(&entry.hot.1.to_le_bytes());
    data.extend_from_slice(&file[entry.offset..entry.offset + entry.len]);
    if arrow.light {
        // Past the 4-byte hot spot.
        invert_colors(&mut data[4..], entry.size);
    }
    let size = entry.size as i32;
    // SAFETY: `data` is a whole cursor resource (checked by `entries`), read only during the call. The cursor
    // lives as long as the thread, so it is never destroyed.
    let icon = unsafe { CreateIconFromResourceEx(&data, false, ICON_FORMAT_VERSION, size, size, LR_DEFAULTCOLOR) };
    icon.ok().map(|icon| HCURSOR(icon.0))
}

thread_local! {
    static HANDS: OnceCell<(Option<HCURSOR>, Option<HCURSOR>)> = const { OnceCell::new() };
    /// The cursor last set, until `forget`.
    static CURRENT: Cell<Option<HCURSOR>> = const { Cell::new(None) };
    /// The host's cursor over the content, which wins over the content's own until `hold(None)` or `forget`.
    static HELD: Cell<Option<Shape>> = const { Cell::new(None) };
}

/// Sets the cursor, or the held one while a host holds its own (`hold`). Call it only while the pointer is over the
/// content that wants it.
pub fn set(shape: Shape) {
    show(HELD.get().unwrap_or(shape));
}

/// Holds `shape` over the content, shown now and whatever the content sets meanwhile; None lets the content's own
/// cursor show again from its next `set`.
pub fn hold(shape: Option<Shape>) {
    HELD.set(shape);
    if let Some(shape) = shape {
        show(shape);
    }
}

fn show(shape: Shape) {
    // SAFETY: loading and setting stock or owned cursors has no preconditions beyond the UI thread.
    unsafe {
        let stock = |id: PCWSTR| LoadCursorW(None, id).ok();
        let cursor = match shape {
            Shape::Arrow => stock(IDC_ARROW),
            Shape::Link => stock(IDC_HAND),
            Shape::Cross => stock(IDC_CROSS),
            Shape::IBeam => stock(IDC_IBEAM),
            Shape::Move => stock(IDC_SIZEALL),
            Shape::SizeNwse => stock(IDC_SIZENWSE),
            Shape::SizeNesw => stock(IDC_SIZENESW),
            Shape::SizeNs => stock(IDC_SIZENS),
            Shape::SizeWe => stock(IDC_SIZEWE),
            Shape::Grab | Shape::Grabbing => {
                let (open, closed) = HANDS.with(|hands| {
                    *hands.get_or_init(|| {
                        let measured = system_arrow();
                        let arrow = Arrow { size: measured.size.max(pointer_size().unwrap_or(0)), ..measured };
                        (load(GRAB, arrow), load(GRABBING, arrow))
                    })
                });
                // The four-way move arrow stands in if Windows refuses the cursor.
                (if shape == Shape::Grab { open } else { closed }).or_else(|| stock(IDC_SIZEALL))
            }
        };
        if let Some(cursor) = cursor {
            CURRENT.set(Some(cursor));
            SetCursor(Some(cursor));
        }
    }
}

/// The cursor the content last set on this thread, for the host's answer to `WM_SETCURSOR` over the content.
/// None when it has set none since `forget`: the host's own cursor applies.
pub fn current() -> Option<HCURSOR> {
    CURRENT.get()
}

/// Drops the content's cursor: the pointer left the content, or the content was replaced.
pub fn forget() {
    CURRENT.set(None);
    HELD.set(None);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock(id: PCWSTR) -> Option<HCURSOR> {
        // SAFETY: loading a stock cursor has no preconditions.
        unsafe { LoadCursorW(None, id) }.ok()
    }

    #[test]
    fn a_held_cursor_wins_over_the_contents_until_released() {
        forget();
        hold(Some(Shape::Cross));
        // The picture redraws and asks for its arrow, as every stroke's move makes it do.
        set(Shape::Arrow);
        assert_eq!(current(), stock(IDC_CROSS));
        hold(None);
        set(Shape::Arrow);
        assert_eq!(current(), stock(IDC_ARROW));
        hold(Some(Shape::Cross));
        forget();
        set(Shape::Arrow);
        assert_eq!(current(), stock(IDC_ARROW), "leaving the content releases the hold");
    }

    #[test]
    fn both_cursor_files_hold_every_size_with_the_hot_spot_in_the_middle() {
        for file in [GRAB, GRABBING] {
            let entries = entries(file).expect("a whole .cur file");
            let sizes: Vec<u32> = entries.iter().map(|e| e.size).collect();
            assert_eq!(sizes, [32, 48, 64, 96]);
            for e in &entries {
                assert_eq!(e.hot, ((e.size / 2) as u16, (e.size / 2) as u16));
                // A 40-byte header, 32-bit pixels at twice the height's worth of rows minus the mask, and the mask.
                assert!(e.len > (e.size * e.size * 4) as usize);
            }
        }
    }

    #[test]
    fn the_image_picked_is_the_smallest_one_big_enough() {
        let entries = entries(GRAB).unwrap();
        assert_eq!(pick(&entries, 32).unwrap().size, 32);
        assert_eq!(pick(&entries, 33).unwrap().size, 48);
        assert_eq!(pick(&entries, 48).unwrap().size, 48);
        assert_eq!(pick(&entries, 200).unwrap().size, 96, "past the largest, the largest");
        assert_eq!(pick(&[], 32), None);
    }

    #[test]
    fn a_cut_or_foreign_file_is_refused() {
        assert_eq!(entries(&GRAB[..3]), None);
        assert_eq!(entries(&GRAB[..CUR_HEADER + CUR_ENTRY * 4 + 10]), None, "its images are missing");
    }

    #[test]
    fn windows_takes_every_size_of_both_cursors_dark_and_light() {
        for file in [GRAB, GRABBING] {
            for size in [32, 48, 64, 96] {
                for light in [false, true] {
                    assert!(load(file, Arrow { size, light }).is_some(), "{size} px, light {light}");
                }
            }
        }
        assert!(system_arrow().size >= STANDARD_SIZE);
        assert!(pointer_size().is_none_or(|size| size >= STANDARD_SIZE), "a pointer size is never below the default");
    }

    #[test]
    fn the_hand_takes_the_color_of_the_arrows_body() {
        // A white body under a thin black outline, as Windows' default arrow; then the reverse; then one without alpha.
        let (white, black, clear) = ([255, 255, 255, 255], [0, 0, 0, 255], [0, 0, 0, 0]);
        assert!(is_light(&[white, white, white, black, clear].concat()));
        assert!(!is_light(&[black, black, black, white, clear].concat()));
        assert!(is_light(&[clear, clear].concat()));
    }

    #[test]
    fn inverting_swaps_black_and_white_and_keeps_the_alpha() {
        let mut image = vec![7u8; DIB_HEADER];
        image.extend_from_slice(&[0, 0, 0, 255, 255, 255, 255, 128, 10, 20, 30, 0, 1, 2, 3, 4]);
        // Trailing mask bytes must be left alone.
        image.extend_from_slice(&[9, 9]);
        invert_colors(&mut image, 2);
        assert_eq!(&image[..DIB_HEADER], &[7u8; DIB_HEADER]);
        assert_eq!(&image[DIB_HEADER..], &[255, 255, 255, 255, 0, 0, 0, 128, 245, 235, 225, 0, 254, 253, 252, 4, 9, 9]);
    }
}
