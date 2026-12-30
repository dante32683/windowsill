//! The screen DC is borrowed from Windows; each DIB owns its DC and selected bitmap.

use windows::{
    Win32::{Foundation::E_FAIL, Graphics::Gdi::*},
    core::{Error, Result},
};

pub(crate) struct ScreenDc(pub HDC);

impl ScreenDc {
    pub fn new() -> Result<Self> {
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return Err(Error::new(E_FAIL, "Couldn't acquire the screen DC"));
        }
        Ok(Self(dc))
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        unsafe {
            ReleaseDC(None, self.0);
        }
    }
}

pub(crate) struct Dib {
    pub dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    count: usize,
}

impl Dib {
    pub fn new(reference: HDC, width: i32, height: i32) -> Result<Self> {
        let count = super::pixel_count(width, height)?;
        unsafe {
            let dc = CreateCompatibleDC(Some(reference));
            if dc.is_invalid() {
                return Err(Error::new(E_FAIL, "Couldn't create a bitmap DC"));
            }
            // Establish ownership before the next fallible call.
            let mut dib = Self { dc, bitmap: HBITMAP::default(), old: HGDIOBJ::default(), bits: std::ptr::null_mut(), count };
            let mut bits = std::ptr::null_mut();
            dib.bitmap = CreateDIBSection(Some(dc), &super::bitmap_info(width, height), DIB_RGB_COLORS, &mut bits, None, 0)?;
            if bits.is_null() {
                return Err(Error::new(E_FAIL, "Bitmap storage is unavailable"));
            }
            dib.bits = bits.cast();
            dib.old = SelectObject(dc, dib.bitmap.into());
            if dib.old.is_invalid() {
                return Err(Error::new(E_FAIL, "Couldn't select the bitmap"));
            }
            Ok(dib)
        }
    }

    pub fn pixels(&self) -> &[u32] {
        unsafe { std::slice::from_raw_parts(self.bits, self.count) }
    }

    pub fn pixels_mut(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.count) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // Teardown: a GDI object that won't delete can't be retried, and leaks one handle at most.
        unsafe {
            if !self.old.is_invalid() {
                SelectObject(self.dc, self.old);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}
