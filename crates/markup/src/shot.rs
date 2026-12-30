//! A captured image as top-down 32-bit pixels (`0xAARRGGBB`), the form the editor, encoders, and clipboard all take.
//! Color is premultiplied by alpha, as Direct2D draws it; a screenshot is opaque throughout, where the two agree.

use windows::core::Result;

pub struct Shot {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
}

impl Shot {
    pub fn new(width: i32, height: i32, pixels: Vec<u32>) -> Result<Self> {
        if pixels.len() != pixel_count(width, height)? {
            return Err(windows::Win32::Foundation::E_INVALIDARG.into());
        }
        Ok(Self { width, height, pixels })
    }
}

/// DIB image sizes use a DWORD byte count. Reject non-positive or oversized dimensions before allocation.
pub fn pixel_count(width: i32, height: i32) -> Result<usize> {
    let count = (width as i64).checked_mul(height as i64);
    match count {
        Some(count) if width > 0 && height > 0 && count <= u32::MAX as i64 / size_of::<u32>() as i64 => Ok(count as usize),
        _ => Err(windows::Win32::Foundation::E_INVALIDARG.into()),
    }
}
