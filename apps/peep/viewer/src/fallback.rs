//! The card for anything else: the file's large icon, its name, type and size, and an Open button.
//! Folders show their shell type without enumerating their contents.

use crate::{Click, Content, Gfx, Size, gfx, pointer::Press, style};
use std::path::Path;
use style::{FALLBACK_BUTTON_H as BUTTON_H, FALLBACK_BUTTON_W as BUTTON_W, FALLBACK_ICON as ICON};
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::{
            Direct2D::{
                D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT, ID2D1Bitmap1,
                ID2D1Device, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_LINE_SPACING_METHOD_UNIFORM,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
                DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_EMERGENCY_BREAK, DWRITE_WORD_WRAPPING_NO_WRAP,
                IDWriteTextFormat,
            },
            Gdi::{DeleteObject, HPALETTE},
            Imaging::{IWICBitmap, WICBitmapUsePremultipliedAlpha},
        },
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON, SHGFI_TYPENAME,
            SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SIIGBF_ICONONLY,
        },
        UI::WindowsAndMessaging::DestroyIcon,
    },
    core::{HSTRING, Result},
};
use windows_numerics::Vector2;

/// Room left below the name's last line, so rounding in DirectWrite's sum of line heights can't drop that line.
const NAME_BOX_SLACK: f32 = 0.5;
/// A name too long for its lines is cut in the middle so its end stays, as Explorer and Quick Look do: the
/// extension and this many characters before it, or the last `NAME_TAIL_BARE` characters of a name without one.
const NAME_TAIL_STEM: usize = 6;
const NAME_TAIL_BARE: usize = 8;

pub struct Fallback {
    icon: Option<IWICBitmap>,
    /// The icon as a bitmap of the Direct2D device it was made on: a card that moves to another device (to the GPU,
    /// or back after a failed first frame there) gets it made again there.
    bitmap: Option<(ID2D1Bitmap1, ID2D1Device)>,
    name: String,
    detail: String,
    name_format: Option<IDWriteTextFormat>,
    detail_format: Option<IDWriteTextFormat>,
    /// How many lines the name took at the last draw, which sets where the detail line and the button go.
    name_lines: u32,
    /// The name as drawn at a width (its bits), cut in the middle when it needs more lines than it gets.
    shown_name: Option<(u32, String)>,
    hover: bool,
    press: Press<()>,
}

/// The shell's icon for `path`, `pixels` square.
fn icon(gfx: &Gfx, path: &Path, pixels: i32) -> Result<IWICBitmap> {
    if crate::waiting::is_network(path) {
        // A disconnected share can block shell binding too. Ask only for the extension's association icon.
        let mut info = SHFILEINFOW::default();
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        let name = HSTRING::from(format!("file.{extension}"));
        unsafe {
            let ok = SHGetFileInfoW(
                &name,
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
                Some(&mut info),
                size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_USEFILEATTRIBUTES,
            );
            if ok == 0 {
                return Err(windows::core::Error::from_thread());
            }
            let bitmap = gfx.wic.CreateBitmapFromHICON(info.hIcon);
            let _ = DestroyIcon(info.hIcon);
            return bitmap;
        }
    }
    unsafe {
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)?;
        let hbitmap = item.GetImage(SIZE { cx: pixels, cy: pixels }, SIIGBF_ICONONLY)?;
        let bitmap = gfx.wic.CreateBitmapFromHBITMAP(hbitmap, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
        // The WIC bitmap owns its copy; deletion is best effort during native handle cleanup.
        let _ = DeleteObject(hbitmap.into());
        bitmap
    }
}

/// The shell's icon for `path` as a bitmap for `dc`'s device, `pixels` square. The host draws it small, in the
/// name strip.
pub fn shell_icon_bitmap(gfx: &Gfx, dc: &ID2D1DeviceContext, path: &Path, pixels: i32) -> Result<ID2D1Bitmap1> {
    let icon = icon(gfx, path, pixels)?;
    unsafe { dc.CreateBitmapFromWicBitmap(&icon, None) }
}

fn type_name(path: &Path) -> String {
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path.as_os_str()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME,
        )
    };
    if ok == 0 {
        return String::new();
    }
    let len = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
    String::from_utf16_lossy(&info.szTypeName[..len])
}

fn detail(path: &Path) -> String {
    let kind = type_name(path);
    if path.is_dir() {
        return if kind.is_empty() { "Folder".into() } else { kind };
    }
    let size = std::fs::metadata(path).map(|m| gfx::bytes(m.len())).unwrap_or_default();
    match (kind.is_empty(), size.is_empty()) {
        (false, false) => format!("{kind} \u{00B7} {size}"),
        (true, _) => size,
        (false, true) => kind,
    }
}

impl Fallback {
    pub fn new(gfx: &Gfx, path: &Path) -> Fallback {
        Self::with_reason(gfx, path, None)
    }

    pub fn with_reason(gfx: &Gfx, path: &Path, reason: Option<&str>) -> Fallback {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        Fallback {
            icon: icon(gfx, path, style::FALLBACK_ICON_PIXELS).ok(),
            bitmap: None,
            name,
            detail: reason.map(str::to_owned).unwrap_or_else(|| detail(path)),
            name_format: None,
            detail_format: None,
            name_lines: 1,
            shown_name: None,
            hover: false,
            press: Press::default(),
        }
    }

    fn button(&self, size: Size) -> (f32, f32, f32, f32) {
        let top = top(size, self.name_lines) + ICON + text_h(self.name_lines);
        ((size.w - BUTTON_W) / 2.0, top, BUTTON_W, BUTTON_H)
    }
}

/// Where the end a cut name keeps starts, in characters: `NAME_TAIL_STEM` before the extension's dot, or
/// `NAME_TAIL_BARE` from the end without an extension (a leading dot, as in ".gitignore", is not one).
fn tail_start(name: &str) -> usize {
    let count = name.chars().count();
    match name.rfind('.').filter(|&at| at > 0) {
        Some(at) => name[..at].chars().count().saturating_sub(NAME_TAIL_STEM),
        None => count.saturating_sub(NAME_TAIL_BARE),
    }
}

/// `name` with its middle cut to an ellipsis: its first `head` characters, then its end from `tail_start`.
fn cut_middle(name: &str, head: usize) -> String {
    let tail = tail_start(name);
    let mut cut: String = name.chars().take(head.min(tail)).collect();
    cut.push('\u{2026}');
    cut.extend(name.chars().skip(tail));
    cut
}

/// `name` as it fits: whole when `fits` says so, else cut in the middle (`cut_middle`) with the longest start that
/// fits, found by halving. Shared by the icon card's big name and the card's title row, so one name is cut one way.
pub fn fit_middle(name: &str, mut fits: impl FnMut(&str) -> Result<bool>) -> Result<String> {
    if fits(name)? {
        return Ok(name.to_owned());
    }
    // `fits` holds at 0 (an ellipsis and the end alone) and fails past `tail_start` (the whole name).
    let (mut fit, mut over) = (0, tail_start(name) + 1);
    while over - fit > 1 {
        let mid = (fit + over) / 2;
        if fits(&cut_middle(name, mid))? {
            fit = mid;
        } else {
            over = mid;
        }
    }
    Ok(cut_middle(name, fit))
}

/// How many of the name's `line_count` wrapped lines show: at least one, at most `FALLBACK_NAME_LINES` (the
/// last of those ends in an ellipsis when more were cut).
fn shown_lines(line_count: u32) -> u32 {
    line_count.clamp(1, style::FALLBACK_NAME_LINES)
}

/// The height of the text between the icon and the button: the gap, the name's `lines`, the detail line, and the
/// gap before the button.
fn text_h(lines: u32) -> f32 {
    style::FALLBACK_NAME_GAP
        + lines as f32 * style::FALLBACK_NAME_LINE_H
        + style::FALLBACK_DETAIL_GAP
        + style::FALLBACK_DETAIL_H
        + style::FALLBACK_BUTTON_GAP
}

/// The icon's top: the icon, the text (with a name of `lines`), and the button sit together in the middle.
fn top(size: Size, lines: u32) -> f32 {
    ((size.h - (ICON + text_h(lines) + BUTTON_H)) / 2.0).max(style::FALLBACK_MIN_TOP)
}

impl Content for Fallback {
    fn set_name(&mut self, name: &str) {
        self.name = name.to_owned();
        self.shown_name = None;
    }

    fn fit(&self, room: Size, _scale: f32) -> Size {
        Size { w: style::FALLBACK_W.min(room.w), h: style::FALLBACK_H.min(room.h) }
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        unsafe {
            if self.name_format.is_none() {
                let f = gfx.format(style::UI_FONT_SEMIBOLD, style::FALLBACK_NAME_SIZE, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
                f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                // Wraps at spaces, and inside a long run with none, then trims what doesn't fit the lines.
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
                f.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, style::FALLBACK_NAME_LINE_H, style::FALLBACK_NAME_BASELINE)?;
                let trimming =
                    DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&f)?;
                f.SetTrimming(&trimming, &ellipsis)?;
                self.name_format = Some(f);
                let d = gfx.format(style::UI_FONT, style::FALLBACK_DETAIL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
                d.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                d.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                d.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                self.detail_format = Some(d);
            }
            // The name's lines decide the rest of the stack, so it is laid out first.
            let margin = style::FALLBACK_MARGIN;
            let name_format = self.name_format.as_ref().unwrap();
            let name_w = (size.w - 2.0 * margin).max(style::MIN_TEXT_LAYOUT_W);
            let name_h = style::FALLBACK_NAME_LINES as f32 * style::FALLBACK_NAME_LINE_H + NAME_BOX_SLACK;
            let lines = |text: &str| -> Result<u32> {
                let mut metrics = DWRITE_TEXT_METRICS::default();
                gfx.layout(text, name_format, name_w, name_h)?.GetMetrics(&mut metrics)?;
                Ok(metrics.lineCount)
            };
            if self.shown_name.as_ref().is_none_or(|(w, _)| *w != name_w.to_bits()) {
                let shown = fit_middle(&self.name, |text| Ok(lines(text)? <= style::FALLBACK_NAME_LINES))?;
                self.shown_name = Some((name_w.to_bits(), shown));
            }
            let shown = self.shown_name.as_ref().map_or(self.name.as_str(), |(_, text)| text.as_str());
            let name = gfx.layout(shown, name_format, name_w, name_h)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            name.GetMetrics(&mut metrics)?;
            self.name_lines = shown_lines(metrics.lineCount);
            let top = top(size, self.name_lines);
            if self.bitmap.as_ref().is_some_and(|(_, device)| *device != gfx.d2d) {
                self.bitmap = None;
            }
            if self.bitmap.is_none()
                && let Some(icon) = &self.icon
            {
                self.bitmap = Some((dc.CreateBitmapFromWicBitmap(icon, None)?, gfx.d2d.clone()));
            }
            if let Some((bitmap, _)) = &self.bitmap {
                let x = (size.w - ICON) / 2.0;
                let dest = gfx::rect(x, top, x + ICON, top + ICON);
                dc.DrawBitmap(bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
            let name_top = top + ICON + style::FALLBACK_NAME_GAP;
            let ink = gfx::brush(dc, style::TEXT)?;
            dc.DrawTextLayout(Vector2 { X: margin, Y: name_top }, &name, &ink, D2D1_DRAW_TEXT_OPTIONS_CLIP);
            let detail_format = self.detail_format.as_ref().unwrap();
            let detail_top = name_top + self.name_lines as f32 * style::FALLBACK_NAME_LINE_H + style::FALLBACK_DETAIL_GAP;
            gfx::text(
                dc,
                &self.detail,
                detail_format,
                gfx::rect(margin, detail_top, size.w - margin, detail_top + style::FALLBACK_DETAIL_H),
                style::TEXT_DIM,
            )?;

            let (bx, by, bw, bh) = self.button(size);
            let fill = gfx::brush(
                dc,
                if self.press.active(self.hover.then_some(())) {
                    style::RAISED_PRESSED
                } else if self.hover {
                    style::RAISED_HOVER
                } else {
                    style::RAISED
                },
            )?;
            let shape = D2D1_ROUNDED_RECT {
                rect: gfx::rect(bx, by, bx + bw, by + bh),
                radiusX: sill::shape::CONTROL_RADIUS,
                radiusY: sill::shape::CONTROL_RADIUS,
            };
            dc.FillRoundedRectangle(&shape, &fill);
            gfx::text(dc, "Open", detail_format, shape.rect, style::TEXT)?;
        }
        Ok(())
    }

    fn click(&mut self, x: f32, y: f32, size: Size) -> Click {
        let (bx, by, bw, bh) = self.button(size);
        if x >= bx && x < bx + bw && y >= by && y < by + bh { Click::Open } else { Click::None }
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        self.hover(Some((x, y)), size);
        let target = (self.click(x, y, size) == Click::Open).then_some(());
        self.press.down(target)
    }
    fn pointer_up(&mut self, x: f32, y: f32, size: Size) -> Click {
        let target = (self.click(x, y, size) == Click::Open).then_some(());
        if self.press.up(target).is_some() { Click::Open } else { Click::Redraw }
    }
    fn cancel_pointer(&mut self) -> bool {
        self.press.cancel()
    }
    fn double_click(&self, x: f32, y: f32, size: Size) -> bool {
        let (bx, by, bw, bh) = self.button(size);
        !(x >= bx && x < bx + bw && y >= by && y < by + bh)
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        let (bx, by, bw, bh) = self.button(size);
        let over = at.is_some_and(|(x, y)| x >= bx && x < bx + bw && y >= by && y < by + bh);
        std::mem::replace(&mut self.hover, over) != over
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_shows_one_or_two_lines() {
        assert_eq!(shown_lines(0), 1);
        assert_eq!(shown_lines(1), 1);
        assert_eq!(shown_lines(2), 2);
        assert_eq!(shown_lines(7), style::FALLBACK_NAME_LINES);
    }

    #[test]
    fn a_cut_name_keeps_its_end() {
        let name = "Tristen Holbrook - Proposal Argument First Draft with comments.docx";
        assert_eq!(cut_middle(name, 8), "Tristen \u{2026}mments.docx");
        assert_eq!(cut_middle(name, 0), "\u{2026}mments.docx");
        assert_eq!(cut_middle("README-for-the-whole-project", 3), "REA\u{2026}-project");
        // A leading dot is not an extension, and a short name keeps all of itself after the ellipsis.
        assert_eq!(cut_middle(".gitignore-and-more", 2), ".g\u{2026}and-more");
        assert_eq!(cut_middle("a.txt", 5), "\u{2026}a.txt");
    }

    #[test]
    fn every_reason_fits_its_line() {
        use crate::{codec, failure};
        let gfx = Gfx::with(crate::Renderer::Software).unwrap();
        let format = gfx.format(style::UI_FONT, style::FALLBACK_DETAIL_SIZE, DWRITE_FONT_WEIGHT_NORMAL).unwrap();
        let room = style::FALLBACK_W - 2.0 * style::FALLBACK_MARGIN;
        for reason in [
            failure::PDF_PROTECTED,
            failure::SVG_BUSY,
            failure::SVG_TIMEOUT,
            failure::SVG_LARGE,
            codec::NO_WEBP,
            codec::NO_HEIF,
            codec::NO_HEVC,
            codec::NO_AV1,
        ] {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: the metrics outlive the call that fills them.
            unsafe { gfx.layout(reason, &format, f32::MAX, style::FALLBACK_DETAIL_H).unwrap().GetMetrics(&mut metrics) }.unwrap();
            assert!(metrics.width <= room, "{reason}: {} of {room}", metrics.width);
        }
    }

    #[test]
    fn a_one_line_name_keeps_the_earlier_stack() {
        // The detail line 28 DIPs below the name's top and the button 76 below the icon, as before wrapping.
        assert_eq!(style::FALLBACK_NAME_LINE_H + style::FALLBACK_DETAIL_GAP, 28.0);
        assert_eq!(text_h(1), 76.0);
    }

    #[test]
    fn a_second_line_moves_the_rest_down_and_still_fits_the_card() {
        let size = Size { w: style::FALLBACK_W, h: style::FALLBACK_H };
        assert_eq!(text_h(2) - text_h(1), style::FALLBACK_NAME_LINE_H);
        // The stack stays centered: it starts half a line higher and ends half a line lower.
        assert_eq!(top(size, 1) - top(size, 2), style::FALLBACK_NAME_LINE_H / 2.0);
        let bottom = top(size, 2) + ICON + text_h(2) + BUTTON_H;
        assert!(top(size, 2) >= style::FALLBACK_MIN_TOP && bottom <= size.h);
    }
}
