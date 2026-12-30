//! What can go wrong in a trim. `Display` is one short reason a card puts after "Couldn't trim: "; `detail`
//! carries the full tool output for the log.

use std::fmt;

/// How many bytes of a tool's stderr an error keeps (the end of it, where ffmpeg says what failed).
pub const STDERR_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug)]
pub enum Error {
    /// The caller set the cancel flag; the work was stopped and partial output removed.
    Canceled,
    /// A file or process operation failed: what was being done, and the OS error.
    Io(String, std::io::Error),
    /// ffmpeg or ffprobe ran and failed (or couldn't start): the tool, its exit code, and the tail of its stderr.
    Tool {
        tool: &'static str,
        code: Option<i32>,
        stderr_tail: String,
    },
    /// A tool's run couldn't be confirmed finished: its output didn't end in time after it exited (what was read
    /// may be a prefix), or it was still running after a cancel killed it. The text is the reason.
    Unended(String),
    /// ffprobe's output wasn't what a trim needs (no streams, bad JSON).
    Probe(String),
    /// A stream the encoder can't match (an unusual codec, profile, or a missing bitrate). The caller can turn
    /// this into a whole-range encode (`docs/trim.md`, Smart cut); `trim_file` does.
    Unmatched(String),
    /// The file has a stream the trim can't carry (subtitles, an unknown data stream), so it refuses rather than
    /// drop it; the text is the reason the card shows ("it has subtitles (mov_text), which a trim can't keep yet").
    Unkept(String),
    /// The result isn't as long as the kept range (both in seconds), so part of the clip went missing.
    Length { want: f64, got: f64 },
    /// A WAV the pure cutter refused.
    Wav(trim::wav::Error),
    /// Windows' MediaComposition failed.
    Compose(String),
}

impl Error {
    /// The full text for the log, including the ffmpeg stderr tail that `Display` leaves out.
    pub fn detail(&self) -> String {
        match self {
            Error::Tool {
                tool,
                code,
                stderr_tail,
            } => format!("{tool} exited with {code:?}:\n{stderr_tail}"),
            other => format!("{other} ({other:?})"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Canceled => f.write_str("canceled"),
            Error::Io(what, e) => write!(f, "{what}: {e}"),
            Error::Tool { tool, code, .. } => match code {
                Some(code) => write!(f, "{tool} failed (exit {code})"),
                None => write!(f, "{tool} didn't run"),
            },
            Error::Unended(why) => f.write_str(why),
            Error::Probe(why) => write!(f, "couldn't read the file's streams: {why}"),
            Error::Unmatched(why) => write!(f, "can't match the source: {why}"),
            Error::Unkept(why) => f.write_str(why),
            Error::Length { want, got } => write!(
                f,
                "the result came out {got:.1} s long instead of {want:.1} s"
            ),
            Error::Wav(e) => write!(f, "{e}"),
            Error::Compose(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<trim::wav::Error> for Error {
    fn from(e: trim::wav::Error) -> Self {
        Error::Wav(e)
    }
}
