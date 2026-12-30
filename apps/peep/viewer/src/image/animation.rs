//! Animations: GIF, composed through WIC on a canvas the size of its logical screen (`Gif`), and APNG and animated
//! WebP through `frames.rs`, behind one `Animation` the image viewer draws.

use super::{frames, properties, read_u16, to_pbgra};
use crate::Gfx;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::D2D_RECT_F, Common::D2D_SIZE_U, D2D1_INTERPOLATION_MODE, ID2D1Bitmap1, ID2D1DeviceContext},
        Imaging::*,
    },
    core::{Interface, Result},
};

/// An animation in one of the three formats that have them. GIF composes through WIC (`Gif`); APNG and WebP, which
/// WIC shows only as a still, through their own decoders (`anim`).
pub(super) enum Animation {
    Gif(Gif),
    Frames(frames::Player),
}

impl Animation {
    /// Whether `open` would find an animation to play, from the file's headers alone: no frame is decoded (a
    /// picture read ahead, `Image::open_ahead`, skips animations). One whose headers don't parse counts as a still,
    /// as `open` would show it.
    pub(super) fn animated(decoder: &IWICBitmapDecoder, path: &Path) -> bool {
        // SAFETY: plain WIC calls on a valid decoder.
        let Ok(format) = (unsafe { decoder.GetContainerFormat() }) else { return false };
        if format == GUID_ContainerFormatGif {
            // SAFETY: as above.
            unsafe { decoder.GetFrameCount() }.unwrap_or(1) >= 2
        } else if format == GUID_ContainerFormatPng {
            matches!(frames::Apng::open(path), Ok(Some(_)))
        } else if format == GUID_ContainerFormatWebp {
            matches!(frames::Webp::open(path), Ok(Some(_)))
        } else {
            false
        }
    }

    /// The animation in an image WIC opened, if it has more than one frame. One that can't play (a canvas past
    /// `GIF_BUFFER_BYTES`, a first frame that doesn't decode) shows as its still frame, with a line in `log`.
    pub(super) fn open(gfx: &Gfx, decoder: IWICBitmapDecoder, path: &Path, log: &mut Vec<String>) -> Option<Animation> {
        // SAFETY: plain WIC calls on a valid decoder.
        let (format, frames) = unsafe { (decoder.GetContainerFormat().ok()?, decoder.GetFrameCount().unwrap_or(1)) };
        let opened = if format == GUID_ContainerFormatGif {
            if frames < 2 {
                return None;
            }
            Gif::new(gfx, decoder).map(Animation::Gif)
        } else if format == GUID_ContainerFormatPng {
            match frames::Apng::open(path) {
                Ok(Some(apng)) => frames::Player::new(Box::new(apng)).map(Animation::Frames),
                Ok(None) => return None,
                Err(error) => Err(error),
            }
        } else if format == GUID_ContainerFormatWebp {
            match frames::Webp::open(path) {
                Ok(Some(webp)) => frames::Player::new(Box::new(webp)).map(Animation::Frames),
                Ok(None) => return None,
                Err(error) => Err(error),
            }
        } else {
            return None;
        };
        opened.map_err(|error| log.push(format!("animation shows as a still: {error}"))).ok()
    }

    pub(super) fn size(&self) -> (u32, u32) {
        match self {
            Animation::Gif(gif) => (gif.width, gif.height),
            Animation::Frames(player) => player.size(),
        }
    }

    pub(super) fn count(&self) -> u32 {
        match self {
            Animation::Gif(gif) => gif.count,
            Animation::Frames(player) => player.count(),
        }
    }

    /// The frame on screen, premultiplied BGRA of `size`.
    pub(super) fn pixels(&self) -> &[u8] {
        match self {
            Animation::Gif(gif) => &gif.canvas,
            Animation::Frames(player) => player.pixels(),
        }
    }

    pub(super) fn next_at(&self) -> Option<Instant> {
        match self {
            Animation::Gif(gif) => Some(gif.next_at),
            Animation::Frames(player) => player.next_at,
        }
    }

    pub(super) fn take_note(&mut self) -> Option<String> {
        match self {
            Animation::Gif(_) => None,
            Animation::Frames(player) => player.note.take(),
        }
    }

    pub(super) fn draw(&mut self, dc: &ID2D1DeviceContext, dest: D2D_RECT_F, sampling: D2D1_INTERPOLATION_MODE) -> Result<()> {
        match self {
            Animation::Gif(gif) => gif.draw(dc, dest, sampling),
            Animation::Frames(player) => player.draw(dc, dest, sampling),
        }
    }
}

/// Bound each buffer to 64 MiB: compositing can hold a canvas, a disposal snapshot, and a decoded frame.
pub(super) const GIF_BUFFER_BYTES: usize = 64 * 1024 * 1024;
/// The WIC buffers here use 32-bit BGRA pixels.
pub(super) const BGRA_BYTES_PER_PIXEL: usize = 4;
// DXGI/WIC BGRA byte order puts alpha after blue, green, and red.
const BGRA_ALPHA_INDEX: usize = 3;
// GIF89a Graphic Control Extension disposal values (restore background / restore previous).
const GIF_DISPOSAL_BACKGROUND: u8 = 2;
const GIF_DISPOSAL_PREVIOUS: u8 = 3;
// GIF89a delays are hundredths of a second. Preserve Peep's browser-compatible behavior:
// missing delays use 10 cs, and delays below 2 cs also become 10 cs.
const GIF_DELAY_UNIT_MS: u64 = 10;
const GIF_DEFAULT_DELAY_CS: u16 = 10;
const GIF_MIN_DELAY_CS: u16 = 2;

pub(super) fn gif_buffer_bytes(width: u32, height: u32) -> Result<usize> {
    let bytes = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(BGRA_BYTES_PER_PIXEL));
    match bytes {
        Some(n) if width > 0 && height > 0 && n <= GIF_BUFFER_BYTES => Ok(n),
        _ => Err(windows::core::Error::empty()),
    }
}

/// Intersect untrusted GIF frame coordinates with the logical screen before indexing either buffer.
pub(super) fn gif_rect(width: u32, height: u32, frame: (u32, u32, u32, u32)) -> (std::ops::Range<u32>, std::ops::Range<u32>) {
    let (left, top, w, h) = frame;
    (left.min(width)..left.saturating_add(w).min(width), top.min(height)..top.saturating_add(h).min(height))
}

pub(super) fn clear_gif_rect(canvas: &mut [u8], width: u32, height: u32, frame: (u32, u32, u32, u32)) {
    let (xs, ys) = gif_rect(width, height, frame);
    for y in ys {
        let row = y as usize * width as usize;
        let start = (row + xs.start as usize) * BGRA_BYTES_PER_PIXEL;
        let end = (row + xs.end as usize) * BGRA_BYTES_PER_PIXEL;
        canvas[start..end].fill(0);
    }
}

/// An animated GIF, composed frame by frame on a canvas the size of its logical screen.
pub(super) struct Gif {
    decoder: IWICBitmapDecoder,
    wic: IWICImagingFactory,
    count: u32,
    index: u32,
    width: u32,
    height: u32,
    canvas: Vec<u8>,
    /// The canvas before a frame whose disposal restores it.
    saved: Option<Vec<u8>>,
    /// How the frame on the canvas leaves it: (disposal, left, top, width, height).
    leaving: (u8, u32, u32, u32, u32),
    next_at: Instant,
    bitmap: Option<ID2D1Bitmap1>,
    dirty: bool,
}

impl Gif {
    fn new(gfx: &Gfx, decoder: IWICBitmapDecoder) -> Result<Gif> {
        unsafe {
            let reader = decoder.GetMetadataQueryReader()?;
            let width = u32::from(read_u16(&reader, "/logscrdesc/Width").unwrap_or(0));
            let height = u32::from(read_u16(&reader, "/logscrdesc/Height").unwrap_or(0));
            let canvas_bytes = gif_buffer_bytes(width, height)?;
            let count = decoder.GetFrameCount()?;
            let last = count.checked_sub(1).ok_or_else(windows::core::Error::empty)?;
            let mut gif = Gif {
                decoder,
                wic: gfx.wic.clone(),
                count,
                index: last,
                width,
                height,
                canvas: vec![0; canvas_bytes],
                saved: None,
                leaving: (0, 0, 0, 0, 0),
                next_at: Instant::now(),
                bitmap: None,
                dirty: true,
            };
            gif.advance()?;
            Ok(gif)
        }
    }

    fn advance(&mut self) -> Result<()> {
        unsafe {
            let next = (self.index + 1) % self.count;
            if next == 0 {
                self.canvas.fill(0);
                self.saved = None;
            } else {
                let (disposal, l, t, w, h) = self.leaving;
                match disposal {
                    GIF_DISPOSAL_BACKGROUND => self.clear(l, t, w, h),
                    GIF_DISPOSAL_PREVIOUS => {
                        if let Some(saved) = self.saved.take() {
                            self.canvas = saved;
                        }
                    }
                    _ => {}
                }
            }
            let frame = self.decoder.GetFrame(next)?;
            let reader = frame.GetMetadataQueryReader()?;
            let left = u32::from(read_u16(&reader, "/imgdesc/Left").unwrap_or(0));
            let top = u32::from(read_u16(&reader, "/imgdesc/Top").unwrap_or(0));
            let delay = read_u16(&reader, "/grctlext/Delay").unwrap_or(GIF_DEFAULT_DELAY_CS);
            let disposal = read_u16(&reader, "/grctlext/Disposal").unwrap_or(0) as u8;
            let (mut fw, mut fh) = (0, 0);
            frame.GetSize(&mut fw, &mut fh)?;
            let frame_bytes = gif_buffer_bytes(fw, fh)?;
            if disposal == GIF_DISPOSAL_PREVIOUS {
                self.saved = Some(self.canvas.clone());
            }
            let source = to_pbgra(&self.wic, &frame.cast()?)?;
            let mut pixels = vec![0u8; frame_bytes];
            // The byte cap guarantees that the WIC u32 stride also fits.
            source.CopyPixels(std::ptr::null(), fw * BGRA_BYTES_PER_PIXEL as u32, &mut pixels)?;
            let (xs, ys) = gif_rect(self.width, self.height, (left, top, fw, fh));
            for cy in ys {
                for cx in xs.clone() {
                    let s = ((cy - top) as usize * fw as usize + (cx - left) as usize) * BGRA_BYTES_PER_PIXEL;
                    if pixels[s + BGRA_ALPHA_INDEX] != 0 {
                        let d = (cy as usize * self.width as usize + cx as usize) * BGRA_BYTES_PER_PIXEL;
                        self.canvas[d..d + BGRA_BYTES_PER_PIXEL].copy_from_slice(&pixels[s..s + BGRA_BYTES_PER_PIXEL]);
                    }
                }
            }
            self.leaving = (disposal, left, top, fw, fh);
            self.index = next;
            let delay = if delay < GIF_MIN_DELAY_CS { GIF_DEFAULT_DELAY_CS } else { delay };
            let ms = u64::from(delay) * GIF_DELAY_UNIT_MS;
            self.next_at = Instant::now() + Duration::from_millis(ms);
            self.dirty = true;
            Ok(())
        }
    }

    fn clear(&mut self, l: u32, t: u32, w: u32, h: u32) {
        clear_gif_rect(&mut self.canvas, self.width, self.height, (l, t, w, h));
    }

    /// Draws the current frame into `dest`.
    fn draw(&mut self, dc: &ID2D1DeviceContext, dest: D2D_RECT_F, sampling: D2D1_INTERPOLATION_MODE) -> Result<()> {
        if Instant::now() >= self.next_at {
            self.advance()?;
        }
        unsafe {
            if self.bitmap.is_none() {
                let size = D2D_SIZE_U { width: self.width, height: self.height };
                self.bitmap = Some(dc.CreateBitmap(size, None, 0, &properties())?);
            }
            let bitmap = self.bitmap.as_ref().unwrap();
            if self.dirty {
                bitmap.CopyFromMemory(None, self.canvas.as_ptr() as *const _, self.width * 4)?;
                self.dirty = false;
            }
            dc.DrawBitmap(bitmap, Some(&dest), 1.0, sampling, None, None);
        }
        Ok(())
    }
}
