//! The separate layered squircle, copied from CloseChipWindow.cs (not DWM-rounded). Its "Dismiss" tooltip is the
//! suite's glass one (`sill::tip::Hover`), as on `sill::close_chip`, rather than C#'s `tooltips_class32`.
//!
//! This stays a copy of `sill::close_chip` because Banners routes the chip's window through its own card host:
//! the window is made, routed, and destroyed with the slot's other windows (`cards/native_windows.rs`), exposes a
//! UI Automation button (`accessibility.rs`), is placed in the host's batched move (`cards/frame.rs`), drops its
//! pixels when idle, and fades on the stack's clock; `close_chip` owns its window, input, fade, and placement.
use banners::{
    placement::PixelRect,
    themes::{self, Rgba},
};
use windows::{
    UI::Composition::{CompositionGraphicsDevice, Compositor},
    Win32::{
        Foundation::{HWND, POINT, SIZE},
        Graphics::{Dwm::*, Gdi::*},
        UI::WindowsAndMessaging::*,
    },
    core::{Result, w},
};

const CHIP_FILL_ALPHA: f64 = 0.92; // CloseChipWindow.cs:25.
const CHIP_GLYPH_ALPHA: f64 = 0.90; // CloseChipWindow.cs:25.
const CHIP_GLYPH_SIZE_SHARE: f64 = 0.30; // CloseChipWindow.cs:25.
const CHIP_GLYPH_STROKE_PX: f64 = 1.5; // CloseChipWindow.cs:25.
const CHIP_ANTIALIAS_SAMPLES_PER_AXIS: usize = 8; // CloseChipWindow.cs:26.
/// The tooltip's side: above the chip, off the card it hangs over, or below when the card is at the screen's top.
const TOOLTIP_SIDE: sill::tip::Side = sill::tip::Side::Above;

pub struct Chip {
    pub hwnd: HWND,
    tip: sill::tip::Hover,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    px: i32,
    shape: Vec<f32>,
    inner: Vec<f32>,
    glyph: Vec<f32>,
}
impl Chip {
    pub fn new(hwnd: HWND) -> Result<Self> {
        unsafe {
            let square = DWMWCP_DONOTROUND;
            // Cosmetic and unsupported before Windows 11; the chip still works without it.
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&square as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                std::mem::size_of_val(&square) as u32,
            );
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }
            Ok(Self {
                hwnd,
                tip: sill::tip::Hover::new(w!("BannersChipTip")),
                dc,
                bitmap: HBITMAP::default(),
                old: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                px: 0,
                shape: vec![],
                inner: vec![],
                glyph: vec![],
            })
        }
    }
    fn prepare(&mut self, px: i32) -> Result<()> {
        if px == self.px {
            return Ok(());
        }
        let size = px as usize;
        let shape = themes::coverage(size, px as f64 / 2., CHIP_ANTIALIAS_SAMPLES_PER_AXIS);
        let inner = themes::coverage(size, px as f64 / 2. - 1., CHIP_ANTIALIAS_SAMPLES_PER_AXIS);
        let mut glyph = vec![0.; size * size];
        let center = px as f64 / 2.;
        let half_stroke = CHIP_GLYPH_STROKE_PX / 2.;
        let half = (px as f64 * CHIP_GLYPH_SIZE_SHARE).round_ties_even() / 2. - half_stroke;
        let stroke_radius_squared = half_stroke * half_stroke;
        let sample_count =
            (CHIP_ANTIALIAS_SAMPLES_PER_AXIS * CHIP_ANTIALIAS_SAMPLES_PER_AXIS) as f32;
        for y in 0..size {
            for x in 0..size {
                let mut hit = 0;
                for sy in 0..CHIP_ANTIALIAS_SAMPLES_PER_AXIS {
                    for sx in 0..CHIP_ANTIALIAS_SAMPLES_PER_AXIS {
                        let dx = x as f64
                            + (sx as f64 + 0.5) / CHIP_ANTIALIAS_SAMPLES_PER_AXIS as f64
                            - center;
                        let dy = y as f64
                            + (sy as f64 + 0.5) / CHIP_ANTIALIAS_SAMPLES_PER_AXIS as f64
                            - center;
                        let dist = |x: f64, y: f64| {
                            let t = ((x + y) / 2.).clamp(-half, half);
                            (x - t).powi(2) + (y - t).powi(2)
                        };
                        if dist(dx, dy) <= stroke_radius_squared
                            || dist(dx, -dy) <= stroke_radius_squared
                        {
                            hit += 1;
                        }
                    }
                }
                glyph[y * size + x] = hit as f32 / sample_count;
            }
        }
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px,
                    biHeight: -px,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                // Deselected above, so a failed delete can only leak the old bitmap.
                let _ = DeleteObject(self.bitmap.into());
            }
            let old = SelectObject(self.dc, bitmap.into());
            self.bitmap = bitmap;
            self.bits = bits.cast();
            self.old = old;
            self.px = px;
            self.shape = shape;
            self.inner = inner;
            self.glyph = glyph;
        }
        Ok(())
    }
    pub fn paint(
        &mut self,
        rect: PixelRect,
        tint: Rgba,
        rim: f64,
        opacity: f64,
        white: f64,
    ) -> Result<()> {
        self.prepare(rect.width)?;
        unsafe {
            let pixels =
                std::slice::from_raw_parts_mut(self.bits, self.px as usize * self.px as usize);
            for (i, pixel) in pixels.iter_mut().enumerate() {
                let shape = self.shape[i] as f64;
                if shape <= 0. {
                    *pixel = 0;
                    continue;
                }
                let (mut r, mut g, mut b, mut a) = (
                    tint.r as f64 + (255. - tint.r as f64) * white,
                    tint.g as f64 + (255. - tint.g as f64) * white,
                    tint.b as f64 + (255. - tint.b as f64) * white,
                    CHIP_FILL_ALPHA * shape,
                );
                themes::over_white(
                    &mut r,
                    &mut g,
                    &mut b,
                    &mut a,
                    rim * (self.shape[i] - self.inner[i]).max(0.) as f64,
                );
                themes::over_white(
                    &mut r,
                    &mut g,
                    &mut b,
                    &mut a,
                    CHIP_GLYPH_ALPHA * self.glyph[i] as f64,
                );
                *pixel = ((a * 255.).round_ties_even() as u32) << 24
                    | ((r * a).round_ties_even() as u32) << 16
                    | ((g * a).round_ties_even() as u32) << 8
                    | (b * a).round_ties_even() as u32;
            }
            let origin = POINT {
                x: rect.x,
                y: rect.y,
            };
            let size = SIZE {
                cx: rect.width,
                cy: rect.height,
            };
            let source = POINT::default();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (opacity.clamp(0., 1.) * 255.).round_ties_even() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&origin),
                Some(&size),
                Some(self.dc),
                Some(&source),
                windows::Win32::Foundation::COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
        }
        Ok(())
    }
    pub fn hide(&mut self) {
        self.tip.hide();
        unsafe {
            // Returns the previous visibility, not an error.
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
    }
    /// The pointer rested on the chip at `rect`: shows "Dismiss" there, drawn on the cards' compositor.
    pub fn rest(
        &mut self,
        rect: PixelRect,
        scale: f64,
        compositor: &Compositor,
        device: &CompositionGraphicsDevice,
    ) -> Result<()> {
        let place = sill::tip::Place {
            anchor: sill::tip::Area {
                x: rect.x,
                y: rect.y,
                w: rect.width,
                h: rect.height,
            },
            side: TOOLTIP_SIDE,
            scale,
            compositor,
            device,
        };
        self.tip.rest(sill::close_chip::TOOLTIP, place)
    }
    /// A press on the chip: its tooltip goes until the pointer leaves.
    pub fn press(&mut self) {
        self.tip.press();
    }
    /// The pointer left the chip.
    pub fn leave(&mut self) {
        self.tip.leave();
    }
    pub fn release_pixels(&mut self) {
        self.tip.hide();
        unsafe {
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                // Deselected above, so a failed delete can only leak the bitmap.
                let _ = DeleteObject(self.bitmap.into());
            }
        }
        self.bitmap = HBITMAP::default();
        self.old = HGDIOBJ::default();
        self.bits = std::ptr::null_mut();
        self.px = 0;
        self.shape = vec![];
        self.inner = vec![];
        self.glyph = vec![];
    }
}
impl Drop for Chip {
    fn drop(&mut self) {
        unsafe {
            // Drop has no caller to report to; failures here can only leak at shutdown.
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}
