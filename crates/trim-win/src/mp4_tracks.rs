//! The tracks an MP4 or MOV declares, read from its `moov` box (ISO/IEC 14496-12: `moov/trak/mdia/hdlr`). Media
//! Foundation's MPEG-4 source shows only audio and video and silently ignores every other track, so this is how a
//! host with no ffprobe learns that a clip has subtitles or a timecode track its re-encode would drop.
//!
//! Only box headers and each `hdlr`'s handler type are read, by seeking, so a large `moov` costs no memory. A file
//! that looks like an MP4 but can't be walked to the end of its track list is `Tracks::Uninspected`, and the caller
//! refuses: an unread track list is not a safe one.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// A box header: a 32-bit size and a four-character type; size 1 means a 64-bit size follows, size 0 means the
/// box runs to the end of its parent (ISO/IEC 14496-12, 4.2).
const HEADER: u64 = 8;
const LARGE_SIZE: u64 = 8;
/// In `hdlr`, the handler type follows the full-box version and flags (4 bytes) and `pre_defined` (4 bytes).
const HANDLER_TYPE_AT: u64 = 8;
/// Top-level box types an MP4 or MOV can start with (ISO/IEC 14496-12, QuickTime's `wide` and `pnot`): a file
/// starting with anything else isn't one, and Media Foundation's stream count alone stands for it.
const FIRST_BOXES: [&[u8; 4]; 7] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot",
];

/// Handler types MediaComposition drops, with how a refusal names them. Audio (`soun`) and video (`vide`) it keeps
/// (`source_streams` counts those); `meta` is the camera metadata phones record (`probe::CAMERA_METADATA_TAGS`),
/// left out as the ffprobe path leaves it out.
const DROPPED: [(&[u8; 4], &str); 6] = [
    (b"sbtl", "subtitles"),
    (b"subt", "subtitles"),
    (b"text", "a text track"),
    (b"clcp", "closed captions"),
    (b"tmcd", "a timecode track"),
    (b"hint", "a hint track"),
];

/// What reading a file's track list found.
#[derive(Debug, PartialEq)]
pub enum Tracks {
    /// The file isn't an MP4 or MOV.
    NotMp4,
    /// Every track's handler was read: what MediaComposition can't keep, one description per track (empty: none).
    Inspected(Vec<&'static str>),
    /// An MP4 or MOV whose track list couldn't be read to the end; the reason, for the card.
    Uninspected(&'static str),
}

/// Why a walk stopped early; `Tracks::Uninspected` carries the text.
const DAMAGED: &str = "its MP4 track list is damaged";
const NO_MOOV: &str = "its MP4 track list is missing";
const TOO_MANY: &str = "its MP4 track list is too long to check";
/// The most box headers one inspection reads. A real clip has a few dozen top-level and `moov` boxes and a handful
/// per track; this bounds the work a crafted file can cause (each header is one seek and read).
const MAX_BOXES: u32 = 100_000;

/// `path`'s tracks. Only a failure to open or read the file at all is an `Err`.
pub fn tracks(path: &Path) -> io::Result<Tracks> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    inspect(&mut file, length)
}

fn inspect(file: &mut (impl Read + Seek), length: u64) -> io::Result<Tracks> {
    let mut walk = Walk {
        file,
        budget: MAX_BOXES,
    };
    let mut first = [0; HEADER as usize];
    if length < HEADER {
        return Ok(Tracks::NotMp4);
    }
    walk.read_at(0, &mut first)?;
    if !FIRST_BOXES
        .iter()
        .any(|kind| kind.as_slice() == &first[4..8])
    {
        return Ok(Tracks::NotMp4);
    }
    Ok(match walk.dropped(length) {
        Ok(dropped) => Tracks::Inspected(dropped),
        Err(Stop(why)) => Tracks::Uninspected(why),
    })
}

/// One box found by `Walk::children`: its type and where its body starts and ends in the file.
struct Span {
    kind: [u8; 4],
    body: u64,
    end: u64,
}

/// Why a walk stopped before the end of the track list (`DAMAGED`, `NO_MOOV`, `TOO_MANY`).
struct Stop(&'static str);

struct Walk<'a, F> {
    file: &'a mut F,
    /// Box headers still allowed (`MAX_BOXES`).
    budget: u32,
}

impl<F: Read + Seek> Walk<'_, F> {
    /// What MediaComposition can't keep, from every `moov/trak`'s handler.
    fn dropped(&mut self, length: u64) -> Result<Vec<&'static str>, Stop> {
        let top = self.children(0, length)?;
        let moov = top
            .iter()
            .find(|b| &b.kind == b"moov")
            .ok_or(Stop(NO_MOOV))?;
        let traks = self.children(moov.body, moov.end)?;
        let mut dropped = Vec::new();
        for trak in traks.iter().filter(|b| &b.kind == b"trak") {
            let handler = self.handler(trak)?.ok_or(Stop(DAMAGED))?;
            if let Some((_, name)) = DROPPED.iter().find(|(kind, _)| *kind == &handler) {
                dropped.push(*name);
            }
        }
        Ok(dropped)
    }

    fn read_at(&mut self, at: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(buffer)
    }

    /// The boxes laid end to end in `start..end`, from their headers alone. A box must fit in what is left of its
    /// parent and be at least its header's size, so every box moves the walk forward and none reaches past `end`
    /// (no sum overflows: `at < end` throughout, and `size <= end - at`); `budget` caps the headers read.
    fn children(&mut self, start: u64, end: u64) -> Result<Vec<Span>, Stop> {
        let mut boxes = Vec::new();
        let mut at = start;
        while at < end {
            let remaining = end - at;
            if remaining < HEADER {
                return Err(Stop(DAMAGED));
            }
            self.budget = self.budget.checked_sub(1).ok_or(Stop(TOO_MANY))?;
            let mut header = [0; HEADER as usize];
            self.read_at(at, &mut header).map_err(|_| Stop(DAMAGED))?;
            let mut header_len = HEADER;
            let size = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
                0 => remaining,
                1 => {
                    let mut large = [0; LARGE_SIZE as usize];
                    self.read_at(at + HEADER, &mut large)
                        .map_err(|_| Stop(DAMAGED))?;
                    header_len += LARGE_SIZE;
                    u64::from_be_bytes(large)
                }
                small => u64::from(small),
            };
            if size < header_len || size > remaining {
                return Err(Stop(DAMAGED));
            }
            let kind = [header[4], header[5], header[6], header[7]];
            boxes.push(Span {
                kind,
                body: at + header_len,
                end: at + size,
            });
            at += size;
        }
        Ok(boxes)
    }

    /// The handler type in `trak/mdia/hdlr`; None when the track has no `mdia` or `hdlr`, which the caller treats
    /// as unread.
    fn handler(&mut self, trak: &Span) -> Result<Option<[u8; 4]>, Stop> {
        let Some(mdia) = self
            .children(trak.body, trak.end)?
            .into_iter()
            .find(|b| &b.kind == b"mdia")
        else {
            return Ok(None);
        };
        let Some(hdlr) = self
            .children(mdia.body, mdia.end)?
            .into_iter()
            .find(|b| &b.kind == b"hdlr")
        else {
            return Ok(None);
        };
        if hdlr.end - hdlr.body < HANDLER_TYPE_AT + 4 {
            return Err(Stop(DAMAGED));
        }
        let mut handler = [0; 4];
        self.read_at(hdlr.body + HANDLER_TYPE_AT, &mut handler)
            .map_err(|_| Stop(DAMAGED))?;
        Ok(Some(handler))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + HEADER as usize) as u32)
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    fn trak(handler: &[u8; 4]) -> Vec<u8> {
        let mut hdlr = vec![0; HANDLER_TYPE_AT as usize];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0; 12]);
        boxed(
            b"trak",
            &boxed(
                b"mdia",
                &[boxed(b"mdhd", &[0; 24]), boxed(b"hdlr", &hdlr)].concat(),
            ),
        )
    }

    fn file(moov_body: &[u8]) -> Vec<u8> {
        [
            boxed(b"ftyp", b"isom\0\0\0\0"),
            boxed(b"moov", moov_body),
            boxed(b"mdat", &[0; 64]),
        ]
        .concat()
    }

    fn read(bytes: &[u8]) -> Tracks {
        inspect(&mut Cursor::new(bytes), bytes.len() as u64).unwrap()
    }

    #[test]
    fn subtitle_and_timecode_tracks_are_named_and_audio_video_and_metadata_are_not() {
        let moov = [
            trak(b"vide"),
            trak(b"soun"),
            trak(b"meta"),
            trak(b"sbtl"),
            trak(b"tmcd"),
        ]
        .concat();
        assert_eq!(
            read(&file(&moov)),
            Tracks::Inspected(vec!["subtitles", "a timecode track"])
        );
        assert_eq!(read(&file(&trak(b"vide"))), Tracks::Inspected(vec![]));
    }

    #[test]
    fn a_damaged_or_missing_track_list_is_uninspected_not_safe() {
        let mut cut_short = file(&trak(b"sbtl"));
        cut_short.truncate(40);
        assert!(matches!(read(&cut_short), Tracks::Uninspected(_)));
        let no_moov = [boxed(b"ftyp", b"isom\0\0\0\0"), boxed(b"mdat", &[0; 8])].concat();
        assert_eq!(read(&no_moov), Tracks::Uninspected(NO_MOOV));
        let mut no_hdlr = boxed(b"trak", &boxed(b"mdia", &boxed(b"mdhd", &[0; 24])));
        no_hdlr = file(&no_hdlr);
        assert!(matches!(read(&no_hdlr), Tracks::Uninspected(_)));
    }

    #[test]
    fn a_huge_extended_size_is_damaged_not_a_loop() {
        // A 16-byte `free` box, then one whose 64-bit size (0xfffffffffffffff0) would wrap `16 + size` to zero.
        let mut bytes = boxed(b"free", &[0; 8]);
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(b"free");
        bytes.extend_from_slice(&0xffff_ffff_ffff_fff0u64.to_be_bytes());
        bytes.extend_from_slice(&[0; 16]);
        assert_eq!(read(&bytes), Tracks::Uninspected(DAMAGED));
    }

    #[test]
    fn a_track_list_past_the_box_budget_is_uninspected() {
        let moov: Vec<u8> = (0..=MAX_BOXES).flat_map(|_| boxed(b"free", &[])).collect();
        assert_eq!(read(&file(&moov)), Tracks::Uninspected(TOO_MANY));
    }

    #[test]
    fn a_file_that_isnt_an_mp4_is_left_to_media_foundation() {
        assert_eq!(read(b"\x1aE\xdf\xa3 matroska header"), Tracks::NotMp4);
        assert_eq!(read(b"RIFF"), Tracks::NotMp4);
    }
}
