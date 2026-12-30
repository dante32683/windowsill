//! `FfmpegCutter`: `trim::Cutter` over ffmpeg and ffprobe, as `docs/trim.md` (Smart cut) lays out.

use crate::Cancel;
use crate::encoder;
use crate::error::Error;
use crate::probe::{self, Media, Packet};
use crate::process;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use trim::{Cutter, Keep, Seconds};

/// Containers whose muxer takes `-video_track_timescale` (mov and mp4 family), which keeps every piece's track
/// timescale equal to the source's so the concat demuxer joins them without rescaling timestamps.
const MOV_FAMILY: [&str; 4] = ["mp4", "m4v", "mov", "m4a"];

/// Cuts with the caller's ffmpeg and ffprobe (the preview card gets the paths from `flip::media::tool`; this
/// crate doesn't depend on Flip). `cancel` is polled while a tool runs; set it and the tool is killed and the
/// call returns `Error::Canceled`.
///
/// One cutter serves one cut: it remembers what ffprobe said about each file, so a file must not change while the
/// cutter is in use.
pub struct FfmpegCutter<'a> {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    pub(crate) cancel: &'a dyn Cancel,
    /// ffprobe's streams for each file. An encode-copy-encode cut asks about the source six times and about each
    /// piece once.
    probed: RefCell<HashMap<PathBuf, Media>>,
    /// The packets of each (file, stream). `keyframes` and `copy` both want the source's, and each read is a pass
    /// over the whole file.
    packets: RefCell<HashMap<StreamOf, Rc<[Packet]>>>,
    /// This ffmpeg's `-encoders` listing, read once.
    encoders: OnceCell<String>,
}

/// A file and one of its streams, by ffprobe's index.
type StreamOf = (PathBuf, u32);

impl<'a> FfmpegCutter<'a> {
    pub fn new(ffmpeg: &Path, ffprobe: &Path, cancel: &'a dyn Cancel) -> Self {
        FfmpegCutter {
            ffmpeg: ffmpeg.to_path_buf(),
            ffprobe: ffprobe.to_path_buf(),
            cancel,
            probed: RefCell::default(),
            packets: RefCell::default(),
            encoders: OnceCell::new(),
        }
    }

    fn run(&self, args: Vec<String>) -> Result<(), Error> {
        let mut command = Command::new(&self.ffmpeg);
        // -nostdin: ffmpeg must never wait on a console; error level keeps the stderr tail to what failed.
        command
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
            .args(args);
        process::run("ffmpeg", command, self.cancel).map(drop)
    }

    pub(crate) fn media(&self, input: &Path) -> Result<Media, Error> {
        if let Some(media) = self.probed.borrow().get(input) {
            return Ok(media.clone());
        }
        let media = probe::streams(&self.ffprobe, input, self.cancel)?;
        self.probed
            .borrow_mut()
            .insert(input.to_path_buf(), media.clone());
        Ok(media)
    }

    fn packets(&self, input: &Path, stream: u32) -> Result<Rc<[Packet]>, Error> {
        let key = (input.to_path_buf(), stream);
        if let Some(packets) = self.packets.borrow().get(&key) {
            return Ok(Rc::clone(packets));
        }
        let start_time = self.media(input)?.start_time;
        let packets: Rc<[Packet]> =
            probe::packets(&self.ffprobe, input, stream, start_time, self.cancel)?.into();
        self.packets.borrow_mut().insert(key, Rc::clone(&packets));
        Ok(packets)
    }

    /// Checks that `output` is as long as `keep` of `input`, so a trim that lost part of the clip is an error and
    /// never replaces the original. A file whose frames come unevenly (a screen recording) may end up to one gap
    /// between frames early at each cut, so the gaps the two cuts fall in set how much may be missing.
    pub(crate) fn check_length(
        &self,
        input: &Path,
        keep: Keep,
        output: &Path,
    ) -> Result<(), Error> {
        /// Rounding on top of the gaps: a few audio packets, or a frame at 24 fps.
        const ROUNDING: Seconds = 0.05;
        let shown = |file: &Path| -> Result<(Vec<Seconds>, Seconds, Seconds), Error> {
            let media = self.media(file)?;
            let stream = media
                .primary()
                .expect("streams() rejects files without streams");
            let times = probe::shown_times(&self.packets(file, stream.index)?);
            match (times.first().copied(), times.last().copied()) {
                (Some(first), Some(last)) => Ok((times, first, last)),
                _ => Err(Error::Probe("no frame is shown".into())),
            }
        };
        let (times, first, last) = shown(input)?;
        let (_, output_first, output_last) = shown(output)?;
        let (start, end) = (keep.start.max(first), keep.end.min(last));
        let want = end - start;
        let got = output_last - output_first;
        let missing = probe::gap_at(&times, start, ROUNDING) + probe::gap_at(&times, end, ROUNDING);
        if (got - want).abs() <= missing + ROUNDING {
            Ok(())
        } else {
            Err(Error::Length { want, got })
        }
    }

    /// This ffmpeg's encoder listing. A failed or canceled listing is an error, never "no encoder", so it can't
    /// send the cut down Windows' whole re-encode instead.
    fn encoders(&self) -> Result<&str, Error> {
        if let Some(listing) = self.encoders.get() {
            return Ok(listing);
        }
        let mut command = Command::new(&self.ffmpeg);
        command.args(["-hide_banner", "-encoders"]);
        let out = process::run("ffmpeg", command, self.cancel)?;
        Ok(self
            .encoders
            .get_or_init(|| String::from_utf8_lossy(&out).into_owned()))
    }
}

/// Whether an `ffmpeg -encoders` listing names `encoder` (its second column).
fn lists(listing: &str, encoder: &str) -> bool {
    listing
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(encoder))
}

/// `-ss <start> -to <end> -i <input>`: both as input options, so ffmpeg seeks (to the keyframe before `start`
/// when copying; decoding up to `start` when encoding) and stops at `end` on the input's timeline.
fn input_args(input: &Path, range: Keep) -> Vec<String> {
    vec![
        "-ss".into(),
        seconds(range.start),
        "-to".into(),
        seconds(range.end),
        "-i".into(),
        path(input),
    ]
}

/// Microsecond precision, the precision of ffprobe's timestamps.
fn seconds(value: Seconds) -> String {
    format!("{value:.6}")
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `-map 0:<index>` for the streams every piece carries: the video and each audio stream. Cover art, chapters, and
/// tags come from the source in `join` (a single copy keeps them by itself); `Media::refusal` turned away anything
/// else before the cut began.
fn map_args(media: &Media) -> Vec<String> {
    media
        .video
        .iter()
        .chain(&media.audio)
        .flat_map(|stream| ["-map".to_owned(), format!("0:{}", stream.index)])
        .collect()
}

impl Cutter for FfmpegCutter<'_> {
    type Error = Error;

    fn keyframes(&self, input: &Path) -> Result<Vec<Seconds>, Error> {
        let media = self.media(input)?;
        let stream = media
            .primary()
            .expect("streams() rejects files without streams");
        let packets = self.packets(input, stream.index)?;
        if media.video.is_none() {
            // Audio-only: packet-level pieces measured badly. Each re-encoded piece carries the encoder's delay and a
            // padded last frame (MP3 came out 46 ms long over 4.8 s), and a whole kept range encodes in well under a
            // second. Reporting only the first packet makes `plan::pieces` return one `Encode` of the range.
            return Ok(packets.iter().take(1).map(|p| p.pts).collect());
        }
        if packets.iter().any(|p| p.hidden) {
            // The clip was cut before without re-encoding, and its edit list hides the frames before that cut.
            // ffmpeg's copy seeks by the hidden frames' times too and carries the edit list along, so a copied piece
            // lost seconds. Decoding honors the edit list, so the whole kept range is encoded.
            return Ok(Vec::new());
        }
        Ok(probe::keyframe_times(&packets))
    }

    fn copy(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Error> {
        let media = self.media(input)?;
        let mut args = input_args(input, range);
        args.extend(map_args(&media));
        args.extend(["-c", "copy"].map(String::from));
        // ffmpeg stops a copy at `-to` by decode time, and with B-frames the next keyframe and a frame after it
        // decode before that instant, so the piece would run two frames long. The frame count of the primary stream
        // pins it: the packets whose presentation time is in the range.
        let primary = media
            .primary()
            .expect("streams() rejects files without streams");
        let packets = self.packets(input, primary.index)?;
        let frames = probe::count_in(&packets, range.start, range.end);
        let limit = if media.video.is_some() {
            "-frames:v"
        } else {
            "-frames:a"
        };
        args.extend([limit.to_owned(), frames.to_string()]);
        args.push(path(output));
        self.run(args)
    }

    fn encode(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Error> {
        let media = self.media(input)?;
        // A phone clip stores its pixels unrotated plus a display matrix. By default ffmpeg rotates the decoded
        // frames upright and drops the matrix, so an encoded piece would be portrait pixels next to copied pieces of
        // landscape pixels with a matrix. Without autorotation the pixels stay as stored and the matrix carries over
        // to the encode, so every piece matches the source (and `video_args`' stored size).
        let mut args = vec!["-noautorotate".to_owned()];
        args.extend(input_args(input, range));
        args.extend(map_args(&media));
        if let Some(video) = &media.video {
            let listing = self.encoders()?;
            let encoder = encoder::video_encoder(&video.codec, &|name| lists(listing, name))?;
            args.extend(encoder::video_args(video, encoder)?);
            if is_mov_family(output) {
                if let Some(timescale) = video.time_base_den {
                    args.extend(["-video_track_timescale".to_owned(), timescale.to_string()]);
                }
                if let Some(tag) = &video.tag {
                    args.extend(["-tag:v".to_owned(), tag.clone()]);
                }
            }
        }
        for (n, audio) in media.audio.iter().enumerate() {
            args.extend(encoder::audio_args(audio, n)?);
        }
        args.push(path(output));
        self.run(args)
    }

    fn join(&self, input: &Path, keep: Keep, pieces: &[&Path], output: &Path) -> Result<(), Error> {
        let Some(first) = pieces.first() else {
            return Err(Error::Probe("nothing to join".into()));
        };
        let list = first.with_file_name("concat.txt");
        let mut text = String::new();
        for piece in pieces {
            text.push_str(&format!("file '{}'\n", concat_escape(piece)));
            // A video piece's audio runs a packet past its last frame (and an encoded piece adds the encoder's
            // padding). `outpoint` ends each piece at its video stream's length, so the pieces butt up frame-exactly.
            if let Some(length) = self.media(piece)?.video.and_then(|v| v.duration) {
                text.push_str(&format!("outpoint {}\n", seconds(length)));
            }
        }
        fs::write(&list, text).map_err(|e| Error::Io("writing the concat list".into(), e))?;
        let mut args: Vec<String> = ["-f", "concat", "-safe", "0", "-i"]
            .map(String::from)
            .to_vec();
        args.push(path(&list));
        // The source again, seeked to the kept start, for what the concat demuxer doesn't carry: its tags, its
        // chapters (ffmpeg shifts them by the seek), and an audio file's cover art.
        args.extend([
            "-ss".to_owned(),
            seconds(keep.start),
            "-i".to_owned(),
            path(input),
        ]);
        args.extend(["-map", "0"].map(String::from));
        for index in self.media(input)?.cover_art {
            args.extend(["-map".to_owned(), format!("1:{index}")]);
        }
        args.extend(["-map_metadata", "1", "-map_chapters", "1", "-c", "copy"].map(String::from));
        args.push(path(output));
        self.run(args)
    }
}

fn is_mov_family(output: &Path) -> bool {
    output
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MOV_FAMILY.contains(&e.to_ascii_lowercase().as_str()))
}

/// A path as the concat demuxer's list wants it: forward slashes, and a quote written as `'\''`.
fn concat_escape(piece: &Path) -> String {
    path(piece).replace('\\', "/").replace('\'', "'\\''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_paths_escape_quotes_and_use_slashes() {
        assert_eq!(
            concat_escape(Path::new(r"C:\a b\it's.mp4")),
            r"C:/a b/it'\''s.mp4"
        );
    }

    #[test]
    fn only_the_mov_family_gets_a_track_timescale() {
        assert!(is_mov_family(Path::new("a.MP4")));
        assert!(!is_mov_family(Path::new("a.mkv")));
    }
}
