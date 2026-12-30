//! Dynamically loaded stable libheif C API. No native initialization on targets.
use anyhow::{Context, Result, bail, ensure};
use image::{DynamicImage, RgbaImage};
use libloading::Library;
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    path::{Path, PathBuf},
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

/// Set by `beside_exe_only`: look for libheif only beside the running exe.
static BESIDE_EXE_ONLY: AtomicBool = AtomicBool::new(false);

/// Limits `library` to the copy beside the running exe, skipping `FLIP_HEIF_LIBRARY` and PATH. A host running
/// with UIAccess (Stash's resident) calls this at startup: a DLL runs its code as it loads, before any version
/// check, and PATH folders and the environment are a normal user's to change, while the exe's own folder under
/// Program Files is admin-only.
pub fn beside_exe_only() {
    BESIDE_EXE_ONLY.store(true, Ordering::Relaxed);
}

// libheif heif.h: heif_colorspace_RGB, heif_chroma_interleaved_RGBA, and heif_channel_interleaved.
const HEIF_COLORSPACE_RGB: c_int = 1;
const HEIF_CHROMA_INTERLEAVED_RGBA: c_int = 11;
const HEIF_CHANNEL_INTERLEAVED: c_int = 10;
// Keep native codec concurrency within Flip's existing two-thread AVIF policy.
const CODEC_THREADS: c_int = 2;
// ITU-T H.273 sRGB: BT.709 primaries and IEC 61966-2-1 transfer function.
const SRGB_PRIMARIES: c_int = 1;
const SRGB_TRANSFER: c_int = 13;
// Bound optional metadata allocations, matching Flip's image metadata policy (16 MiB).
const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024;
// Preserve Flip's bounded 16-ID sample; only one EXIF block is accepted.
const EXIF_ID_CAPACITY: usize = 16;
// ISO/IEC 23008-12 EXIF items start with a big-endian 32-bit TIFF offset.
const HEIF_EXIF_OFFSET_LENGTH: usize = std::mem::size_of::<u32>();

#[repr(C)]
struct HeifError {
    code: c_int,
    subcode: c_int,
    message: *const c_char,
}
impl HeifError {
    fn check(self) -> Result<()> {
        if self.code != 0 {
            let message = if self.message.is_null() {
                "unknown error".into()
            } else {
                // SAFETY: checked immediately after a libheif call; its error message
                // is a library-owned, NUL-terminated string, valid until the next call.
                unsafe { CStr::from_ptr(self.message) }.to_string_lossy()
            };
            bail!("libheif: {message}");
        }
        Ok(())
    }
}
pub struct Decoded {
    pub pixels: DynamicImage,
    pub exif: Option<Vec<u8>>,
    pub icc: Option<Vec<u8>>,
}

struct Guard(*mut c_void, unsafe extern "C" fn(*mut c_void));
impl Drop for Guard {
    fn drop(&mut self) {
        // SAFETY: each guard pairs one libheif allocation with its matching
        // release function and drops before the loaded library.
        unsafe { (self.1)(self.0) };
    }
}

// ISO BMFF top-level boxes have a 32-bit size (or an extended 64-bit size).
// libheif's still-image API can otherwise expose only the poster of a sequence.
fn reject_sequences(mut bytes: &[u8]) -> Result<()> {
    while !bytes.is_empty() {
        ensure!(bytes.len() >= 8, "truncated HEIF box");
        let short_size = u32::from_be_bytes(bytes[..4].try_into()?);
        let kind = &bytes[4..8];
        let (size, header) = match short_size {
            0 => (bytes.len() as u64, 8),
            1 => {
                ensure!(bytes.len() >= 16, "truncated HEIF extended box");
                (u64::from_be_bytes(bytes[8..16].try_into()?), 16)
            }
            n => (u64::from(n), 8),
        };
        ensure!(
            size >= header && size <= bytes.len() as u64,
            "invalid HEIF box size"
        );
        ensure!(
            kind != b"moov",
            "animated HEIF/AVIF is not flattened; original left intact"
        );
        bytes = &bytes[size as usize..];
    }
    Ok(())
}

fn check_color_profile(
    lib: &Library,
    image: *mut c_void,
    decoded: bool,
) -> Result<Option<(c_int, c_int)>> {
    // SAFETY: both symbols have the same C signature. The caller supplies the
    // corresponding live handle/image, and frees the profile before unloading.
    unsafe {
        let name: &[u8] = if decoded {
            b"heif_image_get_nclx_color_profile\0"
        } else {
            b"heif_image_handle_get_nclx_color_profile\0"
        };
        let read =
            lib.get::<unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> HeifError>(name)?;
        let free =
            *lib.get::<unsafe extern "C" fn(*mut c_void)>(b"heif_nclx_color_profile_free\0")?;
        let mut profile = ptr::null_mut();
        let error = read(image, &mut profile);
        const NO_COLOR_PROFILE: c_int = 10; // heif_error_Color_profile_does_not_exist.
        if error.code == NO_COLOR_PROFILE {
            return Ok(None);
        }
        error.check()?;
        ensure!(!profile.is_null(), "missing HEIF NCLX profile");
        let profile = Guard(profile, free);
        let color = &*profile.0.cast::<NclxPrefix>();
        // ITU-T H.273: SMPTE ST 2084 (PQ), ST 428, and ARIB STD-B67 (HLG).
        ensure!(
            !matches!(color.transfer, 16..=18),
            "HDR HEIF needs an explicit tone-mapping policy"
        );
        Ok(Some((color.primaries, color.transfer)))
    }
}

/// ITU-T H.273 primaries that need no profile: BT.709, which sRGB shares (1), and unspecified (2).
const SRGB_LIKE_PRIMARIES: [c_int; 2] = [SRGB_PRIMARIES, 2];
/// ITU-T H.273 transfers Flip treats as plain SDR: BT.709 (1), unspecified (2), BT.601 (6), and
/// sRGB (13). They differ only slightly near black, so they need no profile.
const SDR_TRANSFERS: [c_int; 4] = [1, 2, 6, SRGB_TRANSFER];

/// An ICC profile for pixels tagged only by NCLX, or None when the tag already means sRGB.
/// Unspecified primaries beside a non-sRGB transfer are read as BT.709, the AV1 and HEVC default.
fn icc_for_nclx(primaries: c_int, transfer: c_int) -> Result<Option<Vec<u8>>> {
    if SRGB_LIKE_PRIMARIES.contains(&primaries) && SDR_TRANSFERS.contains(&transfer) {
        return Ok(None);
    }
    let primaries = if primaries == 2 {
        SRGB_PRIMARIES
    } else {
        primaries
    };
    let code = |value: c_int| u8::try_from(value).ok();
    let cicp = moxcms::CicpProfile {
        color_primaries: code(primaries)
            .and_then(|p| p.try_into().ok())
            .with_context(|| format!("unknown NCLX color primaries {primaries}"))?,
        transfer_characteristics: code(transfer)
            .and_then(|t| t.try_into().ok())
            .with_context(|| format!("unknown NCLX transfer {transfer}"))?,
        matrix_coefficients: moxcms::MatrixCoefficients::Identity,
        full_range: true,
    };
    let profile = moxcms::ColorProfile::new_from_cicp(cicp);
    // new_from_cicp leaves the colorimetry or curves unset when CICP has no ICC equivalent.
    ensure!(
        profile.cicp.is_some() && profile.red_trc.is_some(),
        "NCLX color primaries {primaries} with transfer {transfer} have no ICC equivalent"
    );
    Ok(Some(profile.encode()?))
}

// Version 1 prefix of heif_color_profile_nclx, from libheif/heif_color.h.
// Only the prefix is read; libheif owns and frees the complete allocation.
#[repr(C)]
struct NclxPrefix {
    version: u8,
    primaries: c_int,
    transfer: c_int,
}

// Prefix through version 10 of heif_decoding_options (libheif 1.23.7).
// Allocate with libheif so newer versions can append fields safely.
#[repr(C)]
struct ColorConversion {
    version: u8,
    downsampling: c_int,
    upsampling: c_int,
    preferred_only: u8,
}
#[repr(C)]
struct DecodingOptions {
    version: u8,
    ignore_transformations: u8,
    start_progress: Option<unsafe extern "C" fn(c_int, c_int, *mut c_void)>,
    progress: Option<unsafe extern "C" fn(c_int, c_int, *mut c_void)>,
    end_progress: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
    progress_user_data: *mut c_void,
    convert_hdr_to_8bit: u8,
    strict: u8,
    decoder_id: *const c_char,
    color_conversion: ColorConversion,
    cancel: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    color_conversion_ext: *mut c_void,
    ignore_sequence_editlist: c_int,
    output_nclx: *mut c_void,
    library_threads: c_int,
    codec_threads: c_int,
    autocorrect_broken_input: u8,
    nclx_passthrough: u8,
}

/// Check the optional native AVIF codecs without attempting a conversion.
/// Tests may skip an absent bundle, but a configured bundle must pass this check.
pub fn check_avif_support() -> Result<()> {
    let lib = library()?;
    // SAFETY: stable libheif C signatures; the library outlives both calls.
    unsafe {
        let decoder =
            lib.get::<unsafe extern "C" fn(c_int) -> c_int>(b"heif_have_decoder_for_format\0")?;
        let encoder =
            lib.get::<unsafe extern "C" fn(c_int) -> c_int>(b"heif_have_encoder_for_format\0")?;
        const AV1: c_int = 4;
        ensure!(
            decoder(AV1) != 0 && encoder(AV1) != 0,
            "libheif AV1 decoder/encoder unavailable"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn avif_tests_available() -> bool {
    match check_avif_support() {
        Ok(()) => true,
        Err(error) => {
            assert!(
                std::env::var_os("FLIP_HEIF_LIBRARY").is_none(),
                "configured libheif failed: {error:#}"
            );
            eprintln!("SKIP native AVIF test (set FLIP_HEIF_LIBRARY): {error:#}");
            false
        }
    }
}

/// libheif 1.23.7 as `heif_get_version_number` reports it (0xHHMMLL00, each byte a decimal part).
const MIN_LIBHEIF_VERSION: u32 = 0x0117_0700;

/// Where `library` looks for libheif, in order: `FLIP_HEIF_LIBRARY`, beside the running exe, then PATH (only
/// beside the exe after `beside_exe_only`).
fn library_candidates() -> Result<Vec<PathBuf>> {
    let beside_exe_only = BESIDE_EXE_ONLY.load(Ordering::Relaxed);
    let mut candidates = Vec::new();
    if !beside_exe_only && let Some(path) = std::env::var_os("FLIP_HEIF_LIBRARY") {
        candidates.push(PathBuf::from(path));
    }
    let names: &[&str] = if cfg!(windows) {
        &["heif.dll", "libheif.dll"]
    } else {
        &["libheif.so.1", "libheif.dylib"]
    };
    let exe = std::env::current_exe()?;
    for name in names {
        candidates.push(exe.parent().context("no executable parent")?.join(name));
    }
    if !beside_exe_only && let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for name in names {
                candidates.push(dir.join(name));
            }
        }
    }
    Ok(candidates)
}

/// True when a libheif file exists where `library` would look. Opens and loads nothing, so a
/// caller can decide cheaply whether HEIC and AVIF are worth offering.
pub fn library_found() -> bool {
    library_candidates().is_ok_and(|candidates| candidates.iter().any(|p| p.is_file()))
}

fn library() -> Result<Library> {
    if let Some(path) = library_candidates()?.into_iter().find(|p| p.is_file()) {
        // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR needs a native absolute Windows path
        // to resolve sibling imports, including when the override uses '/'.
        let path = path
            .canonicalize()
            .with_context(|| format!("resolving native codec path {}", path.display()))?;
        #[cfg(windows)]
        let lib = unsafe {
            use windows::Win32::System::LibraryLoader::{
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            };
            libloading::os::windows::Library::load_with_flags(
                &path,
                (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).0,
            )
        }
        .map(Library::from);
        #[cfg(not(windows))]
        let lib = unsafe { Library::new(&path) };
        let lib =
            lib.with_context(|| format!("loading {} and its codec dependencies", path.display()))?;
        // A libheif found on PATH may be another program's older copy; Flip's structs follow 1.23.7.
        let version = unsafe {
            lib.get::<unsafe extern "C" fn() -> u32>(b"heif_get_version_number\0")
                .map(|get| get())
        }
        .with_context(|| format!("{} is not libheif", path.display()))?;
        ensure!(
            version >= MIN_LIBHEIF_VERSION,
            "{} is libheif {}.{}.{}; Flip needs 1.23.7 or newer",
            path.display(),
            version >> 24,
            (version >> 16) & 0xff,
            (version >> 8) & 0xff
        );
        return Ok(lib);
    }
    bail!(
        "libheif not found; put heif.dll and its codec DLLs beside Flip or on PATH, or set FLIP_HEIF_LIBRARY"
    )
}
pub fn decode(path: &Path) -> Result<Decoded> {
    decode_admitted(path, |_, _| Ok(()))
}
pub(crate) fn decode_admitted(
    path: &Path,
    admit: impl FnOnce(u32, u32) -> Result<()>,
) -> Result<Decoded> {
    let bytes = crate::images::read_encoded(path)?;
    reject_sequences(&bytes)?;
    let lib = library()?;
    // SAFETY: symbols use libheif's stable ABI and matching C signatures. Handles are released before the library
    // is dropped, and the input buffer outlives its no-copy context.

    macro_rules! sym {
        ($name:literal,$ty:ty) => {
            *unsafe { lib.get::<$ty>(concat!($name, "\0").as_bytes()) }?
        };
    }
    let alloc = sym!("heif_context_alloc", unsafe extern "C" fn() -> *mut c_void);
    let free = sym!("heif_context_free", unsafe extern "C" fn(*mut c_void));
    let read = sym!(
        "heif_context_read_from_memory_without_copy",
        unsafe extern "C" fn(*mut c_void, *const c_void, usize, *const c_void) -> HeifError
    );
    let primary = sym!(
        "heif_context_get_primary_image_handle",
        unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> HeifError
    );
    let count = sym!(
        "heif_context_get_number_of_top_level_images",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let release = sym!(
        "heif_image_handle_release",
        unsafe extern "C" fn(*mut c_void)
    );
    let decode = sym!(
        "heif_decode_image",
        unsafe extern "C" fn(
            *mut c_void,
            *mut *mut c_void,
            c_int,
            c_int,
            *const c_void,
        ) -> HeifError
    );
    let image_release = sym!("heif_image_release", unsafe extern "C" fn(*mut c_void));
    let plane = sym!(
        "heif_image_get_plane_readonly",
        unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> *const u8
    );
    let width = sym!(
        "heif_image_get_width",
        unsafe extern "C" fn(*mut c_void, c_int) -> c_int
    );
    let height = sym!(
        "heif_image_get_height",
        unsafe extern "C" fn(*mut c_void, c_int) -> c_int
    );
    let handle_width = sym!(
        "heif_image_handle_get_width",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let handle_height = sym!(
        "heif_image_handle_get_height",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let bits = sym!(
        "heif_image_handle_get_luma_bits_per_pixel",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let ids = sym!(
        "heif_image_handle_get_list_of_metadata_block_IDs",
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut u32, c_int) -> c_int
    );
    let metadata_size = sym!(
        "heif_image_handle_get_metadata_size",
        unsafe extern "C" fn(*mut c_void, u32) -> usize
    );
    let metadata = sym!(
        "heif_image_handle_get_metadata",
        unsafe extern "C" fn(*mut c_void, u32, *mut c_void) -> HeifError
    );
    let icc_size = sym!(
        "heif_image_handle_get_raw_color_profile_size",
        unsafe extern "C" fn(*mut c_void) -> usize
    );
    let icc_read = sym!(
        "heif_image_handle_get_raw_color_profile",
        unsafe extern "C" fn(*mut c_void, *mut c_void) -> HeifError
    );
    let ctx = Guard(unsafe { alloc() }, free);
    ensure!(!ctx.0.is_null(), "libheif allocation failed");
    unsafe { read(ctx.0, bytes.as_ptr().cast(), bytes.len(), ptr::null()) }.check()?;
    ensure!(
        unsafe { count(ctx.0) } == 1,
        "multi-image HEIF is not flattened; original left intact"
    );
    let mut h = ptr::null_mut();
    unsafe { primary(ctx.0, &mut h) }.check()?;
    let h = Guard(h, release);
    let declared_width = unsafe { handle_width(h.0) };
    let declared_height = unsafe { handle_height(h.0) };
    ensure!(
        declared_width > 0 && declared_height > 0,
        "invalid HEIF dimensions"
    );
    crate::images::check_dimensions(declared_width as u32, declared_height as u32)?;
    let coded_width = sym!(
        "heif_image_handle_get_ispe_width",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let coded_height = sym!(
        "heif_image_handle_get_ispe_height",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    let (coded_width, coded_height) = unsafe { (coded_width(h.0), coded_height(h.0)) };
    ensure!(
        coded_width > 0 && coded_height > 0,
        "invalid HEIF coded dimensions"
    );
    crate::images::check_dimensions(coded_width as u32, coded_height as u32)?;
    // A crop may display a small rectangle while the codec allocates the whole
    // coded frame. Charge the larger area before decoding, including rotation.
    let dimensions = if i64::from(coded_width) * i64::from(coded_height)
        > i64::from(declared_width) * i64::from(declared_height)
    {
        (coded_width as u32, coded_height as u32)
    } else {
        (declared_width as u32, declared_height as u32)
    };
    admit(dimensions.0, dimensions.1)?;
    ensure!(
        (1..=8).contains(&unsafe { bits(h.0) }),
        "HDR/high-bit-depth HEIF needs an explicit tone-mapping policy"
    );
    // Auxiliary images other than alpha (depth maps, portrait mattes, Apple's HDR gain map) are
    // dropped: the primary image is already the SDR rendering every viewer shows, and Flip's 8-bit
    // targets can't carry them. Nearly every iPhone HEIC has some, so refusing them would refuse
    // the common case.
    check_color_profile(&lib, h.0, false)?;
    let mut exif_ids = [0u32; EXIF_ID_CAPACITY];
    let n = unsafe {
        ids(
            h.0,
            c"Exif".as_ptr(),
            exif_ids.as_mut_ptr(),
            EXIF_ID_CAPACITY as c_int,
        )
    };
    ensure!(n <= 1, "multiple EXIF blocks are unsupported");
    let exif = if n == 1 {
        let size = unsafe { metadata_size(h.0, exif_ids[0]) };
        ensure!(size <= MAX_METADATA_BYTES, "EXIF too large");
        let mut data = vec![0u8; size];
        unsafe { metadata(h.0, exif_ids[0], data.as_mut_ptr().cast()) }.check()?;
        ensure!(data.len() >= HEIF_EXIF_OFFSET_LENGTH, "invalid HEIF EXIF");
        let offset = u32::from_be_bytes(data[..HEIF_EXIF_OFFSET_LENGTH].try_into()?) as usize;
        Some(
            data.get(HEIF_EXIF_OFFSET_LENGTH + offset..)
                .context("invalid HEIF EXIF offset")?
                .to_vec(),
        )
    } else {
        None
    };
    let size = unsafe { icc_size(h.0) };
    ensure!(size <= MAX_METADATA_BYTES, "ICC too large");
    let mut icc = if size > 0 {
        let mut data = vec![0u8; size];
        unsafe { icc_read(h.0, data.as_mut_ptr().cast()) }.check()?;
        Some(data)
    } else {
        None
    };
    let options_alloc = sym!(
        "heif_decoding_options_alloc",
        unsafe extern "C" fn() -> *mut c_void
    );
    let options_free = sym!(
        "heif_decoding_options_free",
        unsafe extern "C" fn(*mut c_void)
    );
    let options = Guard(unsafe { options_alloc() }, options_free);
    ensure!(
        !options.0.is_null(),
        "libheif decoding options allocation failed"
    );
    // SAFETY: version is the first byte of every options allocation. Check it
    // before borrowing the complete prefix required for thread/color settings.
    ensure!(
        unsafe { *options.0.cast::<u8>() } >= 10,
        "libheif 1.23.7 or newer required"
    );
    {
        let settings = unsafe { &mut *options.0.cast::<DecodingOptions>() };
        settings.strict = 1;
        settings.codec_threads = CODEC_THREADS;
        settings.library_threads = CODEC_THREADS;
        // Retaining the source ICC requires retaining its RGB values, rather than
        // silently converting to sRGB while attaching the old ICC to the result.
        settings.nclx_passthrough = 1;
    }
    let set_threads = sym!(
        "heif_context_set_max_decoding_threads",
        unsafe extern "C" fn(*mut c_void, c_int)
    );
    unsafe { set_threads(ctx.0, CODEC_THREADS) };
    let mut img = ptr::null_mut();
    unsafe {
        decode(
            h.0,
            &mut img,
            HEIF_COLORSPACE_RGB,
            HEIF_CHROMA_INTERLEAVED_RGBA,
            options.0,
        )
    }
    .check()?;
    let img = Guard(img, image_release);
    // The decoded image's NCLX also catches HDR signaled only inside the AV1 bitstream.
    let color = check_color_profile(&lib, img.0, true)?;
    // libheif converts only the YCbCr matrix and range, never primaries or transfer, so the RGB
    // values stay in the source's color space. Without an ICC, describe that space with one built
    // from the NCLX, or a wide-gamut image would lose its only color tag and look washed out.
    if icc.is_none()
        && let Some((primaries, transfer)) = color
    {
        icc = icc_for_nclx(primaries, transfer)?;
    }
    let premultiplied = sym!(
        "heif_image_is_premultiplied_alpha",
        unsafe extern "C" fn(*mut c_void) -> c_int
    );
    ensure!(
        unsafe { premultiplied(img.0) } == 0,
        "premultiplied HEIF alpha needs an explicit unpremultiplication policy"
    );
    let w = unsafe { width(img.0, HEIF_CHANNEL_INTERLEAVED) };
    let h = unsafe { height(img.0, HEIF_CHANNEL_INTERLEAVED) };
    ensure!(w > 0 && h > 0, "invalid HEIF dimensions");
    let mut stride = 0;
    let p = unsafe { plane(img.0, HEIF_CHANNEL_INTERLEAVED, &mut stride) };
    ensure!(!p.is_null() && stride >= w * 4, "invalid HEIF pixel plane");
    crate::images::check_dimensions(w as u32, h as u32)?;
    let mut out = RgbaImage::new(w as u32, h as u32);
    for y in 0..h as usize {
        // SAFETY: the decoded plane has h rows of stride bytes; validated stride fits each RGBA row.
        let row = unsafe { std::slice::from_raw_parts(p.add(y * stride as usize), w as usize * 4) };
        out.as_mut()[y * w as usize * 4..(y + 1) * w as usize * 4].copy_from_slice(row);
    }
    // libheif applies container transformations, including orientation, itself.
    Ok(Decoded {
        pixels: DynamicImage::ImageRgba8(out),
        exif,
        icc,
    })
}

/// Encode one 8-bit AVIF using libheif's default AV1 encoder (aom in our bundle).
/// EXIF is bare TIFF; libheif adds the HEIF item offset. ICC bytes are copied verbatim.
/// `subsampling` 4:2:0 halves the color planes (a plain conversion from a 4:2:0 JPEG); every other
/// value keeps full color resolution, since AV1 carries 4:2:2 only in its professional profile,
/// which many decoders lack.
pub fn encode_avif(
    pixels: &DynamicImage,
    quality: i32,
    subsampling: crate::jpeg_quality::Subsampling,
    exif: Option<&[u8]>,
    icc: Option<&[u8]>,
) -> Result<Vec<u8>> {
    crate::images::check_dimensions(pixels.width(), pixels.height())?;
    ensure!((0..=100).contains(&quality), "invalid AVIF quality");
    ensure!(
        exif.is_none_or(|v| v.len() <= MAX_METADATA_BYTES),
        "EXIF too large"
    );
    ensure!(
        icc.is_none_or(|v| v.len() <= MAX_METADATA_BYTES),
        "ICC too large"
    );
    let lib = library()?;
    macro_rules! sym {
        ($name:literal,$ty:ty) => {
            *unsafe { lib.get::<$ty>(concat!($name, "\0").as_bytes()) }?
        };
    }
    let alloc = sym!("heif_context_alloc", unsafe extern "C" fn() -> *mut c_void);
    let free = sym!("heif_context_free", unsafe extern "C" fn(*mut c_void));
    let get_encoder = sym!(
        "heif_context_get_encoder_for_format",
        unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_void) -> HeifError
    );
    let release_encoder = sym!("heif_encoder_release", unsafe extern "C" fn(*mut c_void));
    let set_quality = sym!(
        "heif_encoder_set_lossy_quality",
        unsafe extern "C" fn(*mut c_void, c_int) -> HeifError
    );
    let set_integer = sym!(
        "heif_encoder_set_parameter_integer",
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> HeifError
    );
    let set_string = sym!(
        "heif_encoder_set_parameter_string",
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> HeifError
    );
    let create = sym!(
        "heif_image_create",
        unsafe extern "C" fn(c_int, c_int, c_int, c_int, *mut *mut c_void) -> HeifError
    );
    let image_release = sym!("heif_image_release", unsafe extern "C" fn(*mut c_void));
    let add_plane = sym!(
        "heif_image_add_plane",
        unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int) -> HeifError
    );
    let plane = sym!(
        "heif_image_get_plane",
        unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> *mut u8
    );
    let set_icc = sym!(
        "heif_image_set_raw_color_profile",
        unsafe extern "C" fn(*mut c_void, *const c_char, *const c_void, usize) -> HeifError
    );
    let encode = sym!(
        "heif_context_encode_image",
        unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *const c_void,
            *mut *mut c_void,
        ) -> HeifError
    );
    let release_handle = sym!(
        "heif_image_handle_release",
        unsafe extern "C" fn(*mut c_void)
    );
    let add_exif = sym!(
        "heif_context_add_exif_metadata",
        unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, c_int) -> HeifError
    );
    let write = sym!(
        "heif_context_write",
        unsafe extern "C" fn(*mut c_void, *mut HeifWriter, *mut c_void) -> HeifError
    );

    // SAFETY: signatures follow libheif 1.23's stable C API. Guards release each
    // allocation before the library is unloaded; all slices outlive native calls.
    let ctx = Guard(unsafe { alloc() }, free);
    ensure!(!ctx.0.is_null(), "libheif allocation failed");
    let mut encoder = ptr::null_mut();
    const HEIF_COMPRESSION_AV1: c_int = 4; // heif_compression_format, heif.h.
    unsafe { get_encoder(ctx.0, HEIF_COMPRESSION_AV1, &mut encoder) }.check()?;
    let encoder = Guard(encoder, release_encoder);
    unsafe { set_quality(encoder.0, quality) }.check()?;
    // Preserve the previous speed 6 and two-thread bound. These are aom's
    // libheif parameter names, deliberately required rather than silently ignored.
    const AVIF_SPEED: c_int = 6;
    unsafe { set_integer(encoder.0, c"speed".as_ptr(), AVIF_SPEED) }.check()?;
    unsafe { set_integer(encoder.0, c"threads".as_ptr(), CODEC_THREADS) }.check()?;
    // libheif 1.23.7 encoder_aom.cc defaults to 420, so name the chroma either way; full color
    // resolution, for opaque and alpha images alike, matches the old zenavif path.
    let chroma = match subsampling {
        crate::jpeg_quality::Subsampling::S420 => c"420",
        _ => c"444",
    };
    unsafe { set_string(encoder.0, c"chroma".as_ptr(), chroma.as_ptr()) }.check()?;
    let rgba = pixels.to_rgba8();
    let (w, h) = (rgba.width() as c_int, rgba.height() as c_int);
    let mut img = ptr::null_mut();
    unsafe {
        create(
            w,
            h,
            HEIF_COLORSPACE_RGB,
            HEIF_CHROMA_INTERLEAVED_RGBA,
            &mut img,
        )
    }
    .check()?;
    let img = Guard(img, image_release);
    const BITS_PER_CHANNEL: c_int = 8;
    unsafe { add_plane(img.0, HEIF_CHANNEL_INTERLEAVED, w, h, BITS_PER_CHANNEL) }.check()?;
    let mut stride = 0;
    let dest = unsafe { plane(img.0, HEIF_CHANNEL_INTERLEAVED, &mut stride) };
    ensure!(
        !dest.is_null() && stride >= w * 4,
        "invalid HEIF pixel plane"
    );
    for y in 0..h as usize {
        let row = &rgba.as_raw()[y * w as usize * 4..(y + 1) * w as usize * 4];
        // SAFETY: the native allocation contains h rows; checked stride fits RGBA.
        unsafe { ptr::copy_nonoverlapping(row.as_ptr(), dest.add(y * stride as usize), row.len()) };
    }
    if let Some(icc) = icc {
        unsafe { set_icc(img.0, c"prof".as_ptr(), icc.as_ptr().cast(), icc.len()) }.check()?;
    }
    let mut handle = ptr::null_mut();
    unsafe { encode(ctx.0, img.0, encoder.0, ptr::null(), &mut handle) }.check()?;
    let handle = Guard(handle, release_handle);
    if let Some(exif) = exif {
        unsafe { add_exif(ctx.0, handle.0, exif.as_ptr().cast(), exif.len() as c_int) }.check()?;
    }
    let mut bytes = Vec::<u8>::new();
    let mut writer = HeifWriter {
        version: 1,
        write: write_bytes,
    };
    unsafe { write(ctx.0, &mut writer, (&mut bytes as *mut Vec<u8>).cast()) }.check()?;
    Ok(bytes)
}

#[repr(C)]
struct HeifWriter {
    version: c_int,
    write: unsafe extern "C" fn(*mut c_void, *const c_void, usize, *mut c_void) -> HeifError,
}

unsafe extern "C" fn write_bytes(
    _ctx: *mut c_void,
    data: *const c_void,
    size: usize,
    user: *mut c_void,
) -> HeifError {
    // SAFETY: context_write receives this live Vec as userdata, and provides size
    // readable bytes for each synchronous callback. No Rust panic crosses the ABI:
    // reserve checks capacity overflow/OOM before the infallible byte copy.
    let bytes = unsafe { &mut *user.cast::<Vec<u8>>() };
    if bytes.try_reserve(size).is_err() {
        const HEIF_ERROR_MEMORY_ALLOCATION: c_int = 6;
        return HeifError {
            code: HEIF_ERROR_MEMORY_ALLOCATION,
            subcode: 0,
            message: c"AVIF output allocation failed".as_ptr(),
        };
    }
    if size > 0 {
        bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size) });
    }
    HeifError {
        code: 0,
        subcode: 0,
        message: ptr::null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jpeg_quality::Subsampling::S444;

    #[test]
    fn sequences_and_invalid_box_sizes_are_rejected() {
        assert!(reject_sequences(b"\0\0\0\x08moov").is_err());
        assert!(reject_sequences(b"\0\0\0\x07free").is_err());
        assert!(reject_sequences(b"\0\0\0\x10free").is_err());
        assert!(reject_sequences(b"\0\0\0\x01free").is_err());
        assert!(reject_sequences(b"\0\0\0\x08free").is_ok());
        assert!(reject_sequences(b"\0\0\0\0mdatmoov").is_ok());
        assert!(reject_sequences(b"\0\0\0\x01free\0\0\0\0\0\0\0\x10").is_ok());
    }

    #[test]
    fn avif_round_trip_pixels_icc_exif_and_odd_dimensions() {
        if !avif_tests_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let input = DynamicImage::ImageRgba8(RgbaImage::from_fn(33, 17, |x, y| {
            image::Rgba([(x * 5) as u8, (y * 9) as u8, 90, 160])
        }));
        let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
        let exif = b"II*\0\x08\0\0\0\0\0\0\0\0\0";
        for quality in [80, 94] {
            let path = dir.path().join("test.avif");
            let bytes = encode_avif(&input, quality, S444, Some(exif), Some(&icc)).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let decoded = decode(&path).unwrap();
            assert_eq!((decoded.pixels.width(), decoded.pixels.height()), (33, 17));
            assert_eq!(decoded.icc.as_deref(), Some(icc.as_slice()));
            assert_eq!(decoded.exif.as_deref(), Some(exif.as_slice()));
            let original = input.to_rgba8();
            let output = decoded.pixels.to_rgba8();
            let error: u64 = original
                .as_raw()
                .iter()
                .zip(output.as_raw())
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            let mean = error as f64 / original.as_raw().len() as f64;
            assert!(mean < 8.0, "AVIF mean absolute channel error {mean}");
            for pixel in output.pixels() {
                assert!(pixel[3].abs_diff(160) <= 2);
            }
        }
        eprintln!("RAN native AVIF round trips, ICC, EXIF, alpha, and odd dimensions");
    }

    #[test]
    fn avif_preserves_single_pixel_color_edges_with_and_without_alpha() {
        if !avif_tests_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // 4:2:0 averages these alternating saturated colors together. Exercise
        // decoded RGB, so this catches subsampling even when the API accepts 444.
        for alpha in [160, 255] {
            let input = DynamicImage::ImageRgba8(RgbaImage::from_fn(33, 17, |x, y| {
                if (x + y) % 2 == 0 {
                    image::Rgba([255, 0, 0, alpha])
                } else {
                    image::Rgba([0, 0, 255, alpha])
                }
            }));
            let path = dir.path().join("color-edges.avif");
            std::fs::write(&path, encode_avif(&input, 80, S444, None, None).unwrap()).unwrap();
            let output = decode(&path).unwrap().pixels.to_rgba8();
            for (expected, actual) in input.to_rgba8().pixels().zip(output.pixels()) {
                for channel in 0..4 {
                    assert!(
                        expected[channel].abs_diff(actual[channel]) <= 8,
                        "single-pixel color edge lost, alpha={alpha}: {expected:?} -> {actual:?}"
                    );
                }
            }
        }
        eprintln!("RAN native full-resolution color edges, opaque and alpha");
    }

    #[test]
    fn heic_still_decodes() {
        let Some(path) = std::env::var_os("FLIP_HEIC_TEST_FILE") else {
            eprintln!(
                "SKIP HEIC fixture test: set FLIP_HEIC_TEST_FILE to a single-image 8-bit HEIC"
            );
            return;
        };
        let decoded =
            decode(Path::new(&path)).expect("HEIC fixture should decode with configured DLLs");
        assert!(decoded.pixels.width() > 0 && decoded.pixels.height() > 0);
        eprintln!(
            "RAN HEIC decode: {}x{}",
            decoded.pixels.width(),
            decoded.pixels.height()
        );
    }

    #[test]
    fn native_crop_and_transform_fixtures_charge_the_coded_frame() {
        let Some(directory) = std::env::var_os("FLIP_HEIF_TEST_DATA") else {
            eprintln!(
                "SKIP crop fixtures: set FLIP_HEIF_TEST_DATA to the libheif test data directory"
            );
            return;
        };
        for name in ["clap_cropped.avif", "clap_cropped_irot_imir.avif"] {
            let mut admitted = None;
            let decoded = decode_admitted(&PathBuf::from(&directory).join(name), |w, h| {
                admitted = Some((w, h));
                Ok(())
            })
            .unwrap();
            assert_eq!(admitted, Some((256, 256)), "{name}: charge before clap");
            assert_eq!((decoded.pixels.width(), decoded.pixels.height()), (64, 64));
        }
        eprintln!("RAN native crop, rotation/mirror, and coded-frame admission fixtures");
    }

    #[test]
    fn nclx_profiles_only_for_non_srgb_tags() {
        // ITU-T H.273 codes: primaries 1 BT.709, 2 unspecified, 9 BT.2020, 12 Display P3;
        // transfer 1 BT.709, 2 unspecified, 4 gamma 2.2, 13 sRGB.
        for (primaries, transfer) in [(1, 13), (2, 2), (1, 1), (2, 13)] {
            assert!(
                icc_for_nclx(primaries, transfer).unwrap().is_none(),
                "{primaries}/{transfer}"
            );
        }
        for (primaries, transfer) in [(12, 13), (9, 1), (1, 4), (2, 4)] {
            let icc = icc_for_nclx(primaries, transfer).unwrap().expect("profile");
            let parsed = moxcms::ColorProfile::new_from_slice(&icc).unwrap();
            assert!(parsed.red_trc.is_some(), "{primaries}/{transfer}");
        }
        assert!(icc_for_nclx(12, 255).is_err());
    }

    /// Reproducible synthetic codec-only timings. Run explicitly with --ignored --nocapture.
    #[test]
    #[ignore = "codec benchmark; run with the pinned native bundle"]
    fn avif_timings() {
        assert!(avif_tests_available());
        let dir = tempfile::tempdir().unwrap();
        // Optional sweep and retained outputs support recalibration without rerunning
        // the old encoder. See docs/validation.md, AVIF quality calibration.
        let qualities = std::env::var("FLIP_AVIF_BENCH_QUALITIES").unwrap_or_else(|_| "94".into());
        for quality in qualities.split(',').map(|q| q.parse::<i32>().unwrap()) {
            for (width, height) in [(1920, 1080), (4000, 3000)] {
                // Deterministic gradient with edges and texture, rather than a trivial solid frame.
                let pixels =
                    DynamicImage::ImageRgb8(image::RgbImage::from_fn(width, height, |x, y| {
                        image::Rgb([
                            (x.wrapping_mul(7) ^ y) as u8,
                            (x / 8 + y / 8) as u8,
                            (y.wrapping_mul(3) ^ (x / 32)) as u8,
                        ])
                    }));
                let start = std::time::Instant::now();
                let bytes = encode_avif(&pixels, quality, S444, None, None).unwrap();
                let encoding = start.elapsed();
                let size = bytes.len();
                let output_dir = std::env::var_os("FLIP_AVIF_BENCH_OUTPUT")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| dir.path().to_path_buf());
                let path = output_dir.join(format!("aom-{width}x{height}-q{quality}.avif"));
                std::fs::write(&path, bytes).unwrap();
                let start = std::time::Instant::now();
                let decoded = decode(&path).unwrap();
                let decoding = start.elapsed();
                assert_eq!(
                    (decoded.pixels.width(), decoded.pixels.height()),
                    (width, height)
                );
                let reference = pixels.to_rgb8();
                let output = decoded.pixels.to_rgb8();
                let squared_error: f64 = reference
                    .as_raw()
                    .iter()
                    .zip(output.as_raw())
                    .map(|(a, b)| (f64::from(*a) - f64::from(*b)).powi(2))
                    .sum();
                let mse = squared_error / reference.as_raw().len() as f64;
                let psnr = 10.0 * (255.0_f64.powi(2) / mse).log10();
                eprintln!(
                    "AVIF {width}x{height}: encode={encoding:?}, decode={decoding:?}, bytes={size}, RGB PSNR={psnr:.4} dB, quality={quality}, speed=6, threads=2"
                );
            }
        }
    }
}
