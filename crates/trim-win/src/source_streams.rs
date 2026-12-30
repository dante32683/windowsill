//! What Windows' re-encode (`compose`) would drop from a file, read before any render starts, so a host with no
//! ffmpeg (no ffprobe to ask) still refuses rather than strips a stream: Media Foundation's source reader counts the
//! audio and video streams of any container, and `mp4_tracks` finds the MP4 tracks that reader can't see.

use crate::error::Error;
use crate::mp4_tracks::Tracks;
use std::path::Path;
use windows::{
    Win32::Foundation::E_FAIL,
    Win32::Media::MediaFoundation::{
        IMFSourceReader, MF_E_INVALIDSTREAMNUMBER, MF_VERSION, MFCreateAttributes,
        MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Image, MFMediaType_SAMI,
        MFMediaType_Subtitle, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    },
    core::HSTRING,
};

/// More streams than any real clip carries. A reader that has failed (`MF_E_SHUTDOWN`, or a stored source error)
/// returns the same error for every index and never says there are no more, so the walk stops here and refuses
/// instead of counting toward `u32::MAX` on the render thread.
const MAX_STREAMS: u32 = 64;

/// `Error::Unkept` naming what MediaComposition (one video stream and one audio track, nothing else) can't carry
/// from `input`, or `None` when it keeps everything. Streams of a type Media Foundation can't name (the camera
/// metadata phones record, `probe::CAMERA_METADATA_TAGS`) are left out, as the ffprobe path leaves them out.
/// The calling thread must have COM initialized (`compose::render` does, through `RoInitialize`).
pub fn composition_refusal(input: &Path) -> Result<Option<Error>, Error> {
    let fail = |e: windows::core::Error| Error::Compose(format!("reading the clip's streams: {e}"));
    // SAFETY: paired with the MFShutdown below, after the reader is dropped inside `count`.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(fail)?;
    let counted = count(input);
    // SAFETY: pairs the MFStartup above.
    let _ = unsafe { MFShutdown() };
    let streams = counted.map_err(fail)?;
    let mut lost = Vec::new();
    if streams.video > 1 {
        lost.push(format!("{} video streams", streams.video));
    }
    if streams.audio > 1 {
        lost.push(format!("{} audio tracks", streams.audio));
    }
    if streams.subtitles > 0 {
        lost.push("subtitles".to_string());
    }
    if streams.images > 0 {
        lost.push("cover art".to_string());
    }
    let tracks = match crate::mp4_tracks::tracks(input) {
        Ok(Tracks::Inspected(dropped)) => dropped,
        Ok(Tracks::NotMp4) => Vec::new(),
        // A track list that couldn't be read may hide subtitles: refuse rather than risk dropping them.
        Ok(Tracks::Uninspected(why)) => return Err(Error::Probe(why.into())),
        Err(e) => return Err(Error::Io("reading the clip's tracks".into(), e)),
    };
    for track in tracks {
        if !lost.iter().any(|named| named == track) {
            lost.push(track.to_string());
        }
    }
    Ok((!lost.is_empty()).then(|| {
        Error::Unkept(format!(
            "it has {}, which Windows' re-encode can't keep",
            lost.join(", ")
        ))
    }))
}

#[derive(Default)]
struct Streams {
    video: u32,
    audio: u32,
    subtitles: u32,
    images: u32,
}

fn count(input: &Path) -> windows::core::Result<Streams> {
    // SAFETY: plain Media Foundation calls on objects this function owns.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 0)?;
        let attributes = attributes.ok_or_else(windows::core::Error::empty)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(input.as_os_str()), &attributes)?;
        tally(&reader)
    }
}

/// Walks the reader's streams by index until Media Foundation says there are no more, or fails past
/// `MAX_STREAMS`.
fn tally(reader: &IMFSourceReader) -> windows::core::Result<Streams> {
    let mut streams = Streams::default();
    for index in 0..MAX_STREAMS {
        // SAFETY: a plain query on the reader; an index past the last stream is an error, not undefined.
        let native = match unsafe { reader.GetNativeMediaType(index, 0) } {
            Ok(native) => native,
            Err(e) if e.code() == MF_E_INVALIDSTREAMNUMBER => return Ok(streams),
            // A stream with no media type Media Foundation knows: see `composition_refusal`.
            Err(_) => continue,
        };
        // SAFETY: a plain query on a media type the reader returned.
        let major = unsafe { native.GetMajorType()? };
        if major == MFMediaType_Video {
            streams.video += 1;
        } else if major == MFMediaType_Audio {
            streams.audio += 1;
        } else if major == MFMediaType_Subtitle || major == MFMediaType_SAMI {
            streams.subtitles += 1;
        } else if major == MFMediaType_Image {
            streams.images += 1;
        }
    }
    Err(windows::core::Error::new(
        E_FAIL,
        format!("the reader listed more than {MAX_STREAMS} streams"),
    ))
}
