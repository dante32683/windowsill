//! Still and animated images through WIC: PNG, JPEG, GIF, WebP, HEIC, AVIF, BMP, TIFF, and camera raw,
//! with whatever codecs Windows has. Photos are turned upright from their EXIF orientation, and each
//! image is decoded at the size it's drawn rather than its full size. The wheel and Ctrl+= zoom in around
//! the pointer, up to `style::IMAGE_MAX_ZOOM` screen pixels per image pixel, and a drag pans.

use crate::{
    Content, Gfx, Kind, NavKey, Placement, Renderer, Size, backing,
    cursor::{self, Shape},
    gfx::rect,
    shared_file, style,
    zoom::{Panner, Zoom, clamp_pan, pan_about, zoomed},
};
use animation::{Animation, BGRA_BYTES_PER_PIXEL, GIF_BUFFER_BYTES, clear_gif_rect, gif_buffer_bytes, gif_rect};
use std::{
    path::{Path, PathBuf},
    sync::Once,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::GENERIC_READ,
        Graphics::{
            Direct2D::{
                Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT},
                D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, ID2D1Bitmap1,
                ID2D1DeviceContext,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::*,
        },
        System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToUInt16},
    },
    core::{HSTRING, Interface, Result},
};
use windows_numerics::{Matrix3x2, Vector2};

pub struct Image {
    /// The file, for the decode worker (`decode.rs`), which opens it again in its own apartment.
    path: PathBuf,
    /// Upright size in pixels.
    width: u32,
    height: u32,
    orient: WICBitmapTransformOptions,
    bitmap: Option<(ID2D1Bitmap1, u32)>,
    /// The decode under way on its worker, for a first or a bigger `bitmap`.
    pending: Option<decode::Pending>,
    /// Every decode worker was busy at the last ask (`decode::MAX_DECODES`): the card asks again after `DECODE_POLL`.
    waiting: bool,
    /// When the picture opened: the stand-in (`STAND_IN_AFTER`) and the card's hold (`HOLD_AT_MOST`) count from it.
    opened: Instant,
    /// The cached-thumbnail stand-in was asked for (once), and its lookup while it runs (`stand_in.rs`).
    stand_in_tried: bool,
    stand_in: Option<stand_in::Lookup>,
    /// The animation playing (GIF, APNG, or WebP); None for a still, or once an edit holds it still.
    animation: Option<Animation>,
    /// Lines for the host's log (`Content::take_log`).
    log: Vec<String>,
    /// Whether the picture draws over the checkerboard (`backing.rs`): None until the first decoded bitmap decides.
    backing: Option<bool>,
    max_zoom: f32,
    /// Enlarged pixels stay square from exactly `IMAGE_PIXELATED_ABOVE` on, not only past it: the card's markup editor
    /// shows a small capture at a whole zoom of 2x or more (`set_crisp`).
    crisp: bool,
    zoom: Zoom,
    /// Where the center of the image sits, measured from the center of the area, in DIPs.
    pan: (f32, f32),
    /// The spot the zoom holds still, measured from the center of the area: the pointer, or the center for keys.
    anchor: (f32, f32),
    /// The pointer over the content, in DIPs from its top-left corner.
    pointer: Option<(f32, f32)>,
    panner: Panner,
    /// The pan when the current press began.
    pan_origin: (f32, f32),
    /// Pixels per DIP at the last draw.
    scale: f32,
    /// The bitmap width whose decode failed, so a zoomed view keeps its blurrier bitmap instead of retrying every frame.
    failed_width: u32,
    /// The renderer `bitmap` belongs to: the one of the last draw (of `open` before the first).
    renderer: Renderer,
    /// Quarter turns clockwise `bitmap` is drawn with: Rotate turned the picture (`Content::turn`) after it was
    /// decoded, so the old bitmap shows turned until the next decode, which `orient` already turns.
    bitmap_turn: u8,
    /// The part of the picture shown, as left, top, right, bottom in upright image pixels (a markup edit's applied
    /// crop, `Content::set_window`); None shows it all.
    window: Option<[f32; 4]>,
    /// Opened ahead of an arrow (`open_ahead`) and not yet taken into use by a card (`prepare`).
    ahead: bool,
    /// The pixels of `bitmap`, with the width and orientation they were asked for, kept while the picture draws in
    /// software but wants the GPU (`needs_hardware`): the card is about to move (`preview_card`'s
    /// `spare::start_warming`), and the new device gets them at once instead of an empty place until a new decode.
    /// Only the picture's first decode is kept, until the move or the next decode (`collect`).
    for_move: Option<(decode::Pixels, u32, WICBitmapTransformOptions)>,
}

/// The most a picture decoded ahead of an arrow may hold, in bytes of BGRA (`open_ahead`): a card filling a 4K screen
/// is about 40 MiB; a bigger one decodes when it is shown instead. Two are held at most
/// (`preview_card`'s `MAX_AHEAD`).
const AHEAD_MAX_BYTES: u64 = 40 * 1024 * 1024;

/// A still image with more pixels than this asks the host for the GPU (`Content::needs_hardware`), fitted or zoomed.
/// Zooming redraws the whole bitmap, scaled with the cubic filter, every frame: measured on a desktop PC in a 2560x1440
/// card on a 154 Hz screen (`docs/performance.md`), the GPU draws every frame at any size; the software renderer
/// drops a sixth of the frames at 3.7 megapixels and a third to a half from 8 megapixels up, in stalls of 70 to 100
/// ms. Fitted, a 20 MP photo's bitmap costs the software renderer 10 to 15 ms a frame on a desktop PC (0.2 on the GPU),
/// so the card's own motions over it (the File info flyout) dropped frames; the GPU's memory was chosen (about 40
/// to 55 MiB more while it is open, given back by the quiet restart, `sill::recycle`) for smooth drawing
/// (2026-11-16).
const GPU_ABOVE_PIXELS: u64 = 4_000_000;

/// Codecs Windows ships as Store packages, which a process activates the first time it asks for one: WebP, and HEIF
/// (HEIC and AVIF photos). The first WebP decoder took 100 to 1,100 ms on a laptop (2.2 s once, busy), every later
/// one under 1 ms; making one empty decoder of each on a worker first brought a WebP open to 18 ms, for 1.5 MiB of
/// private memory (examples/codec_warm.rs). Camera raw isn't warmed: it is rare and its codec is large.
const STORE_CODECS: [windows::core::GUID; 2] = [GUID_ContainerFormatWebp, GUID_ContainerFormatHeif];
static CODEC_WARMUP: Once = Once::new();

/// Activates `STORE_CODECS` on a worker, once per process, so the first preview of such a file doesn't wait for it.
/// The activation outlives the worker and its empty decoders.
pub(crate) fn warm_codecs() {
    CODEC_WARMUP.call_once(|| {
        std::thread::spawn(|| {
            // SAFETY: this worker's own apartment, entered once; the factory and decoders are dropped before it ends.
            unsafe {
                if windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let Ok(wic) = windows::Win32::System::Com::CoCreateInstance::<_, IWICImagingFactory>(
                    &CLSID_WICImagingFactory,
                    None,
                    windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
                ) else {
                    return;
                };
                for codec in STORE_CODECS {
                    // A missing codec only means that format previews as before.
                    let _ = wic.CreateDecoder(&codec, std::ptr::null());
                }
            }
        });
    });
}

/// How often the card looks for a finished decode while one runs (`decode.rs`): one 60 Hz frame, so a picture
/// lands on the frame after its worker finishes. Only while a decode runs; an open picture is otherwise idle.
const DECODE_POLL: Duration = Duration::from_millis(16);

/// A picture whose decode hasn't landed this long after it opened draws Windows' cached thumbnail of the file in its
/// place (`stand_in.rs`), and the card shows with it. The suite's cohesion rule 1 (`docs/design.md`): work that
/// usually finishes in under 300 ms shows nothing, and the card stays hidden until its first frame is complete.
const STAND_IN_AFTER: Duration = Duration::from_millis(300);
/// The card shows at the latest this long after the picture opened, even with no picture yet (no cached thumbnail and
/// a decoder that is still working): a bound on how long Space can seem to do nothing. A chosen bound, well past the
/// slowest decode measured (a phone HEIC, about 450 ms on a desktop PC).
const HOLD_AT_MOST: Duration = Duration::from_millis(2000);

/// The largest bitmap Direct2D is sure to accept on a side.
const MAX_BITMAP_SIDE: u32 = 16384;
/// A zoomed view decodes the image whole, but no more than this many pixels (128 MiB of BGRA), so a huge file
/// can't balloon memory. Past it the bitmap is drawn enlarged.
const MAX_BITMAP_PIXELS: u64 = 32 * 1024 * 1024;
/// Most frames of an icon file looked at when choosing the largest (icon files hold a handful).
const MAX_ICON_FRAMES: u32 = 256;
/// Smallest difference from fit that counts as zoomed.
const ZOOM_EPSILON: f32 = 1e-3;

/// How far past fit the image may be zoomed: `IMAGE_MAX_ZOOM` screen pixels per image pixel, but never below fit.
fn zoom_limit(fit_w: f32, scale: f32, image_w: f32) -> f32 {
    let fit_pixels_per_pixel = fit_w * scale / image_w;
    (style::IMAGE_MAX_ZOOM / fit_pixels_per_pixel).max(1.0)
}

/// Pixels keep square edges once each is drawn bigger than `IMAGE_PIXELATED_ABOVE` screen pixels, or, when `crisp`,
/// from exactly that size on, so the markup editor's 2x is square too. Between 1x and 2x a picture stays smooth
/// either way: square pixels there come out unevenly sized.
fn sampling(pixels_per_pixel: f32, crisp: bool) -> D2D1_INTERPOLATION_MODE {
    let above = if crisp { style::IMAGE_PIXELATED_ABOVE - ZOOM_EPSILON } else { style::IMAGE_PIXELATED_ABOVE };
    if pixels_per_pixel > above { D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC }
}

/// The widest decode of a `width` x `height` image that stays inside the bitmap limits.
fn full_decode_width(width: u32, height: u32) -> u32 {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let shrink = (f64::from(MAX_BITMAP_SIDE) / w.max(h)).min((MAX_BITMAP_PIXELS as f64 / (w * h)).sqrt()).min(1.0);
    ((w * shrink).floor() as u32).max(1)
}

fn read_u16(reader: &IWICMetadataQueryReader, name: &str) -> Option<u16> {
    unsafe {
        let mut value = PROPVARIANT::default();
        reader.GetMetadataByName(&HSTRING::from(name), &mut value).ok()?;
        let n = PropVariantToUInt16(&value).ok();
        PropVariantClear(&mut value).ok()?;
        n
    }
}

/// EXIF orientation 1-8 as the WIC transform that makes the photo upright.
fn transform_for(orientation: u16) -> WICBitmapTransformOptions {
    let flip = WICBitmapTransformFlipHorizontal.0;
    WICBitmapTransformOptions(match orientation {
        2 => flip,
        3 => WICBitmapTransformRotate180.0,
        4 => WICBitmapTransformFlipVertical.0,
        5 => WICBitmapTransformRotate90.0 | flip,
        6 => WICBitmapTransformRotate90.0,
        7 => WICBitmapTransformRotate270.0 | flip,
        8 => WICBitmapTransformRotate270.0,
        _ => WICBitmapTransformRotate0.0,
    })
}

/// Rotate90 is 1 and Rotate270 is 3, so an odd rotation turns the image on its side.
fn turns_sideways(t: WICBitmapTransformOptions) -> bool {
    t.0 & 1 == 1
}

/// Quarter turns in one full turn.
const QUARTERS: u8 = 4;

/// A 2x2 integer matrix acting on (x, y), y pointing down.
type Matrix = [[i8; 2]; 2];

fn times(a: Matrix, b: Matrix) -> Matrix {
    let cell = |r: usize, c: usize| a[r][0] * b[0][c] + a[r][1] * b[1][c];
    [[cell(0, 0), cell(0, 1)], [cell(1, 0), cell(1, 1)]]
}

/// A WIC transform as the matrix it applies. WIC rotates first and then flips, which is how `transform_for` maps
/// EXIF 5 and 7 (the two diagonal mirrors).
fn matrix_of(t: WICBitmapTransformOptions) -> Matrix {
    const CLOCKWISE: Matrix = [[0, -1], [1, 0]];
    let mut m = [[1, 0], [0, 1]];
    for _ in 0..(t.0 & 3) {
        m = times(CLOCKWISE, m);
    }
    if t.0 & WICBitmapTransformFlipHorizontal.0 != 0 {
        m = times([[-1, 0], [0, 1]], m);
    }
    if t.0 & WICBitmapTransformFlipVertical.0 != 0 {
        m = times([[1, 0], [0, -1]], m);
    }
    m
}

/// The transform that shows a frame as `orient` does and then turns it `quarters` quarter turns clockwise: what a
/// file's orientation becomes after Rotate, so a turned preview decodes its old frame the way the saved file reads.
fn turned(orient: WICBitmapTransformOptions, quarters: u8) -> WICBitmapTransformOptions {
    let target = times(matrix_of(WICBitmapTransformOptions(i32::from(quarters % QUARTERS))), matrix_of(orient));
    // Each of the eight is a rotation (the low two bits), with or without a horizontal flip.
    (0..8)
        .map(|n| WICBitmapTransformOptions((n & 3) | if n >= 4 { WICBitmapTransformFlipHorizontal.0 } else { 0 }))
        .find(|&t| matrix_of(t) == target)
        .unwrap_or(orient)
}

/// `source` turned by `orient`, through an in-memory copy. WIC's flip-rotator reads a 90-degree turn one pixel
/// column at a time (and a 180 bottom row first), and a decoder or scaler under it decodes the image again for each
/// read: on a 20 MP photo that never finished in 45 s, which hung Peep after Rotate saved a sideways tag. A copy
/// answers any read at once. WIC's documentation for `IWICBitmapFlipRotator` warns of this.
fn rotate_buffered(
    wic: &IWICImagingFactory,
    source: &IWICBitmapSource,
    orient: WICBitmapTransformOptions,
) -> Result<IWICBitmapSource> {
    // SAFETY: plain WIC calls on valid objects; the rotator keeps its buffered source alive.
    unsafe {
        let buffered = wic.CreateBitmapFromSource(source, WICBitmapCacheOnLoad)?;
        let rotator = wic.CreateBitmapFlipRotator()?;
        rotator.Initialize(&buffered, orient)?;
        rotator.cast()
    }
}

/// Whether the frame's pixel format carries transparency (alpha, or a palette with a transparent entry). A format
/// WIC can't describe counts as having it, so its pixels decide.
fn has_alpha(wic: &IWICImagingFactory, frame: &IWICBitmapFrameDecode) -> bool {
    // SAFETY: plain WIC calls on valid objects.
    unsafe {
        let Ok(format) = frame.GetPixelFormat() else { return true };
        let Ok(info) = wic.CreateComponentInfo(&format).and_then(|info| info.cast::<IWICPixelFormatInfo2>()) else {
            return true;
        };
        info.SupportsTransparency().map_or(true, |yes| yes.as_bool())
    }
}

fn orientation(frame: &IWICBitmapFrameDecode) -> WICBitmapTransformOptions {
    let Ok(reader) = (unsafe { frame.GetMetadataQueryReader() }) else { return WICBitmapTransformRotate0 };
    let value = read_u16(&reader, "System.Photo.Orientation").unwrap_or(1);
    transform_for(value)
}

fn properties() -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: style::DIPS_PER_INCH,
        dpiY: style::DIPS_PER_INCH,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    }
}

/// Converts any WIC source to premultiplied BGRA for Direct2D.
pub(crate) fn to_pbgra(wic: &IWICImagingFactory, source: &IWICBitmapSource) -> Result<IWICBitmapSource> {
    unsafe {
        let converter = wic.CreateFormatConverter()?;
        converter.Initialize(
            source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeMedianCut,
        )?;
        converter.cast()
    }
}

/// Opens `path` for WIC through a stream that shares the file, so the preview doesn't block renaming or
/// deleting it, and long paths work (see `shared_file`). Codecs that can't read from a stream get the file name.
pub(crate) fn open_decoder(wic: &IWICImagingFactory, path: &Path) -> Result<IWICBitmapDecoder> {
    // SAFETY: plain WIC calls on valid objects; the decoder keeps the stream alive.
    unsafe {
        if let Ok(stream) = shared_file::open_stream(path)
            && let Ok(decoder) = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
        {
            return Ok(decoder);
        }
        let name = HSTRING::from(shared_file::extended(path).as_os_str());
        wic.CreateDecoderFromFilename(&name, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
    }
}

/// The frame to show: an icon file holds the same picture at several sizes, often smallest first, so take the
/// largest. Everything else shows frame 0.
fn pick_frame(decoder: &IWICBitmapDecoder) -> Result<IWICBitmapFrameDecode> {
    // SAFETY: plain WIC calls on valid objects; `GetSize` writes into the two locals.
    unsafe {
        let count = decoder.GetFrameCount()?;
        if count <= 1 || decoder.GetContainerFormat()? != GUID_ContainerFormatIco {
            return decoder.GetFrame(0);
        }
        let mut best = (0u64, 0u32);
        for index in 0..count.min(MAX_ICON_FRAMES) {
            let Ok(frame) = decoder.GetFrame(index) else { continue };
            let (mut w, mut h) = (0, 0);
            if frame.GetSize(&mut w, &mut h).is_ok() && u64::from(w) * u64::from(h) > best.0 {
                best = (u64::from(w) * u64::from(h), index);
            }
        }
        decoder.GetFrame(best.1)
    }
}

/// Where the picture is drawn in `area` DIPs, as (left, top, width, height), and the pan that puts it there: the
/// fit size `fit` (DIPs) times `zoom`, centered, then moved by `pan` held inside the area's edges. `draw` and
/// `placements` both use it, so the marks the preview card draws over a picture can't drift from it.
fn placed(fit: (f32, f32), zoom: f32, pan: (f32, f32), area: Size) -> ((f32, f32, f32, f32), (f32, f32)) {
    let (w, h) = (fit.0 * zoom, fit.1 * zoom);
    let pan = (clamp_pan(pan.0, w, area.w), clamp_pan(pan.1, h, area.h));
    (((area.w - w) / 2.0 + pan.0, (area.h - h) / 2.0 + pan.1, w, h), pan)
}

/// Where a whole picture of `natural` pixels sits, as left, top, right, bottom DIPs, when only its `window` (left,
/// top, right, bottom in its pixels) is drawn at `shown` (left, top, width, height): the window lands on `shown`, and
/// the rest of the picture, undrawn, extends past it at the same scale. A picture's marks map through this.
fn windowed_rect(shown: (f32, f32, f32, f32), window: [f32; 4], natural: (u32, u32)) -> [f32; 4] {
    let (x, y, w, _) = shown;
    let per_pixel = w / (window[2] - window[0]).max(f32::EPSILON);
    let (left, top) = (x - window[0] * per_pixel, y - window[1] * per_pixel);
    [left, top, left + natural.0 as f32 * per_pixel, top + natural.1 as f32 * per_pixel]
}

/// Whether an upright image of `width` x `height` can be decoded whole within the bitmap limits, as an edit's
/// save needs (`decode_upright`).
pub fn fits_whole_decode(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width.max(height) <= MAX_BITMAP_SIDE && u64::from(width) * u64::from(height) <= MAX_BITMAP_PIXELS
}

/// Decodes `path` whole and upright through the same chain the preview draws with (the shared-read decoder, the
/// frame `Image` shows, the EXIF orientation, the embedded profile to sRGB), into premultiplied BGRA: the pixels a
/// marked-up image is saved from, so they are the ones the user drew on. A GIF gives its first frame alone. Refuses
/// an image past the bitmap limits (`fits_whole_decode`). The calling thread needs COM initialized.
pub fn decode_upright(path: &Path) -> Result<IWICBitmap> {
    // SAFETY: plain WIC calls on objects made here; each out-parameter is a local that outlives its call.
    unsafe {
        let wic: IWICImagingFactory = windows::Win32::System::Com::CoCreateInstance(
            &CLSID_WICImagingFactory,
            None,
            windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
        )?;
        let decoder = open_decoder(&wic, path)?;
        let frame = pick_frame(&decoder)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        let orient = orientation(&frame);
        if !fits_whole_decode(width, height) {
            return Err(windows::core::Error::new(windows::Win32::Foundation::E_INVALIDARG, "image too large"));
        }
        let mut source: IWICBitmapSource = frame.cast()?;
        if orient != WICBitmapTransformRotate0 {
            source = rotate_buffered(&wic, &source, orient)?;
        }
        source = to_srgb(&wic, &frame, source);
        wic.CreateBitmapFromSource(&to_pbgra(&wic, &source)?, WICBitmapCacheOnLoad)
    }
}

/// Where an image of `w` x `h` pixels sits inside `area` DIPs: shrunk to fit, enlarged no further than
/// `max_zoom` screen pixels per image pixel, and centered.
pub(crate) fn place(w: f32, h: f32, area: Size, scale: f32, max_zoom: f32) -> (f32, f32, f32, f32) {
    let (nw, nh) = (w / scale, h / scale);
    let k = (area.w / nw).min(area.h / nh).min(max_zoom);
    let (dw, dh) = (nw * k, nh * k);
    ((area.w - dw) / 2.0, (area.h - dh) / 2.0, dw, dh)
}

impl Image {
    pub fn open(gfx: &Gfx, path: &Path) -> Result<Image> {
        Self::open_as(gfx, path, true).and_then(|image| image.ok_or_else(windows::core::Error::empty))
    }

    /// Opens the picture; with `play` false an animation is None, found from its headers without decoding a frame
    /// (`Animation::animated`), and the picture is always a still.
    fn open_as(gfx: &Gfx, path: &Path, play: bool) -> Result<Option<Image>> {
        unsafe {
            let decoder = open_decoder(&gfx.wic, path)?;
            let frame = pick_frame(&decoder)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height)?;
            if width == 0 || height == 0 {
                return Err(windows::core::Error::empty());
            }
            let orient = orientation(&frame);
            if turns_sideways(orient) {
                (width, height) = (height, width);
            }
            let mut log = Vec::new();
            let animation = if play {
                Animation::open(gfx, decoder, path, &mut log)
            } else if Animation::animated(&decoder, path) {
                return Ok(None);
            } else {
                None
            };
            let backing = match &animation {
                Some(animation) => {
                    let (w, h) = animation.size();
                    Some(backing::wants_buffer(animation.pixels(), w, h, w as usize * BGRA_BYTES_PER_PIXEL))
                }
                // A format with no alpha covers any backing: no need to look at its pixels.
                None if !has_alpha(&gfx.wic, &frame) => Some(false),
                None => None,
            };
            Ok(Some(Image {
                path: path.to_path_buf(),
                width,
                height,
                orient,
                bitmap: None,
                pending: None,
                waiting: false,
                opened: Instant::now(),
                stand_in_tried: false,
                stand_in: None,
                animation,
                log,
                backing,
                max_zoom: 1.0,
                crisp: false,
                zoom: Zoom::new(),
                pan: (0.0, 0.0),
                anchor: (0.0, 0.0),
                pointer: None,
                panner: Panner::default(),
                pan_origin: (0.0, 0.0),
                scale: 1.0,
                failed_width: 0,
                renderer: gfx.renderer,
                bitmap_turn: 0,
                window: None,
                ahead: false,
                for_move: None,
            }))
        }
    }

    /// A still picture opened ahead of an arrow, its decode started now at the width it fits `room` (DIPs, at
    /// `scale`) at, below normal priority (`decode.rs`). None for an animation (it decodes as it plays; none of it is
    /// decoded here), a picture that can't be opened, one whose decode would hold more than `AHEAD_MAX_BYTES`, or
    /// when no decode worker is free for it (`decode::Pending::start`).
    pub(crate) fn open_ahead(gfx: &Gfx, path: &Path, room: Size, scale: f32) -> Option<Image> {
        let mut image = Image::open_as(gfx, path, false).ok()??;
        let (_, _, fit_w, fit_h) = image.fit_rect(room, scale);
        let (w, h) = ((fit_w * scale).ceil() as u64, (fit_h * scale).ceil() as u64);
        if w * h * BGRA_BYTES_PER_PIXEL as u64 > AHEAD_MAX_BYTES {
            return None;
        }
        image.ahead = true;
        image.request((w as u32).clamp(1, image.width));
        image.pending.is_some().then_some(image)
    }

    /// The size the picture is laid out at: the animation's canvas, else the (upright) first frame.
    fn natural(&self) -> (u32, u32) {
        self.animation.as_ref().map_or((self.width, self.height), Animation::size)
    }

    /// The view is zoomed past fit, or on its way there.
    fn zoomed_in(&self) -> bool {
        self.zoom.value() > 1.0 + ZOOM_EPSILON || self.zoom.target() > 1.0 + ZOOM_EPSILON
    }

    /// The part of the picture shown, in upright image pixels (`window`, else all of it).
    fn shown_part(&self) -> [f32; 4] {
        let (w, h) = self.natural();
        self.window.unwrap_or([0.0, 0.0, w as f32, h as f32])
    }

    /// The shown part's size in image pixels: what the layout, the zoom limit, and the sampling go by.
    fn shown_pixels(&self) -> (f32, f32) {
        let [left, top, right, bottom] = self.shown_part();
        (right - left, bottom - top)
    }

    /// Where the shown part sits in `area` at fit (zoom 1): x, y, width, height.
    fn fit_rect(&self, area: Size, scale: f32) -> (f32, f32, f32, f32) {
        let (w, h) = self.shown_pixels();
        place(w, h, area, scale, self.max_zoom)
    }

    /// How big the image is drawn now, in DIPs.
    fn shown(&self, area: Size) -> (f32, f32) {
        let (_, _, w, h) = self.fit_rect(area, self.scale);
        let z = self.zoom.value();
        (w * z, h * z)
    }

    /// True when the zoomed image is bigger than the area, so a drag can move it.
    fn pannable(&self, area: Size) -> bool {
        let (w, h) = self.shown(area);
        w > area.w + ZOOM_EPSILON || h > area.h + ZOOM_EPSILON
    }

    /// Moves the pan by the same step the zoom took, so the anchor stays under the pointer.
    fn rezoom(&mut self, before: f32, after: f32) {
        if before != after {
            self.pan = (pan_about(self.pan.0, self.anchor.0, before, after), pan_about(self.pan.1, self.anchor.1, before, after));
        }
    }

    /// Aims the zoom at `target`, holding the spot `anchor` (from the area's center) still. True if it changed.
    fn zoom_to(&mut self, target: f32, anchor: (f32, f32), area: Size) -> bool {
        let (_, _, fit_w, _) = self.fit_rect(area, self.scale);
        let target = target.clamp(1.0, zoom_limit(fit_w, self.scale, self.shown_pixels().0));
        if (target - self.zoom.target()).abs() < f32::EPSILON {
            return false;
        }
        self.anchor = anchor;
        let before = self.zoom.value();
        self.zoom.aim(target);
        // With animations off the zoom jumped, and no frame will step it.
        self.rezoom(before, self.zoom.value());
        true
    }

    /// The grab hand while the image can be panned, else the arrow, whenever the pointer is over the content.
    fn show_cursor(&self, area: Size) {
        if self.pointer.is_some() {
            cursor::set(if self.panner.dragging() {
                Shape::Grabbing
            } else if self.pannable(area) {
                Shape::Grab
            } else {
                Shape::Arrow
            });
        }
    }

    /// Takes the worker's answer once it has one: a bitmap at least as wide as the one shown replaces it, and a
    /// failure keeps the smaller bitmap (enlarged) or, with none, fails the preview. An answer for the orientation
    /// before Rotate is dropped; the next draw asks again.
    fn collect(&mut self, dc: &ID2D1DeviceContext) -> Result<()> {
        let Some(pending) = &self.pending else { return Ok(()) };
        let Some(answer) = pending.take() else { return Ok(()) };
        let (width, orient) = (pending.width, pending.orient);
        self.pending = None;
        match answer {
            Ok(_) if orient != self.orient => {}
            Ok(pixels) => {
                let size = D2D_SIZE_U { width: pixels.size.0, height: pixels.size.1 };
                // SAFETY: `data` holds `size` rows `stride` bytes apart, premultiplied BGRA as `properties` says.
                let bitmap = unsafe { dc.CreateBitmap(size, Some(pixels.data.as_ptr().cast()), pixels.stride(), &properties())? };
                self.log.push(format!("picture decoded {} px wide on a worker in {} ms", pixels.size.0, pixels.took.as_millis()));
                self.backing = self.backing.or(pixels.backing);
                if self.bitmap.as_ref().is_none_or(|(_, have)| *have <= width) {
                    // Only the first picture is kept for the move: the card moves within moments of it or never
                    // (no GPU device), and a later, larger decode (a zoom) drops the copy rather than holding one.
                    let first = self.bitmap.is_none();
                    self.bitmap = Some((bitmap, width));
                    self.bitmap_turn = 0;
                    self.for_move = (first && self.needs_hardware()).then_some((pixels, width, orient));
                }
            }
            // Keep showing the smaller bitmap, enlarged, rather than losing the whole preview.
            Err(_) if self.bitmap.is_some() => self.failed_width = width,
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Starts the cached-thumbnail lookup once the decode has run `STAND_IN_AFTER` without a picture (a step starts
    /// it at once, `prepare`), and from `STAND_IN_AFTER` on draws its answer in the picture's place if the decode
    /// still hasn't landed.
    fn stand_in(&mut self, dc: &ID2D1DeviceContext) -> Result<()> {
        if self.bitmap.is_some() {
            self.stand_in = None;
            return Ok(());
        }
        let late = self.opened.elapsed() >= STAND_IN_AFTER;
        if !self.stand_in_tried && late {
            self.start_stand_in();
        }
        let Some(lookup) = self.stand_in.as_ref().filter(|lookup| late && lookup.finished()) else { return Ok(()) };
        let thumb = lookup.take();
        self.stand_in = None;
        let Some(thumb) = thumb else {
            self.log.push("picture stand-in: no cached thumbnail".into());
            return Ok(());
        };
        let size = D2D_SIZE_U { width: thumb.width, height: thumb.height };
        let stride = thumb.width * BGRA_BYTES_PER_PIXEL as u32;
        // SAFETY: `bgra` holds `size` rows `stride` bytes apart, premultiplied BGRA as `properties` says.
        let bitmap = unsafe { dc.CreateBitmap(size, Some(thumb.bgra.as_ptr().cast()), stride, &properties())? };
        self.log.push(format!("picture stand-in: cached thumbnail {} px wide", thumb.width));
        self.bitmap = Some((bitmap, thumb.width));
        self.bitmap_turn = 0;
        Ok(())
    }

    fn start_stand_in(&mut self) {
        self.stand_in_tried = true;
        self.stand_in = stand_in::Lookup::start(&self.path);
    }

    /// Whether the stand-in may show now: its lookup found a thumbnail and the decode has run `STAND_IN_AFTER`.
    fn stand_in_due(&self) -> bool {
        self.opened.elapsed() >= STAND_IN_AFTER && self.stand_in.as_ref().is_some_and(stand_in::Lookup::found)
    }

    /// Asks the worker for the picture `want` pixels wide, unless a decode is already under way (a bigger one is
    /// asked for once it lands).
    fn request(&mut self, want: u32) {
        self.waiting = false;
        if self.pending.is_some() {
            return;
        }
        let request = decode::Request {
            path: self.path.clone(),
            upright: (self.width, self.height),
            orient: self.orient,
            width: want,
            judge: self.backing.is_none(),
            ahead: self.ahead,
        };
        match decode::Pending::start(request) {
            Ok(Some(pending)) => self.pending = Some(pending),
            Ok(None) => self.waiting = true,
            Err(error) => {
                self.log.push(format!("picture decode worker didn't start: {error}"));
                self.failed_width = want;
            }
        }
    }
}

impl Content for Image {
    fn fit(&self, room: Size, scale: f32) -> Size {
        let (_, _, w, h) = self.fit_rect(room, scale);
        Size { w, h }
    }

    fn set_max_zoom(&mut self, zoom: f32) {
        self.max_zoom = zoom.max(1.0);
    }

    fn max_zoom(&self) -> f32 {
        self.max_zoom
    }

    fn set_crisp(&mut self, crisp: bool) {
        self.crisp = crisp;
    }

    fn kind(&self) -> Kind {
        Kind::Image
    }

    /// A large still image on the software renderer (`GPU_ABOVE_PIXELS`). The host opens it on the GPU, or moves
    /// its drawing there, and the next `draw` decodes for that device; the zoom and pan carry over. A host with no
    /// GPU device keeps drawing it in software.
    /// Ready once the next draw has a picture (the decode has landed, or the stand-in is due), an animation, or a
    /// failed decode to report, or once `HOLD_AT_MOST` has passed.
    fn decoding(&self) -> bool {
        self.pending.as_ref().is_some_and(|pending| !pending.finished())
    }

    fn ready(&self) -> bool {
        self.bitmap.is_some()
            || self.pending.as_ref().is_some_and(decode::Pending::finished)
            || self.stand_in_due()
            || self.animation.is_some()
            || self.failed_width != 0
            || self.opened.elapsed() >= HOLD_AT_MOST
    }

    /// Starts the decode at the width the picture fits `room` at (as `draw` would ask for at fit) and the stand-in
    /// lookup, so a step's hold ends as soon as either is ready.
    fn prepare(&mut self, room: Size, scale: f32) {
        if std::mem::take(&mut self.ahead) {
            // A card took this picture into use: its waits count from now, and its decode is no longer background.
            self.opened = Instant::now();
            if let Some(pending) = &self.pending {
                pending.hurry();
            }
        }
        if self.animation.is_some()
            || self.bitmap.is_some()
            || self.failed_width != 0
            || self.pending.as_ref().is_some_and(decode::Pending::finished)
        {
            return;
        }
        let (_, _, fit_w, _) = self.fit_rect(room, scale);
        self.request(((fit_w * scale).ceil() as u32).clamp(1, self.width));
        if !self.stand_in_tried {
            self.start_stand_in();
        }
    }

    fn needs_hardware(&self) -> bool {
        self.renderer == Renderer::Software
            && self.animation.is_none()
            && u64::from(self.width) * u64::from(self.height) > GPU_ABOVE_PIXELS
    }

    fn facts(&self) -> Option<String> {
        crate::facts::join([
            Some(crate::facts::dimensions(self.width, self.height)),
            self.animation.as_ref().map(|a| crate::facts::count(a.count() as usize, "frame", "frames")),
        ])
    }

    fn take_log(&mut self) -> Vec<String> {
        if let Some(note) = self.animation.as_mut().and_then(Animation::take_note) {
            self.log.push(note);
        }
        std::mem::take(&mut self.log)
    }

    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()> {
        if self.renderer != gfx.renderer {
            // The host moved to another device (`needs_hardware`): the bitmap belonged to the old one. The pixels kept
            // for the move go up again; otherwise the next decode fills the place.
            if self.for_move.as_ref().is_some_and(|(_, _, orient)| *orient != self.orient) {
                self.for_move = None;
            }
            let moved = match &self.for_move {
                Some((pixels, width, _)) => {
                    let size = D2D_SIZE_U { width: pixels.size.0, height: pixels.size.1 };
                    // SAFETY: `data` holds `size` rows `stride` bytes apart, premultiplied BGRA as `properties` says.
                    // A failed upload is the draw's error, with the pixels and the old renderer kept: the card's
                    // first frame after a move then moves it back (`settle_move`), and this draw runs again there.
                    let bitmap =
                        unsafe { dc.CreateBitmap(size, Some(pixels.data.as_ptr().cast()), pixels.stride(), &properties())? };
                    Some((bitmap, *width))
                }
                None => None,
            };
            self.renderer = gfx.renderer;
            self.bitmap = moved;
            self.bitmap_turn = 0;
            self.failed_width = 0;
        }
        if self.renderer == Renderer::Hardware {
            self.for_move = None;
        }
        let (mut dpi, mut _y) = (style::DIPS_PER_INCH, style::DIPS_PER_INCH);
        unsafe { dc.GetDpi(&mut dpi, &mut _y) };
        let scale = dpi / style::DIPS_PER_INCH;
        self.scale = scale;
        let (before, after) = self.zoom.step();
        self.rezoom(before, after);
        let (shown_w, _) = self.shown_pixels();
        let (_, _, fit_w, fit_h) = self.fit_rect(size, scale);
        let ((x, y, w, h), pan) = placed((fit_w, fit_h), self.zoom.value(), self.pan, size);
        self.pan = pan;
        let dest = rect(x, y, x + w, y + h);
        let mode = sampling(w * scale / shown_w, self.crisp);
        self.show_cursor(size);
        if let Some(animation) = &mut self.animation {
            if self.backing == Some(true) {
                backing::draw(dc, dest)?;
            }
            return animation.draw(dc, dest, mode);
        }
        // Zooming in decodes the image whole once, rather than again at every step of the zoom. At fit, the whole
        // picture is decoded wide enough for the shown part to fill its place.
        let want = if self.zoomed_in() {
            full_decode_width(self.width, self.height)
        } else {
            ((fit_w * scale * self.width as f32 / shown_w).ceil() as u32).clamp(1, self.width)
        };
        self.collect(dc)?;
        if self.bitmap.as_ref().is_none_or(|(_, have)| *have < want) && self.failed_width != want {
            self.request(want);
        }
        self.stand_in(dc)?;
        // Until the first decode lands the picture's place stays empty: the card's own surface shows.
        let Some((bitmap, have)) = self.bitmap.as_ref() else { return Ok(()) };
        if self.backing == Some(true) {
            backing::draw(dc, dest)?;
        }
        if self.bitmap_turn != 0 {
            // Decoded before Rotate turned the picture (`turn`): drawn turned into the same place, around its center.
            // With a window (a markup edit's crop, set after the edit turned the picture) the whole picture is drawn
            // where it reaches past the shown part (`windowed_rect`), clipped to that part.
            let [left, top, right, bottom] = windowed_rect((x, y, w, h), self.shown_part(), self.natural());
            let (cx, cy) = ((left + right) / 2.0, (top + bottom) / 2.0);
            let (ww, wh) = (right - left, bottom - top);
            let (bw, bh) = if self.bitmap_turn % 2 == 1 { (wh, ww) } else { (ww, wh) };
            let quarter_degrees = 90.0 * f32::from(self.bitmap_turn);
            // SAFETY: drawing calls on the context of the open drawing session; the transform and clip are put back.
            unsafe {
                let mut outer = Matrix3x2::default();
                dc.GetTransform(&mut outer);
                let clipped = self.window.is_some();
                if clipped {
                    dc.PushAxisAlignedClip(&dest, D2D1_ANTIALIAS_MODE_ALIASED);
                }
                dc.SetTransform(&(Matrix3x2::rotation_around(quarter_degrees, Vector2 { X: cx, Y: cy }) * outer));
                let turned = rect(cx - bw / 2.0, cy - bh / 2.0, cx + bw / 2.0, cy + bh / 2.0);
                dc.DrawBitmap(bitmap, Some(&turned), 1.0, mode, None, None);
                dc.SetTransform(&outer);
                if clipped {
                    dc.PopAxisAlignedClip();
                }
            }
            return Ok(());
        }
        // The shown part, in the bitmap's own pixels (it may be decoded smaller than the picture).
        let source = self.window.map(|[left, top, right, bottom]| {
            let k = *have as f32 / self.width as f32;
            rect(left * k, top * k, right * k, bottom * k)
        });
        unsafe { dc.DrawBitmap(bitmap, Some(&dest), 1.0, mode, source.as_ref().map(|s| s as *const _), None) };
        Ok(())
    }

    fn wheel(&mut self, notches: f32, size: Size) -> bool {
        let anchor = self.pointer.map_or((0.0, 0.0), |(px, py)| (px - size.w / 2.0, py - size.h / 2.0));
        let (_, _, fit_w, _) = self.fit_rect(size, self.scale);
        let limit = zoom_limit(fit_w, self.scale, self.shown_pixels().0);
        self.zoom_to(zoomed(self.zoom.target(), notches, 1.0, limit), anchor, size)
    }

    fn key(&mut self, key: NavKey, size: Size) -> bool {
        let target = match key {
            NavKey::ZoomIn => zoomed(self.zoom.target(), 1.0, 1.0, f32::MAX),
            NavKey::ZoomOut => zoomed(self.zoom.target(), -1.0, 1.0, f32::MAX),
            NavKey::ZoomFit => 1.0,
            _ => return false,
        };
        self.zoom_to(target, (0.0, 0.0), size)
    }

    fn pointer_down(&mut self, x: f32, y: f32, size: Size) -> bool {
        if self.pannable(size) {
            self.panner.press((x, y));
            self.pan_origin = self.pan;
        }
        false
    }

    fn pointer_up(&mut self, _x: f32, _y: f32, size: Size) -> crate::Click {
        self.panner.release();
        self.show_cursor(size);
        crate::Click::None
    }

    fn cancel_pointer(&mut self) -> bool {
        self.panner.release();
        false
    }

    fn hover(&mut self, at: Option<(f32, f32)>, size: Size) -> bool {
        self.pointer = at;
        let Some(at) = at else { return false };
        let dragged = self.panner.moved(at, self.scale);
        if let Some(drag) = &dragged {
            // Clamped here, not only when drawing, so pulling past an edge and back reverses at once.
            let (w, h) = self.shown(size);
            self.pan =
                (clamp_pan(self.pan_origin.0 + drag.delta.0, w, size.w), clamp_pan(self.pan_origin.1 + drag.delta.1, h, size.h));
        }
        self.show_cursor(size);
        dragged.is_some()
    }

    fn due(&self) -> Option<Instant> {
        // A decode under way is checked every `DECODE_POLL`, and drawn as soon as it has landed.
        let decoding = match &self.pending {
            Some(pending) if pending.finished() => Some(Instant::now()),
            Some(_) => Some(Instant::now() + DECODE_POLL),
            None => self.waiting.then(|| Instant::now() + DECODE_POLL),
        };
        // The stand-in's moment, and its lookup's answer, while there is no picture to show yet. A picture read ahead
        // isn't drawn, so it has no stand-in until a card takes it (`prepare`); its moment would be past for good and
        // keep the host's loop spinning.
        let stand_in = match &self.stand_in {
            _ if self.ahead => None,
            Some(lookup) if lookup.finished() => Some(Instant::now().max(self.opened + STAND_IN_AFTER)),
            Some(_) => Some(Instant::now() + DECODE_POLL),
            None => (self.bitmap.is_none() && !self.stand_in_tried).then_some(self.opened + STAND_IN_AFTER),
        };
        [self.animation.as_ref().and_then(Animation::next_at), self.zoom.moving().then(Instant::now), decoding, stand_in]
            .into_iter()
            .flatten()
            .min()
    }

    fn placements(&self, size: Size) -> Vec<Placement> {
        let (_, _, fit_w, fit_h) = self.fit_rect(size, self.scale);
        let ((x, y, w, h), _) = placed((fit_w, fit_h), self.zoom.value(), self.pan, size);
        vec![Placement { part: 0, rect: windowed_rect((x, y, w, h), self.shown_part(), self.natural()), pixels: self.natural() }]
    }

    fn set_window(&mut self, window: Option<[f32; 4]>) -> bool {
        // An animation has no single picture to crop; edits hold it still first (`hold_still`).
        let (w, h) = self.natural();
        let window = window
            .filter(|_| self.animation.is_none())
            .map(|[l, t, r, b]| [l.clamp(0.0, w as f32), t.clamp(0.0, h as f32), r.clamp(0.0, w as f32), b.clamp(0.0, h as f32)])
            .filter(|[l, t, r, b]| r - l >= 1.0 && b - t >= 1.0 && (*l, *t, *r, *b) != (0.0, 0.0, w as f32, h as f32));
        if window == self.window {
            return false;
        }
        self.window = window;
        // The new part starts at fit, centered: the old zoom and pan were for another shape.
        self.zoom = Zoom::new();
        self.pan = (0.0, 0.0);
        self.panner.release();
        true
    }

    fn hold_still(&mut self) -> bool {
        // The first frame alone, decoded like a still image: what `decode_upright` saves from. For an APNG whose
        // default image sits outside the animation, that is the default image, which is also what WIC and the save read.
        self.animation.take().is_some()
    }

    /// Turns the picture without decoding: the next decode reads the old frame through the turned orientation
    /// (`turned`), which is how the saved file reads, and until then the bitmap already decoded is drawn turned. The
    /// view goes back to fit. An animation or a cropped edit view doesn't turn (the card's Rotate offers neither, and
    /// the edit row's clears the window first and sets the turned one after, `preview-card/src/edit_rotate.rs`).
    fn turn(&mut self, quarters: u8) -> bool {
        if self.animation.is_some() || self.window.is_some() {
            return false;
        }
        let quarters = quarters % QUARTERS;
        self.orient = turned(self.orient, quarters);
        if quarters % 2 == 1 {
            (self.width, self.height) = (self.height, self.width);
            // The bitmap's width in the turned picture is its old height, so the next draw at fit keeps it.
            if let Some((_, have)) = self.bitmap.as_mut() {
                *have = ((f64::from(*have) * f64::from(self.width) / f64::from(self.height)).round() as u32).max(1);
            }
        }
        self.bitmap_turn = (self.bitmap_turn + quarters) % QUARTERS;
        self.zoom = Zoom::new();
        self.pan = (0.0, 0.0);
        self.panner.release();
        self.failed_width = 0;
        true
    }
}

mod animation;
mod color;
#[cfg(test)]
use color::names_srgb;
pub(crate) use color::{apply_profile, color_profile, to_srgb};
mod decode;
mod frames;
mod stand_in;

#[cfg(test)]
mod tests;
