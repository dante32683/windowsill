//! Streaming packet accounting and bounded-resolution VMAF. No complete packet log is retained.
use super::*;

pub(super) const MAX_WIDTH: u32 = 1920;
pub(super) const MAX_HEIGHT: u32 = 1080;
const MAX_LINE: usize = 4096;
const DECODER_THREADS: &str = "1";

pub(super) fn start_time(input: &Path, cancellation: &Cancellation) -> Result<f64> {
    let mut command = media::command("ffprobe")?;
    command
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=start_time",
            "-of",
            "csv=p=0",
        ])
        .arg(input);
    let mut bytes = Vec::new();
    let (status, error) = media::child::run(&mut command, cancellation, |chunk| {
        let take = chunk.len().min(MAX_LINE.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..take]);
    })?;
    ensure!(
        status.success() && error.trim().is_empty(),
        "couldn't read video start time: {error}"
    );
    let value = String::from_utf8_lossy(&bytes)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite());
    value.context("video has no finite start timestamp")
}

#[derive(Default)]
struct Packets {
    line: Vec<u8>,
    video: u64,
    other: u64,
    malformed: bool,
}
impl Packets {
    fn feed(&mut self, bytes: &[u8], window: Option<Window>, video: u32) {
        for byte in bytes {
            if *byte == b'\n' {
                self.packet(window, video);
                self.line.clear();
            } else if self.line.len() < MAX_LINE {
                self.line.push(*byte);
            } else {
                self.malformed = true;
            }
        }
    }
    fn packet(&mut self, window: Option<Window>, video: u32) {
        let line = String::from_utf8_lossy(&self.line);
        if line.trim().is_empty() {
            return;
        }
        let mut stream = None;
        let mut timestamp = None;
        let mut size = None;
        for field in line.trim().split('|') {
            if let Some((key, value)) = field.split_once('=') {
                match key {
                    "stream_index" => stream = value.parse::<u32>().ok(),
                    "pts_time" => {
                        timestamp = value.parse::<f64>().ok().filter(|value| value.is_finite())
                    }
                    "size" => size = value.parse::<u64>().ok(),
                    _ => (), // ffprobe may append a packet's side-data section.
                }
            }
        }
        let (Some(stream), Some(size)) = (stream, size) else {
            self.malformed = true;
            return;
        };
        if let Some(window) = window {
            let Some(timestamp) = timestamp else {
                self.malformed = true;
                return;
            };
            if timestamp < window.start || timestamp >= window.start + window.seconds {
                return;
            }
        }
        if stream == video {
            self.video = self.video.saturating_add(size);
        } else {
            self.other = self.other.saturating_add(size);
        }
    }
}

pub(super) fn packet_bytes(
    input: &Path,
    window: Option<Window>,
    video: u32,
    cancellation: &Cancellation,
) -> Result<(u64, u64)> {
    let mut command = media::command("ffprobe")?;
    command.args(["-v", "error"]);
    if let Some(window) = window {
        // Absolute end: %+duration ends relative to the keyframe actually sought, which can precede
        // our window by an entire GOP. Discard those preceding packets by PTS below.
        command.args([
            "-read_intervals",
            &format!("{}%{}", window.start, window.start + window.seconds),
        ]);
    }
    command
        .args([
            "-show_packets",
            "-show_entries",
            "packet=stream_index,pts_time,size",
            "-of",
            "compact=p=0:nk=0",
        ])
        .arg(input);
    let mut packets = Packets::default();
    let (status, error) = media::child::run(&mut command, cancellation, |bytes| {
        packets.feed(bytes, window, video)
    })?;
    if !packets.line.is_empty() {
        packets.packet(window, video);
    }
    ensure!(
        status.success() && error.trim().is_empty() && !packets.malformed,
        "couldn't count sample packet bytes: {}",
        error.trim()
    );
    ensure!(
        packets.video > 0,
        "sample window has no timestamped video packets"
    );
    Ok((packets.video, packets.other))
}

fn scale(width: u32, height: u32) -> (u32, u32) {
    let ratio = (f64::from(MAX_WIDTH) / f64::from(width))
        .min(f64::from(MAX_HEIGHT) / f64::from(height))
        .min(1.0);
    let even = |value: u32| ((f64::from(value) * ratio).floor() as u32 / 2 * 2).max(2);
    (even(width), even(height))
}

pub(super) fn window_score(
    job: &Job<'_>,
    candidate: &Path,
    candidate_video: u32,
    window: Window,
    full: bool,
) -> Result<f64> {
    let mut command = media::command("ffmpeg")?;
    command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "info",
            "-filter_threads",
            "1",
            "-filter_complex_threads",
            "1",
            "-threads",
            DECODER_THREADS,
            "-ss",
            &window.start.to_string(),
            "-noautorotate",
            "-i",
        ])
        .arg(&job.plan.input);
    command
        .args([
            "-threads",
            DECODER_THREADS,
            "-ss",
            &if full {
                window.start.to_string()
            } else {
                "0".into()
            },
            "-noautorotate",
            "-i",
        ])
        .arg(candidate);
    let (width, height) = scale(job.video.width, job.video.height);
    // Trim both inputs before framesync. setpts removes container start offsets; matching spans keep
    // original frame cadence. shortest/repeatlast prevent a truncated candidate repeating its tail.
    let normalize = format!(
        "trim=duration={},setpts=PTS-STARTPTS,scale={width}:{height}:flags=bicubic,format=yuv420p",
        window.seconds
    );
    let filter = format!(
        "[0:{}]{normalize}[ref];[1:{candidate_video}]{normalize}[dist];[dist][ref]libvmaf=model=version=vmaf_v0.6.1:n_threads=1:n_subsample=1:shortest=1:repeatlast=0",
        job.video.index
    );
    command.args(["-lavfi", &filter, "-an", "-sn", "-dn", "-f", "null", "-"]);
    let (status, message) = media::child::run_with_memory_budget(
        &mut command,
        job.cancellation,
        |_| {},
        crate::images::IMAGE_MEMORY_BUDGET,
    )?;
    ensure!(status.success(), "VMAF check failed: {}", message.trim());
    let value = message
        .lines()
        .rev()
        .find_map(|line| {
            line.split_once("VMAF score: ")?
                .1
                .trim()
                .parse::<f64>()
                .ok()
        })
        .filter(|score| score.is_finite())
        .context("VMAF produced no finite score")?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packet_accounting_excludes_seek_preroll_and_keeps_copied_stream_bytes() {
        let mut packets = Packets::default();
        let window = Some(Window {
            start: 10.0,
            seconds: 2.0,
        });
        packets.feed(
            b"stream_index=0|pts_time=9.5|size=500\nstream_index=0|pts_time=10.0|size=100",
            window,
            0,
        );
        packets.feed(
            b"0\nstream_index=1|pts_time=11.5|size=200\nstream_index=0|pts_time=12.0|size=500\n",
            window,
            0,
        );
        assert_eq!((packets.video, packets.other), (1000, 200));
        assert!(!packets.malformed);
        packets.feed(b"stream_index=0|pts_time=N/A|size=10\n", window, 0);
        assert!(packets.malformed);
    }
    #[test]
    fn scoring_is_never_larger_than_1080p_and_preserves_portrait_shape() {
        assert_eq!(scale(3840, 2160), (1920, 1080));
        assert_eq!(scale(2160, 3840), (606, 1080));
        assert_eq!(scale(640, 480), (640, 480));
    }
}
