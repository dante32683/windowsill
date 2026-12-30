//! The one place Flip calls mozjpeg: a lossless JPEG transcode, `jpegtran -copy all -optimize
//! -progressive` (libjpeg-turbo's usage.txt) done in memory. It reads the quantized DCT coefficients,
//! writes them again with optimized Huffman tables and progressive scans, and copies every marker segment
//! verbatim, so the decoded pixels and all metadata stay the same. Everything unsafe is in this file;
//! callers see `transcode`.
//!
//! libjpeg reports errors by calling `error_exit`, which must not return. mozjpeg-sys declares it
//! `extern "C-unwind"`, so `error_exit` here unwinds the Rust panic machinery through the C frames, and
//! `transcode` catches it. That needs `panic = "unwind"`, which the release profile keeps.
use anyhow::{Context, Result, bail};
use mozjpeg_sys as sys;
use std::{
    ffi::{c_int, c_ulong},
    mem,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    ptr, slice,
};

/// JPEG marker codes of the segments libjpeg should keep while reading (ITU T.81 table B.1): APP0
/// through APP15, and COM.
const MARKER_APP0: c_int = 0xe0;
const MARKER_APP_COUNT: c_int = 16;
const MARKER_COM: c_int = 0xfe;
/// The longest marker payload the format allows: its 16-bit length counts itself.
const MARKER_SAVE_LIMIT: u32 = 0xffff;
const FALSE: sys::boolean = 0;
const TRUE: sys::boolean = 1;

/// A libjpeg error, carried through the unwind from `error_exit` to `transcode`.
struct JpegError(String);

unsafe extern "C-unwind" fn error_exit(cinfo: &mut sys::jpeg_common_struct) {
    /// `format_message` as libjpeg calls it: it writes the message into the buffer. mozjpeg-sys declares
    /// the buffer `&[u8; 80]`, which Rust must not write through, so the call goes through this type.
    type FormatMessage = unsafe extern "C-unwind" fn(&mut sys::jpeg_common_struct, *mut [u8; 80]);
    let mut message = [0u8; 80]; // JMSG_LENGTH_MAX
    // SAFETY: `err` is the manager `transcode` installed and it outlives both coders. Both function
    // types are `extern "C-unwind"` with the same arguments, differing only in the buffer's mutability.
    unsafe {
        if let Some(format) = (*cinfo.err).format_message {
            let format: FormatMessage = mem::transmute(format);
            format(cinfo, &mut message);
        }
    }
    let end = message
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(message.len());
    // Not `panic!`: that would print through the panic hook before `transcode` catches it.
    resume_unwind(Box::new(JpegError(
        String::from_utf8_lossy(&message[..end]).into_owned(),
    )));
}
unsafe extern "C-unwind" fn silent_message(_: &mut sys::jpeg_common_struct, _: c_int) {}

/// The libjpeg objects of one transcode, destroyed (and the output buffer freed) on drop.
struct Coders {
    err: Box<sys::jpeg_error_mgr>,
    source: Box<sys::jpeg_decompress_struct>,
    dest: Box<sys::jpeg_compress_struct>,
    created: (bool, bool),
    /// malloc'd by `jpeg_mem_dest`, grown by libjpeg, freed here.
    out: *mut u8,
    out_len: c_ulong,
}

impl Coders {
    fn new() -> Self {
        // SAFETY: all-zero is how libjpeg's own examples start these C structs, and `jpeg_create_*` fills them.
        unsafe {
            Self {
                err: Box::new(mem::zeroed()),
                source: Box::new(mem::zeroed()),
                dest: Box::new(mem::zeroed()),
                created: (false, false),
                out: ptr::null_mut(),
                out_len: 0,
            }
        }
    }
}
impl Drop for Coders {
    fn drop(&mut self) {
        // SAFETY: each coder is destroyed once, only if `jpeg_create_*` ran; `out` is libjpeg's malloc.
        unsafe {
            if self.created.0 {
                sys::jpeg_destroy_decompress(&mut self.source);
            }
            if self.created.1 {
                sys::jpeg_destroy_compress(&mut self.dest);
            }
            libc::free(self.out.cast());
        }
    }
}

/// Rewrites `source` with optimized Huffman tables and progressive scans, same coefficients and the same
/// marker segments. `admit` sees the dimensions before any coefficient is read, so the caller can refuse a
/// file or reserve memory. Fails for what libjpeg can't read (arithmetic coding, corrupt data).
pub fn transcode(source: &[u8], admit: impl FnOnce(u32, u32) -> Result<()>) -> Result<Vec<u8>> {
    let length = c_ulong::try_from(source.len()).context("JPEG too large")?;
    let mut coders = Coders::new();
    let mut refused = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the sequence is libjpeg's documented transcoding one (libjpeg.txt, "Transcoding
        // compression"); `coders` keeps every pointer libjpeg holds alive until it is dropped.
        unsafe {
            let coders = &mut coders;
            sys::jpeg_std_error(&mut coders.err);
            coders.err.error_exit = Some(error_exit);
            coders.err.emit_message = Some(silent_message);
            let err: *mut sys::jpeg_error_mgr = &mut *coders.err;
            coders.source.common.err = err;
            coders.dest.common.err = err;
            sys::jpeg_create_decompress(&mut *coders.source);
            coders.created.0 = true;
            sys::jpeg_create_compress(&mut *coders.dest);
            coders.created.1 = true;

            sys::jpeg_mem_src(&mut coders.source, source.as_ptr(), length);
            for marker in MARKER_APP0..MARKER_APP0 + MARKER_APP_COUNT {
                sys::jpeg_save_markers(&mut coders.source, marker, MARKER_SAVE_LIMIT);
            }
            sys::jpeg_save_markers(&mut coders.source, MARKER_COM, MARKER_SAVE_LIMIT);
            sys::jpeg_read_header(&mut coders.source, TRUE);
            if let Err(error) = admit(coders.source.image_width, coders.source.image_height) {
                refused = Some(error);
                return;
            }
            let coefficients = sys::jpeg_read_coefficients(&mut coders.source);

            sys::jpeg_copy_critical_parameters(&coders.source, &mut coders.dest);
            coders.dest.optimize_coding = TRUE;
            sys::jpeg_simple_progression(&mut coders.dest);
            // The saved segments below include any JFIF and Adobe ones; letting libjpeg write its own
            // would change them (a JFIF density, say) and leave a duplicate.
            coders.dest.write_JFIF_header = FALSE;
            coders.dest.write_Adobe_marker = FALSE;

            sys::jpeg_mem_dest(&mut coders.dest, &mut coders.out, &mut coders.out_len);
            sys::jpeg_write_coefficients(&mut coders.dest, coefficients);
            let mut saved = coders.source.marker_list;
            while !saved.is_null() {
                let segment = &*saved;
                sys::jpeg_write_marker(
                    &mut coders.dest,
                    c_int::from(segment.marker),
                    segment.data,
                    segment.data_length,
                );
                saved = segment.next;
            }
            sys::jpeg_finish_compress(&mut coders.dest);
            sys::jpeg_finish_decompress(&mut coders.source);
        }
    }));
    if let Some(error) = refused {
        return Err(error);
    }
    if let Err(payload) = result {
        match payload.downcast::<JpegError>() {
            Ok(error) => bail!("mozjpeg: {}", error.0),
            // Not libjpeg's: a real Rust panic. Don't hide it.
            Err(other) => resume_unwind(other),
        }
    }
    if coders.out.is_null() {
        bail!("mozjpeg produced no output");
    }
    // SAFETY: libjpeg reports `out_len` valid bytes at `out`.
    Ok(unsafe { slice::from_raw_parts(coders.out, coders.out_len as usize) }.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_jpeg() -> Vec<u8> {
        let mut bytes = Vec::new();
        let pixels: Vec<u8> = (0..64 * 48 * 3).map(|i| (i * 7 % 251) as u8).collect();
        jpeg_encoder::Encoder::new(&mut bytes, 80)
            .encode(&pixels, 64, 48, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        bytes
    }

    #[test]
    fn transcode_keeps_pixels_and_is_progressive() {
        let source = sample_jpeg();
        let out = transcode(&source, |w, h| {
            assert_eq!((w, h), (64, 48));
            Ok(())
        })
        .unwrap();
        // SOF2 (0xffc2) marks progressive scans; the encoder above writes baseline (SOF0).
        assert!(out.windows(2).any(|w| w == [0xff, 0xc2]));
        let decode = |bytes: &[u8]| image::load_from_memory(bytes).unwrap().to_rgb8();
        assert_eq!(decode(&source), decode(&out));
    }

    #[test]
    fn garbage_is_an_error_not_a_crash() {
        let error = transcode(b"\xff\xd8\xff\xe0 not really a jpeg", |_, _| Ok(())).unwrap_err();
        assert!(error.to_string().contains("mozjpeg"), "{error:#}");
    }

    #[test]
    fn admit_can_refuse_before_decoding() {
        let error = transcode(&sample_jpeg(), |_, _| bail!("too big")).unwrap_err();
        assert_eq!(error.to_string(), "too big");
    }
}
