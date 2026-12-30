//! Trimming a clip to a range, as `crates/preview-card/docs/trim.md` lays out: the pure parts (which pieces of a
//! video are copied and which are re-encoded, and sample-exact WAV cuts) with tests, and the `Cutter` seam a host
//! fills with its decoder and encoder (Flip's ffmpeg, or Windows' own Media Foundation path). No window, no codec,
//! and no file access live here, so every app that links it still installs and works alone.

pub mod plan;
pub mod wav;

use std::path::Path;

/// A moment in a clip, in seconds from its start.
pub type Seconds = f64;

/// The range to keep: `start` to `end`, both in seconds, `start < end`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Keep {
    pub start: Seconds,
    pub end: Seconds,
}

/// How a file is trimmed, chosen from its container and what the host can run (`method_for`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// WAV: the samples between the cuts are copied into a new header; exact and lossless, done in this crate.
    Wav,
    /// Video, and audio ffmpeg can copy packet by packet: `plan::pieces` decides what to copy and what to re-encode,
    /// and a `Cutter` does the work.
    SmartCut,
    /// No ffmpeg: the whole kept range is re-encoded by the host's own path (Media Foundation), exact but lossy.
    Encode,
}

/// Audio containers Trim handles beside video: the open-work note's list.
pub const AUDIO_EXTENSIONS: [&str; 4] = ["mp3", "m4a", "wav", "opus"];

/// The method for a file by its extension and whether the host found ffmpeg (`flip::media::tools_found`). WAV is
/// always exact here; anything else smart-cuts with ffmpeg and re-encodes without it.
pub fn method_for(path: &Path, ffmpeg_found: bool) -> Method {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if extension == "wav" {
        Method::Wav
    } else if ffmpeg_found {
        Method::SmartCut
    } else {
        Method::Encode
    }
}

/// What a smart cut needs from a decoder and encoder. The `preview-card` host implements it over Flip's ffmpeg
/// (ffprobe for `keyframes`, `-c copy` for `copy`, the source's codec and parameters for `encode`, the concat
/// demuxer for `join`); Glimpse's post-recording card implements it over Media Foundation. Paths are the caller's:
/// a trim writes its pieces in a temporary folder and publishes the joined result through Flip's undo journal.
pub trait Cutter {
    type Error;
    /// The times of the clip's keyframes, ascending, in seconds; the first is 0.
    fn keyframes(&self, input: &Path) -> Result<Vec<Seconds>, Self::Error>;
    /// Copies the packets of `range` from `input` into `output` without decoding (the range starts on a keyframe).
    fn copy(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Self::Error>;
    /// Re-encodes `range` of `input` into `output`, matching the source's codec, size, rate, and parameters so the
    /// piece joins the copied ones.
    fn encode(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Self::Error>;
    /// Joins `pieces`, in order, into `output` without re-encoding. `input` and `keep` are the source and the
    /// kept range, for what the pieces don't carry: the source's chapters (shifted to the kept range), its tags,
    /// and its cover art.
    fn join(
        &self,
        input: &Path,
        keep: Keep,
        pieces: &[&Path],
        output: &Path,
    ) -> Result<(), Self::Error>;
}

/// Trims `input` to `keep` into `output` with `cutter`, following `plan::pieces`: a plan with one copied piece is
/// one copy, otherwise each piece is written to `scratch` (a folder the caller owns and removes) and joined.
pub fn smart_cut<C: Cutter>(
    cutter: &C,
    input: &Path,
    keep: Keep,
    scratch: &Path,
    output: &Path,
) -> Result<(), C::Error> {
    smart_cut_reporting(cutter, input, keep, scratch, output, &|_| {})
}

/// `smart_cut` that tells `progress` how far it is, 0 to 1, after each step of the plan: every piece and the join
/// count as one step each. Coarse, but a step is a second or two; only a long whole-range encode sits at 0 a while.
pub fn smart_cut_reporting<C: Cutter>(
    cutter: &C,
    input: &Path,
    keep: Keep,
    scratch: &Path,
    output: &Path,
    progress: &dyn Fn(f64),
) -> Result<(), C::Error> {
    let keyframes = cutter.keyframes(input)?;
    let pieces = plan::pieces(&keyframes, keep);
    if let [plan::Piece::Copy(range)] = pieces.as_slice() {
        return cutter.copy(input, *range, output);
    }
    let steps = (pieces.len() + 1) as f64;
    let extension = input.extension().and_then(|e| e.to_str()).unwrap_or("bin");
    let mut written = Vec::with_capacity(pieces.len());
    for (index, piece) in pieces.iter().enumerate() {
        let path = scratch.join(format!("piece-{index}.{extension}"));
        match *piece {
            plan::Piece::Copy(range) => cutter.copy(input, range, &path)?,
            plan::Piece::Encode(range) => cutter.encode(input, range, &path)?,
        }
        written.push(path);
        progress((index + 1) as f64 / steps);
    }
    let paths: Vec<&Path> = written.iter().map(PathBuf::as_path).collect();
    cutter.join(input, keep, &paths, output)
}

use std::path::PathBuf;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn method_by_extension_and_tools() {
        assert_eq!(method_for(Path::new("a.WAV"), false), Method::Wav);
        assert_eq!(method_for(Path::new("a.mp4"), true), Method::SmartCut);
        assert_eq!(method_for(Path::new("a.mp4"), false), Method::Encode);
        assert_eq!(method_for(Path::new("a.mp3"), true), Method::SmartCut);
    }

    /// Records the calls a smart cut makes instead of cutting anything.
    struct Recorder {
        keyframes: Vec<Seconds>,
        calls: RefCell<Vec<String>>,
    }

    impl Cutter for Recorder {
        type Error = ();
        fn keyframes(&self, _: &Path) -> Result<Vec<Seconds>, ()> {
            Ok(self.keyframes.clone())
        }
        fn copy(&self, _: &Path, range: Keep, output: &Path) -> Result<(), ()> {
            self.calls.borrow_mut().push(format!(
                "copy {}-{} -> {}",
                range.start,
                range.end,
                output.display()
            ));
            Ok(())
        }
        fn encode(&self, _: &Path, range: Keep, output: &Path) -> Result<(), ()> {
            self.calls.borrow_mut().push(format!(
                "encode {}-{} -> {}",
                range.start,
                range.end,
                output.display()
            ));
            Ok(())
        }
        fn join(&self, _: &Path, _: Keep, pieces: &[&Path], output: &Path) -> Result<(), ()> {
            self.calls
                .borrow_mut()
                .push(format!("join {} -> {}", pieces.len(), output.display()));
            Ok(())
        }
    }

    #[test]
    fn a_cut_between_keyframes_encodes_the_ends_and_joins() {
        let cutter = Recorder {
            keyframes: vec![0.0, 2.0, 4.0, 6.0],
            calls: RefCell::new(Vec::new()),
        };
        smart_cut(
            &cutter,
            Path::new("in.mp4"),
            Keep {
                start: 1.0,
                end: 5.0,
            },
            Path::new("tmp"),
            Path::new("out.mp4"),
        )
        .unwrap();
        let calls = cutter.calls.borrow();
        assert_eq!(
            calls[0],
            format!(
                "encode 1-2 -> {}",
                Path::new("tmp").join("piece-0.mp4").display()
            )
        );
        assert_eq!(
            calls[1],
            format!(
                "copy 2-4 -> {}",
                Path::new("tmp").join("piece-1.mp4").display()
            )
        );
        assert_eq!(
            calls[2],
            format!(
                "encode 4-5 -> {}",
                Path::new("tmp").join("piece-2.mp4").display()
            )
        );
        assert_eq!(calls[3], "join 3 -> out.mp4");
    }

    #[test]
    fn progress_counts_each_piece_and_leaves_the_join() {
        let cutter = Recorder {
            keyframes: vec![0.0, 2.0, 4.0, 6.0],
            calls: RefCell::new(Vec::new()),
        };
        let seen = RefCell::new(Vec::new());
        let keep = Keep {
            start: 1.0,
            end: 5.0,
        };
        smart_cut_reporting(
            &cutter,
            Path::new("in.mp4"),
            keep,
            Path::new("tmp"),
            Path::new("out.mp4"),
            &|fraction| seen.borrow_mut().push(fraction),
        )
        .unwrap();
        // Three pieces and a join: a quarter per step, and the join's own end is the job's.
        assert_eq!(seen.into_inner(), [0.25, 0.5, 0.75]);
    }

    #[test]
    fn a_cut_on_keyframes_is_one_copy() {
        let cutter = Recorder {
            keyframes: vec![0.0, 2.0, 4.0, 6.0],
            calls: RefCell::new(Vec::new()),
        };
        smart_cut(
            &cutter,
            Path::new("in.mp4"),
            Keep {
                start: 2.0,
                end: 6.0,
            },
            Path::new("tmp"),
            Path::new("out.mp4"),
        )
        .unwrap();
        assert_eq!(cutter.calls.borrow().as_slice(), ["copy 2-6 -> out.mp4"]);
    }
}
