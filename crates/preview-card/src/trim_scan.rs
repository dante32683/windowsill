//! What trim mode's strip draws, read off the UI thread (`docs/trim.md`, The UI): the clip's length and frame rate,
//! then a filmstrip of a few small frames (video) or the peaks of its samples (audio). One worker per trim, through
//! Media Foundation's source reader (no ffmpeg needed). Frames come out of Windows' video processor already at the
//! strip's height, so no full-size frame is ever copied; each arrives on its own and wakes the card (`WM_NULL`), so
//! the strip fills in. Dropping the `Scan` asks the worker to stop at its next sample.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
};
use windows::{
    Win32::{
        Foundation::E_FAIL,
        Media::MediaFoundation::*,
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT},
    },
    core::{GUID, HSTRING, Interface, Result},
};

/// How many frames the filmstrip holds, at even times across the clip: enough to tile a wide card, few enough that
/// the strip costs well under a MiB (24 frames of about 80 x 44 pixels at 4 bytes each is about 340 KB) and reads
/// in a second or two even for a 4K file, whose keyframes decode at full size inside the decoder.
pub(crate) const FRAMES: usize = 24;
/// How many (min, max) pairs the waveform splits the clip into: 32 KB, finer than a wide strip's columns until the
/// timeline is zoomed a good way in.
pub(crate) const PEAK_BUCKETS: usize = 4096;
/// Media Foundation counts time in 100-nanosecond units.
const TICKS_PER_SECOND: f64 = 10_000_000.0;
/// A video processor's output size must be even on both sides for the common 4:2:0 sources.
const EVEN: u32 = 2;
/// A frame's bytes per pixel (`MFVideoFormat_RGB32`).
const BGRA: usize = 4;
/// The widest a frame may be next to its height, so a strange size can't make a huge one.
const MAX_ASPECT: f64 = 4.0;

/// What the worker found, in the order it finds it.
pub(crate) enum Found {
    /// The clip's length in seconds and, for video, its frame rate.
    Facts {
        duration: f64,
        fps: Option<f64>,
    },
    /// Frame `index` of `FRAMES`: `w` x `h` pixels, top row first, 4 bytes each (B, G, R, unused).
    Frame {
        index: usize,
        w: u32,
        h: u32,
        pixels: Vec<u8>,
    },
    Peaks(Vec<(f32, f32)>),
    /// The strip can't be drawn: why, for the log.
    Failed(String),
    /// The scan has sent all it will, frames missing or not: the strip shows what it has (`Card::paint_trim_strip`).
    Done,
}

/// A scan under way; dropping it stops the worker.
pub(crate) struct Scan {
    pub(crate) rx: Receiver<Found>,
    stop: Arc<AtomicBool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts reading `path` on a worker: frames `height` pixels tall for a video, or peaks for `audio`. `window` is
/// woken after each result.
pub(crate) fn start(path: &Path, audio: bool, height: u32, window: isize) -> Scan {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let (path, worker_stop): (PathBuf, _) = (path.to_path_buf(), stop.clone());
    std::thread::spawn(move || {
        let send = |found: Found| {
            let _ = tx.send(found);
            crate::jobs::wake(window);
        };
        // SAFETY: this worker's own COM apartment, ended below.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // SAFETY: paired with the MFShutdown below.
        let result = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.and_then(|()| {
            let read = read(&path, audio, height, &worker_stop, &send);
            // SAFETY: pairs the MFStartup above; the reader is gone by now.
            let _ = unsafe { MFShutdown() };
            read
        });
        if let Err(error) = result {
            send(Found::Failed(error.to_string()));
        }
        send(Found::Done);
        if com.is_ok() {
            // SAFETY: pairs the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    });
    Scan { rx, stop }
}

fn read(path: &Path, audio: bool, height: u32, stop: &AtomicBool, send: &dyn Fn(Found)) -> Result<()> {
    // SAFETY: plain Media Foundation calls on objects this function owns.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.ok_or_else(windows::core::Error::empty)?;
        // The video processor converts and scales to the strip's size; low latency keeps the decoder from queuing.
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attributes)?;
        let duration = duration_of(&reader)?;
        if audio {
            send(Found::Facts { duration, fps: None });
            send(Found::Peaks(peaks(&reader, duration, stop)?));
        } else {
            let native = reader.GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)?;
            let fps = native.GetUINT64(&MF_MT_FRAME_RATE).ok().and_then(ratio);
            send(Found::Facts { duration, fps });
            let (w, h) = split(native.GetUINT64(&MF_MT_FRAME_SIZE)?);
            frames(&reader, frame_size((w, h), height), duration, stop, send)?;
        }
        Ok(())
    }
}

/// The clip's length in seconds, from the media source's presentation descriptor.
fn duration_of(reader: &IMFSourceReader) -> Result<f64> {
    // SAFETY: a plain query on the reader.
    let value = unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)? };
    let ticks = u64::try_from(&value)?;
    Ok(ticks as f64 / TICKS_PER_SECOND)
}

/// A packed (high, low) pair of 32-bit values, as Media Foundation packs a size or a ratio.
fn split(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// A packed frame rate as frames per second, if it is a real one.
fn ratio(packed: u64) -> Option<f64> {
    let (num, den) = split(packed);
    (num > 0 && den > 0).then(|| f64::from(num) / f64::from(den))
}

/// A frame `height` pixels tall with the video's shape, both sides even.
pub(crate) fn frame_size((w, h): (u32, u32), height: u32) -> (u32, u32) {
    let aspect = if w > 0 && h > 0 { (f64::from(w) / f64::from(h)).min(MAX_ASPECT) } else { 16.0 / 9.0 };
    let even = |v: f64| ((v / f64::from(EVEN)).round() as u32).max(1) * EVEN;
    (even(f64::from(height) * aspect), even(f64::from(height)))
}

/// Reads `FRAMES` frames at even times, each the first the reader gives after seeking there (the keyframe at or
/// before it: close enough for a strip, and far cheaper than decoding up to the exact time).
fn frames(reader: &IMFSourceReader, (w, h): (u32, u32), duration: f64, stop: &AtomicBool, send: &dyn Fn(Found)) -> Result<()> {
    let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    // SAFETY: plain Media Foundation calls on the reader and the samples it returns.
    unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(video, true)?;
        let wanted = MFCreateMediaType()?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        wanted.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
        reader.SetCurrentMediaType(video, None, &wanted)?;
        let mut shape = shape_of(&reader.GetCurrentMediaType(video)?, (w, h))?;
        for index in 0..FRAMES {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            let at = duration * (index as f64 + 0.5) / FRAMES as f64;
            let position = PROPVARIANT::from((at * TICKS_PER_SECOND) as i64);
            reader.SetCurrentPosition(&GUID::zeroed(), &position)?;
            let (mut flags, mut sample) = (0u32, None);
            reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(windows::core::Error::new(E_FAIL, "the reader stopped with an error"));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                shape = shape_of(&reader.GetCurrentMediaType(video)?, (w, h))?;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                continue;
            }
            let Some(sample) = sample else { continue };
            let pixels = pixels_of(&sample, shape)?;
            let Shape { size: (w, h), .. } = shape;
            send(Found::Frame { index, w, h, pixels });
        }
    }
    Ok(())
}

/// The size and row stride of the frames the reader gives, from its current media type.
#[derive(Clone, Copy)]
struct Shape {
    size: (u32, u32),
    /// Bytes from one row to the next as stored; negative when the rows are stored bottom-up.
    stride: i32,
}

/// The shape of the frames `current` describes. The size is the one the video processor really gives (a hostile
/// file can make it differ from the one asked for), and a frame bigger than `asked` on either side is refused, so a
/// strange file can't make the strip hold full-size frames.
fn shape_of(current: &IMFMediaType, asked: (u32, u32)) -> Result<Shape> {
    // SAFETY: plain queries on a media type the reader returned.
    let (size, stride) = unsafe {
        let size = current.GetUINT64(&MF_MT_FRAME_SIZE).map(split).unwrap_or(asked);
        (size, current.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok())
    };
    if size.0 > asked.0 || size.1 > asked.1 {
        let (w, h) = size;
        return Err(windows::core::Error::new(E_FAIL, format!("the video processor gave {w} x {h} frames")));
    }
    let stride = stride.map(|s| s as i32).unwrap_or((size.0 as usize * BGRA) as i32);
    Ok(Shape { size, stride })
}

/// A sample's pixels, top row first. A 2D buffer says where its top row is and how far apart rows are; otherwise
/// the media type's stride does. Only bytes inside the locked length are read; a row that falls outside it stays
/// black.
fn pixels_of(sample: &IMFSample, Shape { size: (w, h), stride }: Shape) -> Result<Vec<u8>> {
    let row = w as usize * BGRA;
    let mut pixels = Vec::with_capacity(row * h as usize);
    // SAFETY: each buffer is locked while its bytes are read, those bytes are the length the lock reports, and it
    // is unlocked after.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        if let Ok(two_d) = buffer.cast::<IMF2DBuffer2>() {
            let (mut top, mut pitch, mut start, mut length) = (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
            two_d.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut top, &mut pitch, &mut start, &mut length)?;
            let bytes = std::slice::from_raw_parts(start, length as usize);
            // Plain address math: `top` should lie inside the locked bytes, and `copy_rows` checks that it does.
            let first = top as isize - start as isize;
            copy_rows(bytes, first, pitch as isize, (row, h), &mut pixels);
            two_d.Unlock2D()?;
        } else {
            let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let bytes = std::slice::from_raw_parts(data, length as usize);
            let pitch = stride as isize;
            let first = if pitch < 0 { (h as isize - 1) * -pitch } else { 0 };
            copy_rows(bytes, first, pitch, (row, h), &mut pixels);
            buffer.Unlock()?;
        }
    }
    Ok(pixels)
}

/// Appends `h` rows of `row` bytes from `bytes`, the top one at offset `first` and each next one `pitch` bytes on
/// (negative: stored bottom-up). A row not wholly inside `bytes` is appended as black, so the rows stay in place.
fn copy_rows(bytes: &[u8], first: isize, pitch: isize, (row, h): (usize, u32), pixels: &mut Vec<u8>) {
    for y in 0..h as isize {
        let at = first.checked_add(y.saturating_mul(pitch)).and_then(|at| usize::try_from(at).ok());
        match at.and_then(|at| bytes.get(at..at.checked_add(row)?)) {
            Some(line) => pixels.extend_from_slice(line),
            None => pixels.resize(pixels.len() + row, 0),
        }
    }
}

/// Decodes the whole audio stream as 32-bit float and keeps the lowest and highest sample of every bucket.
fn peaks(reader: &IMFSourceReader, duration: f64, stop: &AtomicBool) -> Result<Vec<(f32, f32)>> {
    let audio = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    let mut peaks = vec![(0.0f32, 0.0f32); PEAK_BUCKETS];
    // SAFETY: plain Media Foundation calls on the reader and the samples it returns.
    unsafe {
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        reader.SetStreamSelection(audio, true)?;
        let wanted = MFCreateMediaType()?;
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        reader.SetCurrentMediaType(audio, None, &wanted)?;
        let current = reader.GetCurrentMediaType(audio)?;
        let channels = current.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize;
        let rate = f64::from(current.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?.max(1));
        if duration <= 0.0 {
            return Err(windows::core::Error::new(windows::core::HRESULT(MF_E_INVALIDTYPE.0), "no length"));
        }
        let mut frame = 0u64;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(peaks);
            }
            let (mut flags, mut sample) = (0u32, None);
            reader.ReadSample(audio, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if let Some(sample) = sample {
                let buffer = sample.ConvertToContiguousBuffer()?;
                let (mut data, mut length) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut data, None, Some(&mut length))?;
                let count = length as usize / std::mem::size_of::<f32>();
                let samples = std::slice::from_raw_parts(data.cast::<f32>(), count);
                for chunk in samples.chunks_exact(channels) {
                    let at = frame as f64 / rate;
                    let bucket = ((at / duration) * PEAK_BUCKETS as f64) as usize;
                    let slot = &mut peaks[bucket.min(PEAK_BUCKETS - 1)];
                    for &value in chunk {
                        slot.0 = slot.0.min(value);
                        slot.1 = slot.1.max(value);
                    }
                    frame += 1;
                }
                buffer.Unlock()?;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(peaks);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_keep_the_shape_at_the_strips_height_with_even_sides() {
        assert_eq!(frame_size((3840, 2160), 44), (78, 44));
        assert_eq!(frame_size((1080, 1920), 66), (38, 66));
        // A nonsense size falls back to 16:9, and a sliver is capped.
        assert_eq!(frame_size((0, 0), 44), (78, 44));
        assert_eq!(frame_size((10_000, 10), 44), (176, 44));
    }

    #[test]
    fn packed_pairs_split_high_then_low() {
        assert_eq!(split((1920u64 << 32) | 1080), (1920, 1080));
        assert_eq!(ratio((30000u64 << 32) | 1001).map(|f| (f * 1000.0).round()), Some(29970.0));
        assert_eq!(ratio(30u64 << 32), None);
    }

    #[test]
    fn the_strip_stays_small() {
        // The filmstrip of any clip, 4K or not, at a 150% scale's height.
        let (w, h) = frame_size((3840, 2160), 66);
        let bytes = FRAMES * (w * h) as usize * BGRA;
        assert!(bytes < 1024 * 1024, "{bytes} bytes");
        assert!(PEAK_BUCKETS * std::mem::size_of::<(f32, f32)>() <= 32 * 1024);
    }

    #[test]
    fn rows_come_out_top_first_from_either_storage_order() {
        // Two rows of two bytes, each stored with one byte of padding: "ab_" then "cd_".
        let stored = b"ab_cd_";
        let mut down = Vec::new();
        copy_rows(stored, 0, 3, (2, 2), &mut down);
        assert_eq!(down, b"abcd");
        // Bottom-up: the top row is the last one stored, and each next row is a pitch back.
        let mut up = Vec::new();
        copy_rows(stored, 3, -3, (2, 2), &mut up);
        assert_eq!(up, b"cdab");
    }

    #[test]
    fn a_row_outside_the_locked_bytes_is_black_and_never_read() {
        let stored = b"abcd";
        // The second row would run past the end; a top row before the start is outside too.
        let mut short = Vec::new();
        copy_rows(stored, 2, 3, (2, 2), &mut short);
        assert_eq!(short, b"cd\0\0");
        let mut before = Vec::new();
        copy_rows(stored, -4, 2, (2, 2), &mut before);
        assert_eq!(before, b"\0\0\0\0");
        let mut huge = Vec::new();
        copy_rows(stored, isize::MAX, isize::MAX, (2, 2), &mut huge);
        assert_eq!(huge, b"\0\0\0\0");
    }
}
