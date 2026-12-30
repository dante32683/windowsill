//! Windows Graphics Capture for the frames, and a Media Foundation sink writer with the hardware HEVC encoder (AV1,
//! then H.264, when the one before it is unavailable or this PC couldn't play it back), all at constant quality so a still screen costs far fewer bits
//! than a busy one.

use super::audio;
use std::{
    mem::ManuallyDrop,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Graphics::{
        Capture::{
            Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
            GraphicsCaptureItem, GraphicsCaptureSession,
        },
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
                ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
            },
            Dxgi::{
                Common::DXGI_FORMAT_B8G8R8A8_UNORM, Common::DXGI_RATIONAL, Common::DXGI_SAMPLE_DESC, CreateDXGIFactory1,
                IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
            },
            Gdi::HMONITOR,
        },
        Media::MediaFoundation::*,
        System::Com::CoTaskMemFree,
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
    },
    core::{HSTRING, IInspectable, Interface, Result},
};

pub const FPS: u32 = 60;
/// One frame in Media Foundation's 100 ns units.
pub const FRAME_100NS: i64 = 10_000_000 / FPS as i64;

/// An adapter's identity, the two halves of its `LUID`.
type AdapterId = (u32, i32);

pub struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    manager: IMFDXGIDeviceManager,
    adapter: AdapterId,
}

/// The adapter that drives `monitor` (one of its outputs is that monitor), or None when none says so.
fn adapter_driving(monitor: HMONITOR) -> Option<IDXGIAdapter1> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut index = 0;
        // EnumAdapters1 and EnumOutputs fail with DXGI_ERROR_NOT_FOUND after the last one.
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let mut output = 0;
            while let Ok(candidate) = adapter.EnumOutputs(output) {
                output += 1;
                if candidate.GetDesc().is_ok_and(|desc| desc.Monitor == monitor) {
                    return Some(adapter);
                }
            }
        }
        None
    }
}

fn adapter_id(adapter: &IDXGIAdapter) -> Result<AdapterId> {
    let luid = unsafe { adapter.GetDesc()? }.AdapterLuid;
    Ok((luid.LowPart, luid.HighPart))
}

impl Gpu {
    /// A device on the adapter that drives `monitor`, so capture frames stay on the GPU that makes them (a hybrid
    /// laptop's integrated GPU drives its panel while the default adapter may be the discrete one). The default
    /// adapter when no adapter claims the monitor.
    pub fn new(monitor: HMONITOR) -> Result<Gpu> {
        unsafe {
            let driving: Option<IDXGIAdapter> = adapter_driving(monitor).and_then(|adapter| adapter.cast().ok());
            // With an explicit adapter, D3D11CreateDevice requires the driver type to be UNKNOWN.
            let driver = if driving.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                driving.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            // D3D11CreateDevice fills both out-parameters whenever it returns Ok.
            let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());
            // Media Foundation uses the device from its own threads too. The return value is the previous
            // setting, not an error.
            let _ = context.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            // Filled whenever MFCreateDXGIDeviceManager returns Ok.
            let manager = manager.unwrap();
            manager.ResetDevice(&device, token)?;
            let adapter = adapter_id(&device.cast::<IDXGIDevice>()?.GetAdapter()?)?;
            Ok(Gpu { device, context, winrt, manager, adapter })
        }
    }

    /// Whether this device is on the adapter that drives `monitor` (or no adapter claims it), so it needn't be remade.
    pub fn suits(&self, monitor: HMONITOR) -> bool {
        match adapter_driving(monitor).and_then(|adapter| adapter_id(&adapter.cast().ok()?).ok()) {
            Some(driving) => driving == self.adapter,
            None => true,
        }
    }

    /// A new texture holding `crop` of `frame`, or None when the crop doesn't fit the frame (the screen changed size).
    pub fn crop(&self, frame: &ID3D11Texture2D, crop: Crop) -> Result<Option<ID3D11Texture2D>> {
        unsafe {
            let mut source = D3D11_TEXTURE2D_DESC::default();
            frame.GetDesc(&mut source);
            if crop.x < 0 || crop.y < 0 || (crop.x + crop.w) as u32 > source.Width || (crop.y + crop.h) as u32 > source.Height {
                return Ok(None);
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: crop.w as u32,
                Height: crop.h as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut texture = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            // Filled whenever CreateTexture2D returns Ok with an out-parameter.
            let texture = texture.unwrap();
            let area = D3D11_BOX {
                left: crop.x as u32,
                top: crop.y as u32,
                front: 0,
                right: (crop.x + crop.w) as u32,
                bottom: (crop.y + crop.h) as u32,
                back: 1,
            };
            self.context.CopySubresourceRegion(&texture, 0, 0, 0, 0, frame, 0, Some(&area));
            Ok(Some(texture))
        }
    }
}

/// The recorded part of the monitor, in the monitor's pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crop {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub struct Capture {
    pub monitor: HMONITOR,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    /// Set by the item's `Closed` event (from another thread) when the monitor goes away.
    closed: Arc<AtomicBool>,
    _item: GraphicsCaptureItem,
}

/// One captured screen. Its pool buffer goes back for reuse when it's dropped.
pub struct Frame(Direct3D11CaptureFrame);

impl Frame {
    pub fn texture(&self) -> Result<ID3D11Texture2D> {
        let access: IDirect3DDxgiInterfaceAccess = self.0.Surface()?.cast()?;
        unsafe { access.GetInterface::<ID3D11Texture2D>() }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // Returns the buffer to the pool early; if Close fails, the frame's own release does it a moment later.
        let _ = self.0.Close();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // Close, not just release: the capture system holds the session (and through it the frame pool, its
        // buffers, and the graphics device) until it is closed. Without this each recording left about 65-105 MB of
        // private memory and 20 threads behind at idle (the glimpse-idle-memory script on a desktop PC, 2026-11-15:
        // 112 MB after one recording, 178 MB after two; 13 MB with it). Best effort; a failed close leaves it to
        // the release.
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Capture {
    pub fn start(gpu: &Gpu, monitor: HMONITOR) -> Result<Capture> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor)?;
            let size = item.Size()?;
            let closed = Arc::new(AtomicBool::new(false));
            let flag = closed.clone();
            // The item closes when its monitor is unplugged or the display is torn down; frames stop for good then.
            item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                flag.store(true, Ordering::Release);
                Ok(())
            }))?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &gpu.winrt,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                POOL_BUFFERS,
                size,
            )?;
            let session = pool.CreateCaptureSession(&item)?;
            // Without these, Windows draws a yellow border around the screen and may send frames faster than 60 fps.
            // All are cosmetic or pacing hints that older Windows builds lack, so a refusal just keeps the default.
            if let Ok(asking) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
                let _ = asking.join();
            }
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: FRAME_100NS });
            session.StartCapture()?;
            Ok(Capture { monitor, pool, session, size, closed, _item: item })
        }
    }

    /// Whether the captured monitor went away, so no more frames will come.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn size_px(&self) -> (i32, i32) {
        (self.size.Width, self.size.Height)
    }

    /// The newest frame since the last call, if the screen changed. Older ones go back to the pool at once.
    pub fn next(&mut self, gpu: &Gpu) -> Result<Option<Frame>> {
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            newest = Some(Frame(frame));
        }
        let Some(frame) = newest else { return Ok(None) };
        let size = frame.0.ContentSize()?;
        if size != self.size {
            self.size = size;
            self.pool.Recreate(&gpu.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, POOL_BUFFERS, size)?;
        }
        Ok(Some(frame))
    }
}

/// Finds the first codec in `order` whose encoder really encodes, with a throwaway file, and returns `order` from
/// there on. Loading the encoder and its driver this way also makes the real one start several times faster.
/// Building a writer isn't proof: an encoder can accept its media types and still fail on the first frame, so each
/// candidate encodes one. When none works the whole order comes back, and the recording reports the error.
pub fn warm<'a>(gpu: &Gpu, (w, h): (i32, i32), order: &'a [Codec], cancelled: &AtomicBool) -> &'a [Codec] {
    static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
    let probe_id = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("glimpse-warm-{}-{probe_id}.mp4", std::process::id()));
    let working = order.iter().position(|&codec| {
        if cancelled.load(Ordering::Relaxed) {
            return true;
        }
        match probe(gpu, &path, w & !1, h & !1, codec) {
            Ok(()) => true,
            Err(e) => {
                crate::app::log(&format!("{} encoder failed its test frame: {e}", codec.name()));
                false
            }
        }
    });
    // Each warm-up owns its probe, including when a cancelled native initialization is still returning.
    let _ = std::fs::remove_file(path);
    &order[working.unwrap_or(0)..]
}

/// Encodes one blank frame and a moment of silence with `codec` into `path`.
fn probe(gpu: &Gpu, path: &Path, w: i32, h: i32, codec: Codec) -> Result<()> {
    let writer = Writer::with_codec(gpu, path, w, h, codec, codec.quality())?;
    let blank = vec![0u8; (w * h) as usize * BGRA_BYTES];
    writer.video(&bgra_texture(gpu, w, h, &blank)?, 0)?;
    writer.audio(&vec![0i16; audio::CHANNELS as usize * PROBE_SILENCE_FRAMES], 0)?;
    writer.finish()
}

/// Audio frames of silence the probe writes: 10 ms at 48 kHz, enough that the MP4 muxer has sound to pair with.
const PROBE_SILENCE_FRAMES: usize = 480;
const BGRA_BYTES: usize = 4;

/// A GPU texture holding `bgra` pixels, `w` by `h`, in the format the capture delivers.
pub(super) fn bgra_texture(gpu: &Gpu, w: i32, h: i32, bgra: &[u8]) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w as u32,
        Height: h as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let data = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
        pSysMem: bgra.as_ptr().cast(),
        SysMemPitch: w as u32 * BGRA_BYTES as u32,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    unsafe { gpu.device.CreateTexture2D(&desc, Some(&data), Some(&mut texture))? };
    texture.ok_or_else(|| windows::core::Error::new(windows::Win32::Foundation::E_POINTER, "No texture was created"))
}

pub struct Writer {
    writer: IMFSinkWriter,
    /// Shrinks each frame to the encoder's largest size, when the crop is larger.
    scaler: Option<Scaler>,
}

/// H.264 level 5.2's frame limit, 36,864 macroblocks (H.264 spec Table A-1; 4096x2304 is exactly this), the largest
/// frame the H.264 encoder is assumed to take. HEVC at the sizes of one monitor needs no fitting.
const H264_MAX_MACROBLOCKS: u64 = 36_864;
/// H.264 macroblocks are 16 by 16 pixels.
const MACROBLOCK: u64 = 16;

fn macroblocks(w: u64, h: u64) -> u64 {
    w.div_ceil(MACROBLOCK) * h.div_ceil(MACROBLOCK)
}

/// The size `codec` encodes a `w` by `h` frame at: the same, or for H.264 a smaller one with the same aspect
/// ratio (within the even-size rounding) that fits `H264_MAX_MACROBLOCKS`. Always even.
fn fit_size(codec: Codec, w: i32, h: i32) -> (i32, i32) {
    let (w, h) = (w as u64, h as u64);
    if codec != Codec::H264 || macroblocks(w, h) <= H264_MAX_MACROBLOCKS {
        return (w as i32, h as i32);
    }
    // Scale both sides by sqrt(budget / area), in pixels (a macroblock is MACROBLOCK squared), rounded down to even.
    let budget = (H264_MAX_MACROBLOCKS * MACROBLOCK * MACROBLOCK) as f64;
    let scale = (budget / (w * h) as f64).sqrt();
    let (mut fit_w, mut fit_h) = (((w as f64 * scale) as u64) & !1, ((h as f64 * scale) as u64) & !1);
    // Rounding up to whole macroblocks can still overshoot by a row or column; shave until it fits.
    while macroblocks(fit_w, fit_h) > H264_MAX_MACROBLOCKS {
        fit_w -= 2;
        fit_h = (fit_h.saturating_sub(2)).max(2);
    }
    (fit_w as i32, fit_h as i32)
}

/// Resizes frames on the GPU with the D3D11 video processor (the sink writer doesn't resize).
struct Scaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    device: ID3D11Device,
    to: (i32, i32),
}

impl Scaler {
    fn new(gpu: &Gpu, from: (i32, i32), to: (i32, i32)) -> Result<Scaler> {
        unsafe {
            let video_device = gpu.device.cast::<ID3D11VideoDevice>()?;
            let video_context = gpu.context.cast::<ID3D11VideoContext>()?;
            let rate = DXGI_RATIONAL { Numerator: FPS, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: from.0 as u32,
                InputHeight: from.1 as u32,
                OutputFrameRate: rate,
                OutputWidth: to.0 as u32,
                OutputHeight: to.1 as u32,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            Ok(Scaler { video_device, video_context, enumerator, processor, device: gpu.device.clone(), to })
        }
    }

    /// A new texture holding `source` resized to `self.to`. Each frame gets its own, since the encoder may still
    /// hold the previous one.
    fn scale(&self, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.to.0 as u32,
                Height: self.to.1 as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut target = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut target))?;
            // Filled whenever CreateTexture2D returns Ok with an out-parameter.
            let target = target.unwrap();
            let mut input = None;
            let input_desc =
                D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
            self.video_device.CreateVideoProcessorInputView(source, &self.enumerator, &input_desc, Some(&mut input))?;
            let mut output = None;
            let output_desc =
                D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
            self.video_device.CreateVideoProcessorOutputView(&target, &self.enumerator, &output_desc, Some(&mut output))?;
            // Both views are filled whenever their Create calls return Ok.
            let output = output.unwrap();
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let blit = self.video_context.VideoProcessorBlt(&self.processor, &output, 0, std::slice::from_ref(&stream));
            // The stream's field is ManuallyDrop, so the input view is released here, after the blit used it.
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            blit?;
            Ok(target)
        }
    }
}

/// Stream indexes the sink writer hands out, in the order `Writer::new` adds the streams.
const VIDEO: u32 = 0;
const AUDIO: u32 = 1;
/// Frames the capture pool holds: one being encoded while the next arrives.
const POOL_BUFFERS: i32 = 2;
/// 16-bit PCM in, two bytes per sample per channel.
const PCM_BITS: u32 = 16;
const PCM_BYTES: u32 = PCM_BITS / 8;
/// AAC at 24,000 bytes a second (192 kbps), the top of the Media Foundation AAC encoder's supported rates.
const AAC_BYTES_PER_SECOND: u32 = 24_000;
/// A video encoder the sink writer can be asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    Av1,
    Hevc,
    H264,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Codec::Av1 => "AV1",
            Codec::Hevc => "HEVC",
            Codec::H264 => "H.264",
        }
    }

    fn subtype(self) -> windows::core::GUID {
        match self {
            Codec::Av1 => MFVideoFormat_AV1,
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::H264 => MFVideoFormat_H264,
        }
    }

    fn quality(self) -> u32 {
        match self {
            Codec::Av1 => AV1_QUALITY,
            Codec::Hevc => HEVC_QUALITY,
            Codec::H264 => H264_QUALITY,
        }
    }
}

/// Encoder preference order: HEVC first, since on a laptop's Arc 140V AV1 at its top quality measured 0.3 to 1.6
/// VMAF below HEVC 85 with files about 1.5 times larger (`docs/decisions.md`, 2026-11-16, amending AV1 first); then
/// AV1; then H.264, which HEVC beats by about 20% in size at equal VMAF (an ffmpeg Quick Sync measurement,
/// 2026-11-12). A recording never fails just because the machine has no better encoder. HEVC writes a plain MP4
/// (`Container::order`), so a recording cut off mid-way isn't kept the way a fragmented AV1 or H.264 one is.
pub const CODECS: [Codec; 3] = [Codec::Hevc, Codec::Av1, Codec::H264];
/// Whether Windows has a decoder for `codec`, so the player the recording's card opens can play it. HEVC's and AV1's
/// come in Microsoft Store extensions that a PC may lack, while the encoder comes with the graphics driver either way.
/// Needs `MFStartup` first.
fn can_play(codec: Codec) -> Result<bool> {
    has_decoder(codec.subtype())
}

/// The decoders a player gets: not the ones `MFT_ENUM_FLAG_ALL` adds, which only transcode or need unlocking.
const PLAYER_DECODERS: MFT_ENUM_FLAG =
    MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);

fn has_decoder(subtype: windows::core::GUID) -> Result<bool> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let mut found = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: on success `found` is a CoTaskMem array of `count` activation objects, which this takes over: each is
    // released by its drop, then the array is freed. On failure it stays null.
    unsafe {
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, PLAYER_DECODERS, Some(&input), None, &mut found, &mut count)?;
        if !found.is_null() {
            std::slice::from_raw_parts_mut(found, count as usize).iter_mut().for_each(|decoder| drop(decoder.take()));
            CoTaskMemFree(Some(found.cast_const().cast()));
        }
    }
    Ok(count > 0)
}

/// The "Most compatible (H.264)" setting: H.264 plays on nearly every device a recording is shared with.
pub const COMPATIBLE_CODECS: [Codec; 1] = [Codec::H264];

/// `CODECAPI_AVEncCommonQuality` (0 to 100) for the constant-quality rate control, per codec. HEVC's and H.264's are
/// the smallest setting whose VMAF is at least 96.5 on both calibration clips (HEVC 85 rather than 80, which passes
/// by 0.05: quality loss gets noticed, so close calls take the higher one). Method and numbers: `docs/validation.md`.
/// AV1 is at the top of the scale because no setting reaches HEVC 85's VMAF on the same clips (2026-11-16, a desktop PC's
/// RTX 4070 SUPER and a laptop's Arc 140V: at 100 it is 0.3 to 1.6 below on most clips, with files 1 to 29%
/// smaller than HEVC 85's); 85 was up to 4 below on a laptop.
const AV1_QUALITY: u32 = 100;
const HEVC_QUALITY: u32 = 85;
const H264_QUALITY: u32 = 95;

/// The MP4 layout the sink writer is asked for, best first.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Container {
    /// Fragmented MP4 (`MFTranscodeContainerType_FMPEG4`): the index comes first and the frames follow in
    /// self-contained fragments of about 0.3 s, so a file cut off by a crash or power loss still plays up to its last
    /// whole fragment. A finished file plays like a plain one (Edge, Media Player, Movies & TV, Explorer's Length).
    Fragmented,
    /// A plain MP4, whose index is written only at `Finalize`: what a codec the fragmented sink refuses gets.
    Plain,
}

impl Container {
    /// The containers to try for `codec`, in order. The fragmented sink refuses HEVC at `BeginWriting`
    /// (`MF_E_INVALIDMEDIATYPE` on a desktop PC's RTX 4070 SUPER, 2026-11-16), and a refused attempt costs a whole
    /// encoder setup, so HEVC goes straight to a plain MP4 rather than paying that on every start.
    fn order(codec: Codec) -> &'static [Container] {
        match codec {
            Codec::Hevc => &[Container::Plain],
            Codec::Av1 | Codec::H264 => &[Container::Fragmented, Container::Plain],
        }
    }

    fn guid(self) -> windows::core::GUID {
        match self {
            Container::Fragmented => MFTranscodeContainerType_FMPEG4,
            Container::Plain => MFTranscodeContainerType_MPEG4,
        }
    }
}

/// Tries each codec in order and returns the first writer that builds, logging which one it was.
fn open_first<T>(codecs: &[Codec], mut build: impl FnMut(Codec) -> Result<T>, log: fn(&str)) -> Result<T> {
    let mut last_error = None;
    for &codec in codecs {
        match build(codec) {
            Ok(writer) => {
                log(&format!("recording with {}", codec.name()));
                return Ok(writer);
            }
            Err(e) => {
                log(&format!("{} encoder unavailable: {e}", codec.name()));
                last_error = Some(e);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "No video codec to try")))
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn video_type(subtype: &windows::core::GUID, w: i32, h: i32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w as u32, h as u32))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(FPS, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        Ok(t)
    }
}

fn encoder_settings(quality: u32) -> Result<IMFAttributes> {
    unsafe {
        let mut settings = None;
        MFCreateAttributes(&mut settings, 2)?; // initial capacity: the two CODECAPI values set below
        // Filled whenever MFCreateAttributes returns Ok.
        let settings = settings.unwrap();
        settings.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_Quality.0 as u32)?;
        settings.SetUINT32(&CODECAPI_AVEncCommonQuality, quality)?;
        Ok(settings)
    }
}

fn audio_type(subtype: &windows::core::GUID) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio::RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, audio::CHANNELS)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, PCM_BITS)?;
        Ok(t)
    }
}

/// Builds and starts a sink writer for `codec` at `quality` into `path` in `container`, taking `w` by `h` frames.
fn sink(gpu: &Gpu, path: &Path, w: i32, h: i32, codec: Codec, quality: u32, container: Container) -> Result<IMFSinkWriter> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 3)?; // initial capacity: the three attributes set below
        // Filled whenever MFCreateAttributes returns Ok.
        let attributes = attributes.unwrap();
        attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        attributes.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &gpu.manager)?;
        attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container.guid())?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attributes)?;

        let profile = match codec {
            Codec::Av1 => None,
            Codec::Hevc => Some(eAVEncH265VProfile_Main_420_8.0),
            Codec::H264 => Some(eAVEncH264VProfile_High.0),
        };
        let out = video_type(&codec.subtype(), w, h)?;
        // The AV1 encoder refuses a profile on its output type (MF_E_INVALIDMEDIATYPE, measured on the Arc
        // 140V), and its only profile here is Main anyway.
        if let Some(profile) = profile {
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
        }
        out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        let video = writer.AddStream(&out)?;
        // Encoder settings ride on the input type: constant quality, so the encoder spends bits only where the
        // picture changes.
        let settings = encoder_settings(quality)?;
        writer.SetInputMediaType(video, &video_type(&MFVideoFormat_RGB32, w, h)?, &settings)?;

        let out = audio_type(&MFAudioFormat_AAC)?;
        out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SECOND)?;
        let sound = writer.AddStream(&out)?;
        let input = audio_type(&MFAudioFormat_PCM)?;
        input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, audio::CHANNELS * PCM_BYTES)?;
        input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio::RATE * audio::CHANNELS * PCM_BYTES)?;
        writer.SetInputMediaType(sound, &input, None)?;
        // Samples are written by these fixed indexes, so a writer that numbered its streams differently
        // would put sound in the video track. It never has, but a release build must not guess.
        if video != VIDEO || sound != AUDIO {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_UNEXPECTED,
                "The sink writer numbered its streams unexpectedly",
            ));
        }
        writer.BeginWriting()?;
        Ok(writer)
    }
}

impl Writer {
    pub fn new(gpu: &Gpu, path: &Path, w: i32, h: i32, codecs: &[Codec]) -> Result<Writer> {
        open_first(codecs, |codec| Writer::with_codec(gpu, path, w, h, codec, codec.quality()), crate::app::log)
    }

    /// A writer for one codec at constant `quality` (0 to 100), taking `w` by `h` frames and scaling them down when
    /// the codec can't encode that size (`fit_size`), in the first of `Container::order` the sink takes. A failed
    /// attempt leaves its file behind, which the next attempt at the same path overwrites.
    fn with_codec(gpu: &Gpu, path: &Path, w: i32, h: i32, codec: Codec, quality: u32) -> Result<Writer> {
        // A check that fails says nothing about the decoder, so it doesn't cost the better codec. H.264's is part of
        // Windows, and H.264 is the last resort anyway.
        if codec != Codec::H264 && !can_play(codec).unwrap_or(true) {
            return Err(windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "this PC has no decoder to play it with"));
        }
        let (video_w, video_h) = fit_size(codec, w, h);
        let scaler = if (video_w, video_h) == (w, h) {
            None
        } else {
            crate::app::log(&format!("{w}x{h} is too large for {}; scaling to {video_w}x{video_h}", codec.name()));
            Some(Scaler::new(gpu, (w, h), (video_w, video_h))?)
        };
        let mut last_error = None;
        for &container in Container::order(codec) {
            match sink(gpu, path, video_w, video_h, codec, quality, container) {
                Ok(writer) => return Ok(Writer { writer, scaler }),
                Err(e) => {
                    crate::app::log(&format!("{} refused a {container:?} MP4: {e}", codec.name()));
                    last_error = Some(e);
                }
            }
        }
        // `order` is never empty, so a loop that didn't return has set the error.
        Err(last_error.unwrap())
    }

    pub fn video(&self, texture: &ID3D11Texture2D, time: i64) -> Result<()> {
        let scaled;
        let texture = match &self.scaler {
            Some(scaler) => {
                scaled = scaler.scale(texture)?;
                &scaled
            }
            None => texture,
        };
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(FRAME_100NS)?;
            self.writer.WriteSample(VIDEO, &sample)
        }
    }

    /// Writes interleaved 16-bit stereo starting at `first_frame` (counted in audio frames).
    pub fn audio(&self, pcm: &[i16], first_frame: u64) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        unsafe {
            let bytes = (pcm.len() * 2) as u32;
            let buffer = MFCreateMemoryBuffer(bytes)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, data, bytes as usize);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let frames = (pcm.len() / audio::CHANNELS as usize) as u64;
            sample.SetSampleTime(audio_time(first_frame))?;
            sample.SetSampleDuration(audio_time(first_frame + frames) - audio_time(first_frame))?;
            self.writer.WriteSample(AUDIO, &sample)
        }
    }

    pub fn finish(self) -> Result<()> {
        unsafe { self.writer.Finalize() }
    }
}

/// An audio frame count as a Media Foundation time.
pub fn audio_time(frames: u64) -> i64 {
    (u128::from(frames) * 10_000_000 / u128::from(audio::RATE)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    #[test]
    fn a_failing_codec_falls_back_to_the_next() {
        let mut tried = Vec::new();
        let result = open_first(
            &CODECS,
            |codec| {
                tried.push(codec);
                Err::<(), _>(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no encoder"))
            },
            |_| {},
        );
        assert!(result.is_err());
        assert_eq!(tried, [Codec::Hevc, Codec::Av1, Codec::H264], "every codec is tried before giving up");
    }

    /// H.264's decoder is part of every Windows this runs on except the N editions, and no decoder takes a made-up
    /// format; both also run the cleanup of what Windows listed.
    #[test]
    fn a_codec_counts_as_playable_only_with_a_decoder() {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        assert!(can_play(Codec::H264).unwrap());
        assert!(!has_decoder(windows::core::GUID::from_u128(0x6d61_6465_0000_0010_8000_00aa_0038_9b71)).unwrap());
    }

    #[test]
    fn the_compatible_setting_tries_only_h264() {
        let mut tried = Vec::new();
        let _ = open_first(
            &COMPATIBLE_CODECS,
            |codec| {
                tried.push(codec);
                Err::<(), _>(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no encoder"))
            },
            |_| {},
        );
        assert_eq!(tried, [Codec::H264]);
    }

    /// Dev check for the AV1 path, not a regular test (it needs a GPU with a hardware AV1 encoder; the Intel Arc
    /// 140V has one): encodes 60 synthetic 1280x720 frames with moving bars through the real `Writer` as AV1, and
    /// checks the MP4 names its video track `av01` and holds real data. Run:
    /// `cargo test -p glimpse av1_encodes -- --ignored --nocapture`; set `GLIMPSE_AV1_KEEP` to a path to keep the
    /// file for `ffprobe`.
    #[test]
    #[ignore = "needs a hardware AV1 encoder; run by hand"]
    fn av1_encodes_synthetic_frames() {
        const FRAMES: i64 = 60;
        const MIN_FILE_BYTES: u64 = 2_000;
        let (w, h) = (1280, 720);
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let gpu = Gpu::new(monitor_for_test()).unwrap();
        let out = std::env::temp_dir().join(format!("glimpse-av1-test-{}.mp4", std::process::id()));
        let writer = Writer::with_codec(&gpu, &out, w, h, Codec::Av1, Codec::Av1.quality()).unwrap();
        for index in 0..FRAMES {
            // Vertical bars that scroll one bar-width every 20 frames, so the encoder has motion to code.
            let pixels: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let bar = ((p % w) / 40 + index as i32 / 20) % 2;
                    let shade = if bar == 0 { 40 } else { 220 };
                    [shade, shade, 255 - shade, 255]
                })
                .collect();
            writer.video(&bgra_texture(&gpu, w, h, &pixels).unwrap(), index * FRAME_100NS).unwrap();
            let audio_frames = u64::from(audio::RATE / FPS);
            let silence = vec![0i16; (audio_frames * u64::from(audio::CHANNELS)) as usize];
            writer.audio(&silence, index as u64 * audio_frames).unwrap();
        }
        writer.finish().unwrap();
        let bytes = std::fs::read(&out).unwrap();
        match std::env::var_os("GLIMPSE_AV1_KEEP") {
            Some(keep) => std::fs::copy(&out, keep).map(drop).unwrap(),
            None => drop(std::fs::remove_file(&out)),
        }
        println!("AV1 MP4: {} bytes", bytes.len());
        assert!(bytes.len() as u64 > MIN_FILE_BYTES, "the file holds no real video");
        assert!(bytes.windows(4).any(|tag| tag == b"av01"), "the MP4's video track isn't AV1");
    }

    /// Calibration harness, not a regular test: `docs/validation.md` says how to run it. Decodes `GLIMPSE_CAL_SOURCE`
    /// to BGRA with ffmpeg, feeds every frame through the real `Writer` at `GLIMPSE_CAL_QUALITY` and
    /// `GLIMPSE_CAL_CODEC` (av1, hevc, or h264; default hevc), and writes `GLIMPSE_CAL_OUT`.
    #[test]
    #[ignore = "needs ffmpeg and a source clip; run by hand"]
    fn calibration_encode() {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
        let (source, out) = (var("GLIMPSE_CAL_SOURCE"), var("GLIMPSE_CAL_OUT"));
        let quality: u32 = var("GLIMPSE_CAL_QUALITY").parse().unwrap();
        let codec = match std::env::var("GLIMPSE_CAL_CODEC").as_deref() {
            Ok("h264") => Codec::H264,
            Ok("av1") => Codec::Av1,
            _ => Codec::Hevc,
        };
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height", "-of", "csv=p=0"])
            .arg(&source)
            .output()
            .unwrap();
        let size = String::from_utf8(probe.stdout).unwrap();
        let (w, h) = size.trim().split_once(',').map(|(w, h)| (w.parse::<i32>().unwrap(), h.parse::<i32>().unwrap())).unwrap();
        let (w, h) = (w & !1, h & !1);
        let mut ffmpeg = Command::new("ffmpeg")
            .args(["-v", "error", "-i", &source, "-vf", &format!("crop={w}:{h}:0:0"), "-f", "rawvideo", "-pix_fmt", "bgra", "-"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let gpu = Gpu::new(monitor_for_test()).unwrap();
        let writer = Writer::with_codec(&gpu, Path::new(&out), w, h, codec, quality).unwrap();
        let mut pixels = ffmpeg.stdout.take().unwrap();
        let mut frame = vec![0u8; (w * h * 4) as usize];
        let mut index = 0;
        while pixels.read_exact(&mut frame).is_ok() {
            writer.video(&bgra_texture(&gpu, w, h, &frame).unwrap(), index * FRAME_100NS).unwrap();
            // Silence for this frame's time: the MP4 muxer holds video back until the sound stream keeps up.
            let audio_frames = u64::from(audio::RATE / FPS);
            let silence = vec![0i16; (audio_frames * u64::from(audio::CHANNELS)) as usize];
            writer.audio(&silence, index as u64 * audio_frames).unwrap();
            index += 1;
        }
        writer.finish().unwrap();
        ffmpeg.wait().unwrap();
        println!("wrote {index} frames to {out}");
    }

    #[test]
    fn fragmented_mp4_comes_first_except_for_hevc() {
        assert_eq!(Container::order(Codec::Av1), [Container::Fragmented, Container::Plain]);
        assert_eq!(Container::order(Codec::H264), [Container::Fragmented, Container::Plain]);
        assert_eq!(Container::order(Codec::Hevc), [Container::Plain]);
    }

    #[test]
    fn only_h264_is_fitted_and_only_when_too_large() {
        assert_eq!(fit_size(Codec::Hevc, 7680, 4320), (7680, 4320));
        assert_eq!(fit_size(Codec::H264, 4096, 2304), (4096, 2304));
        assert_eq!(fit_size(Codec::H264, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn large_h264_frames_shrink_to_even_sizes_that_fit_with_the_same_shape() {
        for (w, h) in [(7680, 4320), (5120, 2880), (6016, 3384), (5120, 1440), (3440 * 3, 1440 * 3), (4098, 2306)] {
            let (fit_w, fit_h) = fit_size(Codec::H264, w, h);
            assert!(fit_w % 2 == 0 && fit_h % 2 == 0, "{w}x{h} gave {fit_w}x{fit_h}");
            assert!(macroblocks(fit_w as u64, fit_h as u64) <= H264_MAX_MACROBLOCKS, "{w}x{h} gave {fit_w}x{fit_h}");
            let drift = (w as f64 / h as f64) / (fit_w as f64 / fit_h as f64);
            assert!((0.99..1.01).contains(&drift), "{w}x{h} gave {fit_w}x{fit_h}");
        }
    }

    /// Runs the real video processor on the GPU; run by hand on a machine with one: `cargo test -p glimpse --
    /// --ignored scaler_resizes`.
    #[test]
    #[ignore = "needs a GPU"]
    fn scaler_resizes_a_texture() {
        let monitor = monitor_for_test();
        let gpu = Gpu::new(monitor).unwrap();
        let (from, to) = ((5120, 2880), (3840, 2160));
        let desc = D3D11_TEXTURE2D_DESC {
            Width: from.0 as u32,
            Height: from.1 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut source = None;
        unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut source)).unwrap() };
        let scaled = Scaler::new(&gpu, from, to).unwrap().scale(&source.unwrap()).unwrap();
        let mut out = D3D11_TEXTURE2D_DESC::default();
        unsafe { scaled.GetDesc(&mut out) };
        assert_eq!((out.Width as i32, out.Height as i32), to);
    }

    fn monitor_for_test() -> HMONITOR {
        use windows::Win32::{
            Foundation::POINT,
            Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
        };
        unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) }
    }

    /// Needs a GPU; run by hand with the other ignored test above.
    #[test]
    #[ignore = "needs a GPU"]
    fn a_device_is_made_for_the_primary_monitor_on_its_adapter() {
        let monitor = monitor_for_test();
        let gpu = Gpu::new(monitor).unwrap();
        assert!(gpu.suits(monitor));
    }

    #[test]
    fn audio_times_are_exact() {
        assert_eq!(audio_time(48_000), 10_000_000);
        assert_eq!(audio_time(480), 100_000);
    }
}
