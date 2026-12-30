//! ffprobe: the streams a cut has to match, and the keyframe times (`docs/trim.md`, Smart cut).

use crate::Cancel;
use crate::error::Error;
use crate::process;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use trim::Seconds;

/// One stream's parameters, from ffprobe's stream entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stream {
    pub index: u32,
    /// ffprobe's `codec_name` ("h264", "hevc", "av1", "aac", "mp3", "opus").
    pub codec: String,
    pub profile: Option<String>,
    pub pix_fmt: Option<String>,
    pub width: u32,
    pub height: u32,
    /// `avg_frame_rate` ("30000/1001") when it is set, else `r_frame_rate`: an ffmpeg `-r` value.
    pub frame_rate: Option<String>,
    /// Bits per second: the stream's own, or for a lone stream the container's.
    pub bit_rate: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    /// The denominator of the stream's `time_base` ("1/15360"), reused as the pieces' track timescale.
    pub time_base_den: Option<u32>,
    /// The stream's duration in seconds, when the container states one.
    pub duration: Option<f64>,
    /// ffprobe's `codec_tag_string` ("avc1", "hvc1", "av01"): what an MP4 names the codec, kept so a re-encoded piece
    /// is tagged like the source (an HEVC piece tagged `hev1` next to `hvc1` ones confuses players).
    pub tag: Option<String>,
}

/// ffprobe's `codec_tag_string` for the timed camera metadata phones record beside the picture: Google Camera's
/// `mett` (every Pixel clip) and Apple's `mebx` (every iPhone clip). ffmpeg can't write them back (their codec is
/// "unknown" to it), no player reads them, and refusing them would refuse every phone video, so a trim leaves them
/// out. Any other data stream refuses the trim (`Media::refusal`).
const CAMERA_METADATA_TAGS: [&str; 2] = ["mett", "mebx"];
/// The `codec_tag_string` of the text track an MP4 or MOV stores its chapters in. ffprobe lists it as a data stream;
/// it is remade from the chapters (`-map_chapters`), so it is not a stream of its own to carry.
const CHAPTER_TRACK_TAG: &str = "text";

/// The streams of a file as a trim sees them: what it carries and what it can't.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    /// The video stream (the first one that isn't cover art).
    pub video: Option<Stream>,
    /// Every audio stream, in file order: each is copied, or re-encoded in its own codec in an encoded piece.
    pub audio: Vec<Stream>,
    /// The stream indexes of cover art (attached pictures), copied from the source into an audio file's result.
    pub cover_art: Vec<u32>,
    /// Whether the file has chapters; the result gets them shifted to the kept range.
    pub chapters: bool,
    /// The streams a trim can't keep, described for the refusal ("subtitles (mov_text)").
    pub unkept: Vec<String>,
    /// When the file's first stream starts, in seconds: 0 for most files. ffprobe's packet times count from the
    /// file's own zero, but `-ss`, `-to`, and a player's position count from here.
    pub start_time: Seconds,
}

impl Media {
    /// The stream whose packets are the cut points: video, or for an audio-only file its first audio stream.
    pub fn primary(&self) -> Option<&Stream> {
        self.video.as_ref().or(self.audio.first())
    }

    /// `Error::Unkept` naming what a smart cut can't carry, or `None` when it carries every stream.
    pub fn refusal(&self) -> Option<Error> {
        let mut unkept = self.unkept.clone();
        if self.video.is_some() && !self.cover_art.is_empty() {
            // A video's pieces are joined by the concat demuxer, which can't carry a still picture across them.
            unkept.push("cover art".into());
        }
        (!unkept.is_empty()).then(|| {
            Error::Unkept(format!(
                "it has {}, which a trim can't keep yet",
                unkept.join(", ")
            ))
        })
    }

    /// `Error::Unkept` for what Windows' re-encode (MediaComposition: one video and one audio stream, no chapters,
    /// tags, or cover art) would drop, or `None` when it would keep everything. `why` is why the smart cut gave up.
    pub fn composition_refusal(&self, why: &str) -> Option<Error> {
        let mut lost = Vec::new();
        if self.audio.len() > 1 {
            lost.push(format!("{} audio tracks", self.audio.len()));
        }
        if self.chapters {
            lost.push("chapters".into());
        }
        if !self.cover_art.is_empty() {
            lost.push("cover art".into());
        }
        (!lost.is_empty()).then(|| {
            Error::Unkept(format!(
                "it has {}, which Windows' re-encode can't keep ({why})",
                lost.join(", ")
            ))
        })
    }
}

/// Reads the streams of `input`.
pub fn streams(ffprobe: &Path, input: &Path, cancel: &dyn Cancel) -> Result<Media, Error> {
    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
            "-show_chapters",
        ])
        .arg(input);
    let out = process::run("ffprobe", command, cancel)?;
    parse_streams(&out)
}

pub fn parse_streams(json: &[u8]) -> Result<Media, Error> {
    let root: Value = serde_json::from_slice(json).map_err(|e| Error::Probe(e.to_string()))?;
    let streams = root["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let stream_count = streams.len();
    let container_rate = parse_u64(&root["format"]["bit_rate"]);
    let chapters = root["chapters"].as_array().is_some_and(|c| !c.is_empty());
    let mut media = Media {
        chapters,
        ..Media::default()
    };
    for entry in streams {
        let cover_art = entry["disposition"]["attached_pic"].as_i64() == Some(1);
        let mut stream = read_stream(entry);
        if stream.bit_rate.is_none() && stream_count == 1 {
            stream.bit_rate = container_rate;
        }
        let tag = entry["codec_tag_string"].as_str().unwrap_or_default();
        let codec = || stream.codec.clone();
        match entry["codec_type"].as_str().unwrap_or_default() {
            "video" if cover_art => media.cover_art.push(stream.index),
            "video" if media.video.is_none() => media.video = Some(stream),
            "video" => media
                .unkept
                .push(format!("a second video stream ({})", codec())),
            "audio" => media.audio.push(stream),
            "subtitle" => media.unkept.push(format!("subtitles ({})", codec())),
            "data" if CAMERA_METADATA_TAGS.contains(&tag) => {}
            "data" if chapters && tag == CHAPTER_TRACK_TAG => {}
            "data" => media.unkept.push(format!("a data stream ({tag})")),
            "attachment" => media.unkept.push("an attachment".into()),
            other => media.unkept.push(format!("a stream of type {other}")),
        }
    }
    if media.primary().is_none() {
        return Err(Error::Probe("no video or audio stream".into()));
    }
    media.start_time = root["format"]["start_time"]
        .as_str()
        .and_then(|time| time.parse().ok())
        .unwrap_or(0.0);
    Ok(media)
}

fn read_stream(entry: &Value) -> Stream {
    let text = |key: &str| entry[key].as_str().map(str::to_owned);
    let number = |key: &str| entry[key].as_u64().map(|n| n as u32);
    let rate = |key: &str| text(key).filter(|r| !matches!(r.as_str(), "0/0" | "0/1"));
    Stream {
        index: number("index").unwrap_or(0),
        codec: text("codec_name").unwrap_or_default(),
        profile: text("profile"),
        pix_fmt: text("pix_fmt"),
        width: number("width").unwrap_or(0),
        height: number("height").unwrap_or(0),
        frame_rate: rate("avg_frame_rate").or_else(|| rate("r_frame_rate")),
        bit_rate: parse_u64(&entry["bit_rate"]),
        // ffprobe prints sample_rate as a string.
        sample_rate: parse_u64(&entry["sample_rate"]).map(|n| n as u32),
        channels: number("channels"),
        time_base_den: text("time_base")
            .and_then(|t| t.split_once('/').and_then(|(_, d)| d.parse().ok())),
        duration: text("duration").and_then(|d| d.parse().ok()),
        tag: text("codec_tag_string")
            .filter(|t| t.len() == 4 && t.chars().all(|c| c.is_ascii_alphanumeric())),
    }
}

/// ffprobe prints most numbers as JSON strings.
fn parse_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// One packet of a stream, in presentation time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Packet {
    pub pts: Seconds,
    pub key: bool,
    /// Decoded but never shown: an MP4's edit list hides it, as in a clip another program cut without re-encoding.
    pub hidden: bool,
}

/// The packets of `stream`, sorted by presentation time (decode order differs with B-frames), with times counted
/// from `start_time` (`Media::start_time`).
pub fn packets(
    ffprobe: &Path,
    input: &Path,
    stream: u32,
    start_time: Seconds,
    cancel: &dyn Cancel,
) -> Result<Vec<Packet>, Error> {
    let mut command = Command::new(ffprobe);
    command
        .args(["-v", "error", "-select_streams"])
        .arg(stream.to_string())
        .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(input);
    let out = process::run("ffprobe", command, cancel)?;
    let mut packets = parse_packets(&String::from_utf8_lossy(&out));
    if packets.is_empty() {
        return Err(Error::Probe("no packets found".into()));
    }
    for packet in &mut packets {
        packet.pts -= start_time;
    }
    Ok(packets)
}

/// Lines of `pts_time,flags` (`0.000000,K__`; the flags are key, discard, and corrupt); lines without a time (`N/A`)
/// are skipped.
pub fn parse_packets(csv: &str) -> Vec<Packet> {
    let mut packets: Vec<Packet> = csv
        .lines()
        .filter_map(|line| {
            let (time, flags) = line.trim().split_once(',')?;
            Some(Packet {
                pts: time.parse().ok()?,
                key: flags.starts_with('K'),
                hidden: flags.as_bytes().get(1) == Some(&b'D'),
            })
        })
        .collect();
    packets.sort_by(|a, b| a.pts.total_cmp(&b.pts));
    packets
}

/// The keyframe times among `packets`, ascending. For an audio stream every packet is one.
pub fn keyframe_times(packets: &[Packet]) -> Vec<Seconds> {
    packets.iter().filter(|p| p.key).map(|p| p.pts).collect()
}

/// When each shown packet is shown, in order.
pub fn shown_times(packets: &[Packet]) -> Vec<Seconds> {
    packets
        .iter()
        .filter(|p| !p.hidden)
        .map(|p| p.pts)
        .collect()
}

/// How long the picture stands still around `at`: the longest gap between two of `times` that `at` is in or, within
/// `rounding`, next to. 0 outside them.
pub fn gap_at(times: &[Seconds], at: Seconds, rounding: Seconds) -> Seconds {
    times
        .windows(2)
        .filter(|w| w[0] - rounding <= at && at <= w[1] + rounding)
        .map(|w| w[1] - w[0])
        .fold(0.0, f64::max)
}

/// How many packets start in `[start, end)`: the frames a copy of that range carries.
pub fn count_in(packets: &[Packet], start: Seconds, end: Seconds) -> usize {
    let edge = trim::plan::TOLERANCE;
    packets
        .iter()
        .filter(|p| p.pts >= start - edge && p.pts < end - edge)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_are_the_k_flagged_packets_in_order() {
        let csv = "2.000000,K__\n0.000000,K__\n0.033333,___\r\n4.000000,K_D\nN/A,K__\n";
        let packets = parse_packets(csv);
        assert_eq!(keyframe_times(&packets), vec![0.0, 2.0, 4.0]);
        // Packets at 0, 0.033, and 2: two start before 1.0.
        assert_eq!(count_in(&packets, 0.0, 1.0), 2);
    }

    #[test]
    fn only_the_gap_a_cut_falls_in_counts() {
        let times = [0.0, 0.1, 5.1, 5.2, 5.3];
        assert!((gap_at(&times, 3.0, 0.01) - 5.0).abs() < 1e-9);
        assert!(
            (gap_at(&times, 5.105, 0.01) - 5.0).abs() < 1e-9,
            "next to it"
        );
        assert!((gap_at(&times, 5.25, 0.01) - 0.1).abs() < 1e-9);
        assert_eq!(gap_at(&times, 9.0, 0.01), 0.0);
    }

    #[test]
    fn the_shown_times_leave_out_what_an_edit_list_hides() {
        let packets = parse_packets(
            "-1.300000,KD_\n-1.266667,_D_\n0.000000,___\n0.500000,K__\n0.600000,___\n",
        );
        assert_eq!(shown_times(&packets), [0.0, 0.5, 0.6]);
    }

    #[test]
    fn streams_skip_cover_art_and_read_string_numbers() {
        let json = br#"{"streams":[
          {"index":0,"codec_type":"audio","codec_name":"mp3","sample_rate":"44100","channels":2,"bit_rate":"128000","time_base":"1/14112000"},
          {"index":1,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}}],
          "format":{"bit_rate":"130000"}}"#;
        let media = parse_streams(json).unwrap();
        assert!(media.video.is_none());
        assert_eq!(media.cover_art, [1]);
        let audio = &media.audio[0];
        assert_eq!(
            (audio.sample_rate, audio.bit_rate),
            (Some(44100), Some(128000))
        );
        assert_eq!(audio.time_base_den, Some(14112000));
    }

    #[test]
    fn camera_metadata_and_chapter_tracks_pass_and_other_streams_refuse() {
        // A Pixel clip: HEVC, AAC, Google Camera's `mett` track, plus a chapter track.
        let pixel = br#"{"streams":[
          {"index":0,"codec_type":"video","codec_name":"hevc"},
          {"index":1,"codec_type":"audio","codec_name":"aac"},
          {"index":2,"codec_type":"data","codec_name":"none","codec_tag_string":"mett"},
          {"index":3,"codec_type":"data","codec_name":"bin_data","codec_tag_string":"text"}],
          "chapters":[{"start_time":"0.0"}]}"#;
        let media = parse_streams(pixel).unwrap();
        assert!(media.refusal().is_none(), "{:?}", media.unkept);
        assert!(media.chapters);
        // A GoPro's telemetry and a subtitle track are refused, naming both.
        let gopro = br#"{"streams":[
          {"index":0,"codec_type":"video","codec_name":"h264"},
          {"index":1,"codec_type":"data","codec_name":"bin_data","codec_tag_string":"gpmd"},
          {"index":2,"codec_type":"subtitle","codec_name":"mov_text"}]}"#;
        let why = parse_streams(gopro).unwrap().refusal().unwrap().to_string();
        assert_eq!(
            why,
            "it has a data stream (gpmd), subtitles (mov_text), which a trim can't keep yet"
        );
    }

    #[test]
    fn no_streams_is_an_error() {
        assert!(parse_streams(br#"{"streams":[]}"#).is_err());
    }
}
