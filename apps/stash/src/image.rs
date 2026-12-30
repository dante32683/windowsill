//! Image pixels: decoding what apps put on the clipboard, encoding PNG, and making row thumbnails.
//! Pixels are straight (not premultiplied) RGBA, top row first.

use windows::Win32::Graphics::Gdi::{BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER};

pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Pixels {
    pub fn hash(&self) -> u64 {
        crate::store::fnv(&[&self.width.to_le_bytes(), &self.height.to_le_bytes(), &self.rgba])
    }

    /// Premultiplied BGRA, the layout Direct2D bitmaps take.
    pub fn premultiplied_bgra(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.rgba.len());
        for p in self.rgba.as_chunks::<4>().0 {
            let a = u32::from(p[3]);
            // Round an 8-bit color times its alpha to the nearest 8-bit result.
            let channel_max = u32::from(u8::MAX);
            let m = |c: u8| ((u32::from(c) * a + channel_max / 2) / channel_max) as u8;
            out.extend_from_slice(&[m(p[2]), m(p[1]), m(p[0]), p[3]]);
        }
        out
    }
}

/// Larger images are refused rather than risking memory on a corrupt header.
// 32 Mpx of RGBA, capped before allocating decoded pixels (128 MiB per pixel buffer): a 24 Mpx camera photo still
// fits, and Windows' own clipboard history caps an item at 4 MB.
pub const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;
const RGBA_BYTES_PER_PIXEL: u64 = 4;

pub fn dimensions_allowed(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_DECODED_BYTES / RGBA_BYTES_PER_PIXEL
}

pub fn decode_png(bytes: &[u8]) -> Option<Pixels> {
    decode_png_bounded(bytes, MAX_DECODED_BYTES)
}

/// A caller doing synchronous work can impose a smaller pixel budget before allocation.
pub fn decode_png_bounded(bytes: &[u8], max_decoded_bytes: u64) -> Option<Pixels> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = {
        let i = reader.info();
        (i.width, i.height)
    };
    if !dimensions_allowed(w, h) || u64::from(w) * u64::from(h) * RGBA_BYTES_PER_PIXEL > max_decoded_bytes {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return None,
    };
    Some(Pixels { width: frame.width, height: frame.height, rgba })
}

// BI_BITFIELDS masks for the BGRA pixel order decoded below (Windows DIB format).
const DIB_RED_MASK: u32 = 0x00FF0000;
const DIB_GREEN_MASK: u32 = 0x0000FF00;
const DIB_BLUE_MASK: u32 = 0x000000FF;
// Windows places RGB masks immediately after BITMAPINFOHEADER, including inside V4/V5 headers.
const DIB_RED_MASK_OFFSET: usize = size_of::<BITMAPINFOHEADER>();
const DIB_GREEN_MASK_OFFSET: usize = DIB_RED_MASK_OFFSET + size_of::<u32>();
const DIB_BLUE_MASK_OFFSET: usize = DIB_GREEN_MASK_OFFSET + size_of::<u32>();
/// BITMAPINFOHEADER with BI_BITFIELDS stores exactly three DWORD RGB masks after its header.
const DIB_RGB_MASK_BYTES: usize = 3 * size_of::<u32>();
// Win32 DIB pixel formats and DWORD-aligned scanlines (BITMAPINFOHEADER documentation).
const DIB_BGR_BITS: u32 = 24;
const DIB_BGRA_BITS: u32 = 32;
const DIB_ROW_ALIGNMENT_BITS: usize = u32::BITS as usize;
/// Each color table entry (RGBQUAD) is four bytes.
const DIB_COLOR_TABLE_ENTRY_BYTES: usize = 4;

/// A `CF_DIB`: a BITMAPINFOHEADER, maybe three color masks, then 24- or 32-bit rows.
pub fn decode_dib(bytes: &[u8]) -> Option<Pixels> {
    if bytes.len() < size_of::<BITMAPINFOHEADER>() {
        return None;
    }
    let header: BITMAPINFOHEADER = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const BITMAPINFOHEADER) };
    let w = u32::try_from(header.biWidth).ok().filter(|w| *w > 0)?;
    let top_down = header.biHeight < 0;
    let h = header.biHeight.unsigned_abs();
    if h == 0 || !dimensions_allowed(w, h) {
        return None;
    }
    let bits = u32::from(header.biBitCount);
    if !matches!(bits, DIB_BGR_BITS | DIB_BGRA_BITS) || header.biPlanes != 1 {
        return None;
    }
    let mut offset = usize::try_from(header.biSize).ok()?;
    if offset < size_of::<BITMAPINFOHEADER>() || offset > bytes.len() {
        return None;
    }
    if header.biCompression == BI_BITFIELDS.0 {
        if bits != DIB_BGRA_BITS {
            return None;
        }
        for (offset, expected) in
            [(DIB_RED_MASK_OFFSET, DIB_RED_MASK), (DIB_GREEN_MASK_OFFSET, DIB_GREEN_MASK), (DIB_BLUE_MASK_OFFSET, DIB_BLUE_MASK)]
        {
            let mask = u32::from_le_bytes(bytes.get(offset..offset + size_of::<u32>())?.try_into().ok()?);
            if mask != expected {
                return None;
            }
        }
    }
    if header.biCompression == BI_BITFIELDS.0 && header.biSize as usize == size_of::<BITMAPINFOHEADER>() {
        offset = offset.checked_add(DIB_RGB_MASK_BYTES)?;
    } else if header.biCompression != BI_RGB.0 && header.biCompression != BI_BITFIELDS.0 {
        return None;
    }
    // A 24- or 32-bit DIB may still carry a color table (`biClrUsed` entries) before its pixels; skip it.
    let table = usize::try_from(header.biClrUsed).ok()?.checked_mul(DIB_COLOR_TABLE_ENTRY_BYTES)?;
    offset = offset.checked_add(table)?;
    let row_bits = (w as usize).checked_mul(bits as usize)?;
    let stride =
        row_bits.checked_add(DIB_ROW_ALIGNMENT_BITS - 1)?.checked_div(DIB_ROW_ALIGNMENT_BITS)?.checked_mul(size_of::<u32>())?;
    let end = offset.checked_add(stride.checked_mul(h as usize)?)?;
    let data = bytes.get(offset..end)?;
    let decoded_len = (w as usize).checked_mul(h as usize)?.checked_mul(RGBA_BYTES_PER_PIXEL as usize)?;
    let mut rgba = Vec::with_capacity(decoded_len);
    let mut any_alpha = false;
    for row in 0..h as usize {
        let src = if top_down { row } else { h as usize - 1 - row };
        let line = &data[src * stride..src * stride + stride];
        match bits {
            DIB_BGRA_BITS => {
                for p in line.as_chunks::<4>().0.iter().take(w as usize) {
                    any_alpha |= p[3] != 0;
                    rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
                }
            }
            DIB_BGR_BITS => {
                for p in line.as_chunks::<3>().0.iter().take(w as usize) {
                    rgba.extend_from_slice(&[p[2], p[1], p[0], u8::MAX]);
                }
            }
            _ => return None,
        }
    }
    // Most 32-bit DIBs leave alpha at zero and mean opaque.
    if bits == DIB_BGRA_BITS && !any_alpha {
        for p in rgba.as_chunks_mut::<4>().0 {
            p[3] = u8::MAX;
        }
    }
    Some(Pixels { width: w, height: h, rgba })
}

pub fn encode_png(p: &Pixels) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, p.width, p.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&p.rgba)?;
    writer.finish()?;
    Ok(out)
}

/// The header of a bottom-up 32-bit DIB, in a buffer with room for its `rows_bytes` of pixels.
fn dib_header(width: u32, height: u32, rows_bytes: usize) -> Vec<u8> {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: DIB_BGRA_BITS as u16,
        biCompression: BI_RGB.0,
        biSizeImage: width * height * 4,
        ..Default::default()
    };
    let mut bytes = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + rows_bytes);
    bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(&raw const header as *const u8, size_of::<BITMAPINFOHEADER>()) });
    bytes
}

/// A bottom-up 32-bit DIB, the layout `CF_DIB` readers expect. Pastes of stored PNGs use `png_to_dib`, which falls
/// back to this for an interlaced PNG; an extension's incoming images use it too (`app::prepare_image`).
pub fn dib_bytes(p: &Pixels) -> Vec<u8> {
    let mut bytes = dib_header(p.width, p.height, p.rgba.len());
    for row in p.rgba.chunks_exact(p.width as usize * 4).rev() {
        for c in row.as_chunks::<4>().0 {
            bytes.extend_from_slice(&[c[2], c[1], c[0], c[3]]);
        }
    }
    bytes
}

/// The same DIB as `dib_bytes(&decode_png(bytes)?)`, decoded straight into the DIB's rows so the RGBA pixels and
/// the DIB never exist together (a paste's peak memory was both, plus the clipboard's own copy).
pub fn png_to_dib(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let (w, h, interlaced) = {
        let i = reader.info();
        (i.width, i.height, i.interlaced)
    };
    if !dimensions_allowed(w, h) {
        return None;
    }
    if interlaced {
        // `next_row` yields Adam7 pass rows, not image rows, so decode the whole frame and flip it.
        return decode_png(bytes).map(|p| dib_bytes(&p));
    }
    let color = reader.output_color_type().0;
    let stride = w as usize * RGBA_BYTES_PER_PIXEL as usize;
    let rows_bytes = stride.checked_mul(h as usize)?;
    let mut dib = dib_header(w, h, rows_bytes);
    let rows_start = dib.len();
    dib.resize(rows_start + rows_bytes, 0);
    for y in 0..h as usize {
        let row = reader.next_row().ok()??;
        // DIB rows run bottom-up, so the PNG's first row goes last.
        let at = rows_start + (h as usize - 1 - y) * stride;
        let out = &mut dib[at..at + stride];
        match color {
            png::ColorType::Rgba if row.data().len() == stride => {
                for (to, c) in out.as_chunks_mut::<4>().0.iter_mut().zip(row.data().as_chunks::<4>().0) {
                    *to = [c[2], c[1], c[0], c[3]];
                }
            }
            png::ColorType::GrayscaleAlpha if row.data().len() == w as usize * 2 => {
                for (to, c) in out.as_chunks_mut::<4>().0.iter_mut().zip(row.data().as_chunks::<2>().0) {
                    *to = [c[0], c[0], c[0], c[1]];
                }
            }
            _ => return None,
        }
    }
    Some(dib)
}

/// Shrinks to fit `max_w` by `max_h` with a box filter, keeping the shape. Small images stay as they are.
pub fn thumbnail(p: &Pixels, max_w: u32, max_h: u32) -> Pixels {
    let scale = (f64::from(max_w) / f64::from(p.width)).min(f64::from(max_h) / f64::from(p.height));
    if scale >= 1.0 {
        return Pixels { width: p.width, height: p.height, rgba: p.rgba.clone() };
    }
    let w = ((f64::from(p.width) * scale).round() as u32).max(1);
    let h = ((f64::from(p.height) * scale).round() as u32).max(1);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        let y0 = (u64::from(y) * u64::from(p.height) / u64::from(h)) as u32;
        let y1 = ((u64::from(y + 1) * u64::from(p.height) / u64::from(h)) as u32).max(y0 + 1);
        for x in 0..w {
            let x0 = (u64::from(x) * u64::from(p.width) / u64::from(w)) as u32;
            let x1 = ((u64::from(x + 1) * u64::from(p.width) / u64::from(w)) as u32).max(x0 + 1);
            // Average in premultiplied space so transparent pixels don't darken edges.
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for sy in y0..y1 {
                let row = (sy * p.width) as usize * 4;
                for sx in x0..x1 {
                    let i = row + sx as usize * 4;
                    let pa = u64::from(p.rgba[i + 3]);
                    r += u64::from(p.rgba[i]) * pa;
                    g += u64::from(p.rgba[i + 1]) * pa;
                    b += u64::from(p.rgba[i + 2]) * pa;
                    a += pa;
                    n += 1;
                }
            }
            match (r.checked_div(a), g.checked_div(a), b.checked_div(a)) {
                (Some(r), Some(g), Some(b)) => rgba.extend_from_slice(&[r as u8, g as u8, b as u8, (a / n) as u8]),
                _ => rgba.extend_from_slice(&[0, 0, 0, 0]),
            }
        }
    }
    Pixels { width: w, height: h, rgba }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_encoding_rejects_incomplete_pixel_buffers_instead_of_returning_partial_bytes() {
        let incomplete = Pixels { width: 2, height: 1, rgba: vec![0; 4] };
        assert!(encode_png(&incomplete).is_err());
    }

    fn checker() -> Pixels {
        let mut rgba = Vec::new();
        for i in 0..16u8 {
            rgba.extend_from_slice(&[i * 10, 0, 255 - i, 255]);
        }
        Pixels { width: 4, height: 4, rgba }
    }

    #[test]
    fn malformed_dib_headers_and_truncated_rows_are_refused() {
        let valid = dib_bytes(&checker());
        let changed = |offset: usize, value: &[u8]| {
            let mut bytes = valid.clone();
            bytes[offset..offset + value.len()].copy_from_slice(value);
            bytes
        };
        for size in [0u32, 12, u32::MAX] {
            assert!(decode_dib(&changed(0, &size.to_le_bytes())).is_none());
        }
        for bits in [0u16, 8, 16, u16::MAX] {
            assert!(decode_dib(&changed(14, &bits.to_le_bytes())).is_none());
        }
        assert!(decode_dib(&changed(12, &0u16.to_le_bytes())).is_none());
        assert!(decode_dib(&changed(8, &i32::MIN.to_le_bytes())).is_none());
        assert!(decode_dib(&valid[..valid.len() - 1]).is_none());
        let mut top_down = changed(8, &(-4i32).to_le_bytes());
        assert!(decode_dib(&top_down).is_some());
        top_down[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_dib(&top_down).is_none());
    }

    #[test]
    fn a_color_table_on_a_32_bit_dib_is_skipped() {
        // biClrUsed's byte offset in the Windows BITMAPINFOHEADER layout.
        const CLR_USED_OFFSET: usize = 32;
        let pixels = Pixels { width: 2, height: 2, rgba: vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255] };
        let mut bytes = dib_bytes(&pixels);
        bytes[CLR_USED_OFFSET..CLR_USED_OFFSET + size_of::<u32>()].copy_from_slice(&2u32.to_le_bytes());
        // Two RGBQUAD entries sit between the header and the pixels.
        let table = [0xEE; 2 * DIB_COLOR_TABLE_ENTRY_BYTES];
        bytes.splice(size_of::<BITMAPINFOHEADER>()..size_of::<BITMAPINFOHEADER>(), table);
        assert_eq!(decode_dib(&bytes).unwrap().rgba, pixels.rgba);
        // A table that claims more entries than the data holds is refused, not misread.
        bytes[CLR_USED_OFFSET..CLR_USED_OFFSET + size_of::<u32>()].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_dib(&bytes).is_none());
    }

    #[test]
    fn a_png_decodes_straight_into_the_same_dib() {
        let p = checker();
        let png = encode_png(&p).unwrap();
        assert_eq!(png_to_dib(&png).unwrap(), dib_bytes(&p));
        assert!(png_to_dib(&png[..png.len() / 2]).is_none());
        assert!(png_to_dib(b"not a png").is_none());
    }

    /// An interlaced (Adam7) RGBA PNG of `p`. The png crate can't encode interlaced images, so this writes the
    /// chunks itself, with uncompressed (stored) deflate blocks. Format: PNG spec section 8.2 (Adam7 passes), RFC 1950
    /// (zlib, Adler-32), and the CRC-32 the PNG spec gives in annex D.
    fn interlaced_png(p: &Pixels) -> Vec<u8> {
        // (x start, y start, x step, y step) of each Adam7 pass.
        const PASSES: [(usize, usize, usize, usize); 7] =
            [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];
        const NO_FILTER: u8 = 0;
        let (w, h) = (p.width as usize, p.height as usize);
        let mut raw = Vec::new();
        for (x0, y0, dx, dy) in PASSES {
            // A pass with no pixels at this size has no rows at all.
            if x0 >= w || y0 >= h {
                continue;
            }
            for y in (y0..h).step_by(dy) {
                raw.push(NO_FILTER);
                for x in (x0..w).step_by(dx) {
                    raw.extend_from_slice(&p.rgba[(y * w + x) * 4..][..4]);
                }
            }
        }
        let (mut a, mut b) = (1u32, 0u32);
        for byte in &raw {
            a = (a + u32::from(*byte)) % 65521;
            b = (b + a) % 65521;
        }
        // zlib header, one final stored block (its length and the length's complement), then the Adler-32.
        let mut zlib = vec![0x78, 0x01, 1];
        zlib.extend_from_slice(&(raw.len() as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(raw.len() as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let mut crc = !0u32;
            for byte in kind.iter().chain(data) {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&(!crc).to_be_bytes());
        };
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut header = Vec::new();
        header.extend_from_slice(&p.width.to_be_bytes());
        header.extend_from_slice(&p.height.to_be_bytes());
        // 8 bits per channel, color type 6 (RGBA), default compression and filter, interlace method 1 (Adam7).
        header.extend_from_slice(&[8, 6, 0, 0, 1]);
        chunk(&mut out, b"IHDR", &header);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    #[test]
    fn an_interlaced_png_pastes_as_the_same_dib() {
        let p = checker();
        let png = interlaced_png(&p);
        assert_eq!(decode_png(&png).unwrap().rgba, p.rgba);
        assert_eq!(png_to_dib(&png).unwrap(), dib_bytes(&p));
    }

    #[test]
    fn bitfield_dib_requires_bgra_channel_masks() {
        // biCompression's byte offset in the Windows BITMAPINFOHEADER layout.
        const COMPRESSION_OFFSET: usize = 16;
        let pixel = Pixels { width: 1, height: 1, rgba: vec![10, 0, 255, 255] };
        let mut bytes = dib_bytes(&pixel);
        bytes[COMPRESSION_OFFSET..COMPRESSION_OFFSET + size_of::<u32>()].copy_from_slice(&BI_BITFIELDS.0.to_le_bytes());
        let masks: Vec<u8> = [DIB_RED_MASK, DIB_GREEN_MASK, DIB_BLUE_MASK].into_iter().flat_map(u32::to_le_bytes).collect();
        bytes.splice(DIB_RED_MASK_OFFSET..DIB_RED_MASK_OFFSET, masks);
        assert_eq!(decode_dib(&bytes).unwrap().rgba, pixel.rgba);
        bytes[DIB_RED_MASK_OFFSET..DIB_RED_MASK_OFFSET + size_of::<u32>()].copy_from_slice(&DIB_BLUE_MASK.to_le_bytes());
        bytes[DIB_BLUE_MASK_OFFSET..DIB_BLUE_MASK_OFFSET + size_of::<u32>()].copy_from_slice(&DIB_RED_MASK.to_le_bytes());
        assert!(decode_dib(&bytes).is_none());
    }

    #[test]
    fn synchronous_png_decode_obeys_the_callers_budget() {
        let png = encode_png(&checker()).unwrap();
        assert!(decode_png_bounded(&png, 4 * 4 * 4).is_some());
        assert!(decode_png_bounded(&png, 4 * 4 * 4 - 1).is_none());
    }

    #[test]
    fn png_round_trips() {
        let p = checker();
        let back = decode_png(&encode_png(&p).unwrap()).unwrap();
        assert_eq!((back.width, back.height), (4, 4));
        assert_eq!(back.rgba, p.rgba);
    }

    #[test]
    fn dib_round_trips_and_zero_alpha_means_opaque() {
        let p = checker();
        let back = decode_dib(&dib_bytes(&p)).unwrap();
        assert_eq!(back.rgba, p.rgba);
        let mut clear = checker();
        for px in clear.rgba.as_chunks_mut::<4>().0 {
            px[3] = 0;
        }
        let back = decode_dib(&dib_bytes(&clear)).unwrap();
        assert!(back.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }

    #[test]
    fn thumbnails_keep_their_shape_and_small_images_stay() {
        let big = Pixels { width: 1000, height: 500, rgba: vec![200; 1000 * 500 * 4] };
        let t = thumbnail(&big, 300, 100);
        assert_eq!((t.width, t.height), (200, 100));
        assert_eq!(&t.rgba[..4], &[200, 200, 200, 200]);
        let small = thumbnail(&checker(), 300, 100);
        assert_eq!((small.width, small.height), (4, 4));
    }

    #[test]
    fn garbage_is_refused() {
        assert!(decode_dib(&[0; 10]).is_none());
        assert!(decode_png(b"not a png").is_none());
    }
    #[test]
    fn png_dimension_limit_is_checked_before_pixel_allocation() {
        assert!(dimensions_allowed(8192, 4096));
        assert!(!dimensions_allowed(8193, 4096));
        // A 24 Mpx camera photo (6000 x 4000) fits.
        assert!(dimensions_allowed(6000, 4000));
        assert!(!dimensions_allowed(u32::MAX, u32::MAX));
        let mut bytes = Vec::new();
        {
            // A valid IHDR with an excessive decoded size, without allocating its pixels.
            let encoder = png::Encoder::new(&mut bytes, 8193, 4096);
            let _writer = encoder.write_header().unwrap();
        }
        assert!(decode_png(&bytes).is_none());
    }

    #[test]
    fn compressed_and_truncated_pngs_are_checked() {
        let p = Pixels { width: 1024, height: 1024, rgba: vec![0; 1024 * 1024 * 4] };
        let png = encode_png(&p).unwrap();
        assert!(png.len() < p.rgba.len() / 10);
        assert_eq!(decode_png(&png).unwrap().rgba, p.rgba);
        assert!(decode_png(&png[..png.len() / 2]).is_none());
    }
}
