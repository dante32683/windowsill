pub(crate) mod child;
mod encoder_selection;
pub(crate) mod lossless;
mod more;

use crate::{
    batch::Cancellation,
    plan::{Format, Kind, Plan, Preset},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

// Preserved encoder policy from docs/design.md, Media. Hardware quantizers
// retain the original NVENC/QSV/AMF settings; they are not new quality tuning.
// Strings keep FFmpeg's existing argument spelling, including bitrate suffixes.
const NORMAL_H264_QUALITY: &str = "18";
const SMALLER_HARDWARE_H264_QUALITY: &str = "26";
const AMF_I_FRAME_QUANTIZER: &str = "18";
const AMF_NORMAL_P_FRAME_QUANTIZER: &str = "20";
const VP9_CRF: &str = "18";
const SMALLER_SOFTWARE_H264_CRF: &str = "24";
const MP3_QUALITY: &str = "0";
const SMALLER_MAX_WIDTH_PX: u32 = 1920;
const SMALLER_MAX_HEIGHT_PX: u32 = 1080;
const SMALLER_VIDEO_BITRATE_FFMPEG: &str = "4M";
const SMALLER_VIDEO_MAX_BITRATE_FFMPEG: &str = "6M";
// The preserved VBV buffer holds twice the maximum one-second video bitrate.
const SMALLER_VIDEO_BUFFER_SIZE_FFMPEG: &str = "12M";
/// Refusals of "More formats" conversions. `gui/src/main.rs` maps these engine
/// messages to short card reasons, so keep them lowercase.
pub const NO_AUDIO_TRACK: &str = "video has no audio track";
pub const MULTIPLE_AUDIO_TRACKS: &str = "video has more than one audio track";
pub const NO_VIDEO_TRACK: &str = "video has no video track";
const AAC_BITRATE_FFMPEG: &str = "256k";
const OPUS_BITRATE_FFMPEG: &str = "192k";
// Existing validation policy tolerates container duration rounding and padding:
// the larger of one second or one percent (docs/design.md, Media).
const DURATION_TOLERANCE_SECONDS: f64 = 1.0;
const DURATION_TOLERANCE_FRACTION: f64 = 0.01;
// FFmpeg's progress out_time_us field reports microseconds by definition.
const MICROSECONDS_PER_SECOND: f64 = 1_000_000.0;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Stream {
    pub index: u32,
    #[serde(default)]
    pub codec_type: String,
    #[serde(default)]
    pub codec_name: String,
    #[serde(default)]
    pub codec_tag_string: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub pix_fmt: String,
    /// ffprobe expresses bitrates and bit depths as decimal strings, or omits them.
    #[serde(default)]
    pub bit_rate: Option<String>,
    #[serde(default)]
    pub bits_per_raw_sample: String,
    #[serde(default)]
    pub color_transfer: String,
    /// Audio: ffprobe prints the rate as a string such as "44100".
    #[serde(default)]
    pub sample_rate: String,
    #[serde(default)]
    pub channels: u32,
    #[serde(default)]
    pub channel_layout: String,
    /// The stream's duration in `time_base` units: for WAV and FLAC, whose time base is 1/sample rate,
    /// the number of samples.
    #[serde(default)]
    pub duration_ts: Option<i64>,
    #[serde(default)]
    pub time_base: String,
    /// ffprobe's rational frame rate such as "30000/1001"; "0/0" when unknown.
    #[serde(default)]
    pub avg_frame_rate: String,
    #[serde(default)]
    pub disposition: std::collections::BTreeMap<String, i32>,
    #[serde(default)]
    pub tags: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub side_data_list: Vec<serde_json::Value>,
}
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ProbeFormat {
    #[serde(default)]
    pub format_name: String,
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub tags: std::collections::BTreeMap<String, String>,
}
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Probe {
    pub streams: Vec<Stream>,
    #[serde(default)]
    pub format: ProbeFormat,
    #[serde(default)]
    pub chapters: Vec<serde_json::Value>,
}
impl Probe {
    pub fn duration(&self) -> Option<f64> {
        self.format
            .duration
            .as_ref()?
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite() && *x > 0.)
    }
}

/// The full path of the `name` tool (ffmpeg, ffprobe): beside this exe, on PATH, or in WinGet's Gyan install. Always
/// absolute, since callers start it with `sill::job::Job::spawn`, which takes only a full path.
pub fn tool(name: &str) -> Result<PathBuf> {
    let executable = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::current_exe()?.parent() {
        let path = dir.join(&executable);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Some(p) = std::env::var_os("PATH").and_then(|paths| on_path(&executable, &paths)) {
        return Ok(p);
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let packages = PathBuf::from(local).join("Microsoft/WinGet/Packages");
        if let Ok(entries) = std::fs::read_dir(packages) {
            for package in entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("Gyan.FFmpeg_"))
            {
                if let Ok(versions) = std::fs::read_dir(package.path()) {
                    for v in versions.flatten() {
                        let p = v.path().join("bin").join(&executable);
                        if p.is_file() {
                            return Ok(p);
                        }
                    }
                }
            }
        }
    }
    bail!("{executable} not found beside Flip, on PATH, or in the WinGet Gyan install")
}
/// The first `executable` in a PATH value's folders, made absolute: a relative entry (`tools`) is taken from the
/// current directory, as a shell would, rather than handed on as a relative path.
fn on_path(executable: &str, paths: &std::ffi::OsStr) -> Option<PathBuf> {
    std::env::split_paths(paths)
        .map(|dir| dir.join(executable))
        .find(|p| p.is_file())
        .and_then(|p| std::path::absolute(p).ok())
}
/// Whether every media conversion's tools are present: ffprobe reads the input before ffmpeg converts it, so
/// either one missing fails every video, audio, and animated-image conversion.
pub fn tools_found() -> bool {
    tool("ffmpeg").is_ok() && tool("ffprobe").is_ok()
}
pub fn command(name: &str) -> Result<Command> {
    let mut cmd = Command::new(tool(name)?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW.0);
    }
    cmd.stdin(std::process::Stdio::null());
    Ok(cmd)
}
pub fn probe(path: &Path) -> Result<Probe> {
    probe_cancellable(path, &Cancellation::default())
}
pub(crate) fn probe_cancellable(path: &Path, cancellation: &Cancellation) -> Result<Probe> {
    let mut command = command("ffprobe")?;
    command
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-show_chapters",
            "-of",
            "json",
        ])
        .arg(path);
    let mut output = Vec::new();
    let (status, stderr) = child::run(&mut command, cancellation, |bytes| {
        output.extend_from_slice(bytes)
    })?;
    ensure!(status.success(), "ffprobe: {}", stderr);
    let probe: Probe = serde_json::from_slice(&output)?;
    ensure!(!probe.streams.is_empty(), "media has no streams");
    Ok(probe)
}
/// Conservative, explicit container policy. Unknown/data/attachment streams
/// remain errors if neither copy nor a defined encoder can preserve them.
pub fn fits(stream: &Stream, target: Format) -> bool {
    use Format::*;
    let codec = stream.codec_name.as_str();
    match (target, stream.codec_type.as_str()) {
        (Mkv, "video" | "audio" | "subtitle" | "attachment") => {
            !codec.is_empty() && codec != "unknown"
        }
        (Mp4 | Mov, "video") => {
            matches!(codec, "h264" | "hevc" | "av1" | "mpeg4" | "mjpeg" | "png")
                || (target == Mov && matches!(codec, "prores" | "dnxhd"))
        }
        (Mp4 | Mov, "audio") => {
            matches!(codec, "aac" | "mp3" | "alac" | "ac3" | "eac3")
                || (target == Mov && codec.starts_with("pcm_"))
        }
        (Mp4 | Mov, "subtitle") => codec == "mov_text",
        (Webm, "video") => matches!(codec, "vp8" | "vp9" | "av1"),
        (Webm, "audio") => matches!(codec, "opus" | "vorbis"),
        (Webm, "subtitle") => codec == "webvtt",
        (Mp3, "audio") => codec == "mp3",
        (Mp3, "video") => matches!(codec, "mjpeg" | "png") && attached(stream),
        (M4a, "audio") => matches!(codec, "aac" | "alac"),
        (M4a, "video") => matches!(codec, "mjpeg" | "png") && attached(stream),
        (Wav, "audio") => codec.starts_with("pcm_"),
        (Flac, "audio") => codec == "flac",
        (Flac, "video") => matches!(codec, "mjpeg" | "png") && attached(stream),
        (Opus, "audio") => codec == "opus",
        _ => false,
    }
}
fn attached(s: &Stream) -> bool {
    s.disposition.get("attached_pic") == Some(&1)
}
pub fn can_remux(probe: &Probe, target: Format, preset: Preset) -> bool {
    !probe.streams.is_empty()
        && !(target == Format::Mp4 && preset == Preset::Smaller)
        && probe.streams.iter().all(|s| fits(s, target))
}
#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub fraction: Option<f64>,
    pub seconds: f64,
    pub frame: Option<u64>,
    pub speed: Option<String>,
}
#[derive(Default)]
pub struct ProgressParser {
    seconds: f64,
    frame: Option<u64>,
    speed: Option<String>,
}
impl ProgressParser {
    pub fn line(&mut self, line: &str, duration: Option<f64>) -> Option<Progress> {
        let (key, value) = line.trim().split_once('=')?;
        match key {
            "out_time_us" => {
                if let Ok(n) = value.parse::<f64>() {
                    self.seconds = (n / MICROSECONDS_PER_SECOND).max(0.);
                }
            }
            "frame" => self.frame = value.parse().ok(),
            "speed" => self.speed = Some(value.into()),
            "progress" => {
                return Some(Progress {
                    fraction: duration.map(|d| (self.seconds / d).clamp(0., 1.)),
                    seconds: self.seconds,
                    frame: self.frame,
                    speed: self.speed.clone(),
                });
            }
            _ => (),
        }
        None
    }
}
pub(crate) fn hardware(cancellation: &Cancellation) -> Result<Option<&'static str>> {
    Ok(encoder_selection::select(cancellation)?.encoder)
}
fn text_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text"
    )
}
/// Keeps each output stream's flags, since `-map` alone drops some of them.
fn disposition_args(output_index: usize, stream: &Stream) -> [String; 2] {
    let dispositions = stream
        .disposition
        .iter()
        .filter(|(_, value)| **value != 0)
        .map(|(key, _)| key.as_str())
        .collect::<Vec<_>>()
        .join("+");
    [
        format!("-disposition:{output_index}"),
        if dispositions.is_empty() {
            "0".into()
        } else {
            dispositions
        },
    ]
}
/// The FFmpeg encoder Flip uses for an audio output.
fn audio_encoder(target: Format) -> &'static str {
    match target {
        Format::Mp3 => "libmp3lame",
        Format::Wav => "pcm_s24le",
        Format::Flac => "flac",
        Format::Opus | Format::Webm => "libopus",
        _ => "aac",
    }
}
fn audio_encoder_args(target: Format, output_index: usize) -> Vec<String> {
    let codec = audio_encoder(target);
    let mut args = vec![format!("-c:{output_index}"), codec.into()];
    if codec == "libmp3lame" {
        args.extend([format!("-q:{output_index}"), MP3_QUALITY.into()]);
    }
    if matches!(codec, "aac" | "libopus") {
        args.extend([
            format!("-b:{output_index}"),
            if codec == "aac" {
                AAC_BITRATE_FFMPEG
            } else {
                OPUS_BITRATE_FFMPEG
            }
            .into(),
        ]);
    }
    args
}
/// The codec name ffprobe reports for a stream written by this FFmpeg encoder.
fn probed_codec_name(encoder: &str) -> &str {
    match encoder {
        "libx264" => "h264",
        "libvpx-vp9" => "vp9",
        "libmp3lame" => "mp3",
        "libopus" => "opus",
        "srt" => "subrip",
        other => other,
    }
}
mod runner;
pub(crate) use runner::{run_ffmpeg, run_ffmpeg_budgeted};
pub fn encoding_args(
    probe: &Probe,
    target: Format,
    preset: Preset,
    hw: Option<&str>,
) -> Result<Vec<String>> {
    let mut args = vec![
        "-map".into(),
        "0".into(),
        "-map_metadata".into(),
        "0".into(),
        "-map_chapters".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
    ];
    let smaller = target == Format::Mp4 && preset == Preset::Smaller;
    let mut audio_count = 0;
    for (output_index, s) in probe.streams.iter().enumerate() {
        args.extend(disposition_args(output_index, s));
        if s.codec_type == "audio" {
            audio_count += 1;
        }
        if fits(s, target) && !(smaller && s.codec_type == "video" && !attached(s)) {
            continue;
        }
        let option = format!("-c:{output_index}");
        match s.codec_type.as_str() {
            "video" if !attached(s) && target.is_video() => {
                let encoder = if target == Format::Webm {
                    "libvpx-vp9"
                } else {
                    hw.unwrap_or("libx264")
                };
                args.extend([option, encoder.into()]);
                match encoder {
                    "h264_nvenc" => args.extend([
                        "-preset".into(),
                        "p6".into(),
                        "-rc".into(),
                        "vbr".into(),
                        format!("-cq:{output_index}"),
                        if smaller {
                            SMALLER_HARDWARE_H264_QUALITY
                        } else {
                            NORMAL_H264_QUALITY
                        }
                        .into(),
                    ]),
                    "h264_qsv" => args.extend([
                        "-preset".into(),
                        "slow".into(),
                        format!("-global_quality:{output_index}"),
                        if smaller {
                            SMALLER_HARDWARE_H264_QUALITY
                        } else {
                            NORMAL_H264_QUALITY
                        }
                        .into(),
                    ]),
                    "h264_amf" => args.extend([
                        "-quality".into(),
                        "quality".into(),
                        "-rc".into(),
                        "cqp".into(),
                        format!("-qp_i:{output_index}"),
                        AMF_I_FRAME_QUANTIZER.into(),
                        format!("-qp_p:{output_index}"),
                        if smaller {
                            SMALLER_HARDWARE_H264_QUALITY
                        } else {
                            AMF_NORMAL_P_FRAME_QUANTIZER
                        }
                        .into(),
                    ]),
                    "libvpx-vp9" => args.extend([
                        format!("-crf:{output_index}"),
                        VP9_CRF.into(),
                        format!("-b:{output_index}"),
                        "0".into(),
                    ]),
                    _ => args.extend([
                        "-preset".into(),
                        "slow".into(),
                        format!("-crf:{output_index}"),
                        if smaller {
                            SMALLER_SOFTWARE_H264_CRF
                        } else {
                            NORMAL_H264_QUALITY
                        }
                        .into(),
                    ]),
                }
                args.extend([format!("-pix_fmt:{output_index}"), "yuv420p".into()]);
                if smaller {
                    args.extend([
                        format!("-filter:{output_index}"),
                        format!("scale=w='min({SMALLER_MAX_WIDTH_PX},iw)':h='min({SMALLER_MAX_HEIGHT_PX},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1"),
                        format!("-b:{output_index}"), SMALLER_VIDEO_BITRATE_FFMPEG.into(),
                        format!("-maxrate:{output_index}"), SMALLER_VIDEO_MAX_BITRATE_FFMPEG.into(),
                        format!("-bufsize:{output_index}"), SMALLER_VIDEO_BUFFER_SIZE_FFMPEG.into(),
                    ]);
                } else {
                    args.extend([
                        format!("-filter:{output_index}"),
                        "pad=ceil(iw/2)*2:ceil(ih/2)*2".into(),
                    ]);
                }
            }
            "audio" => args.extend(audio_encoder_args(target, output_index)),
            "subtitle" if text_subtitle(&s.codec_name) && target.is_video() => {
                args.extend([
                    option,
                    if target == Format::Webm {
                        "webvtt"
                    } else if target == Format::Mkv {
                        "srt"
                    } else {
                        "mov_text"
                    }
                    .into(),
                ]);
            }
            _ => bail!(
                "cannot preserve stream {} ({} / {}) in {}; original left intact",
                s.index,
                s.codec_type,
                s.codec_name,
                target.extension()
            ),
        }
    }
    if !target.is_video() && audio_count > 1 {
        bail!(
            "{} supports one audio stream; refusing to discard tracks",
            target.extension()
        );
    }
    if matches!(target, Format::Mp4 | Format::Mov | Format::M4a) {
        args.extend(["-movflags".into(), "+faststart+use_metadata_tags".into()]);
    }
    Ok(args)
}
// Retry only failures attributed to the selected hardware encoder/device.
// I/O, muxing, unsupported streams, and validation failures are not retryable.
pub(crate) fn hardware_failure(message: &str, encoder: &str) -> bool {
    message.contains(encoder)
        && [
            "No capable devices found",
            "Cannot load",
            "Cannot init",
            "cannot init",
            "Error initializing",
            "Failed to initialise",
            "Failed to initialize",
            "No device available",
            "unsupported device",
            // NVENC rejects a source frame below its minimum size (a 101x51 GIF) after the
            // 320x240 probe passed; software encoding takes any size.
            "InitializeEncoder failed",
            "Error while opening encoder",
        ]
        .iter()
        .any(|reason| message.contains(reason))
}

#[derive(Debug)]
struct HardwareUnavailable(String);

impl std::fmt::Display for HardwareUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ffmpeg hardware encoder: {}", self.0)
    }
}
impl std::error::Error for HardwareUnavailable {}

pub fn convert(plan: &Plan, output: &Path, callback: &dyn Fn(Progress)) -> Result<Probe> {
    convert_cancellable(plan, output, callback, &Cancellation::default())
}

pub fn convert_cancellable(
    plan: &Plan,
    output: &Path,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
) -> Result<Probe> {
    let before = probe_cancellable(&plan.input, cancellation)?;
    if plan.more && plan.detection.kind == Kind::Video {
        return more::convert(plan, &before, output, callback, cancellation);
    }
    let remux = can_remux(&before, plan.target, plan.preset);
    let selection = if !remux
        && plan.target != Format::Webm
        && before.streams.iter().any(|s| s.codec_type == "video")
    {
        encoder_selection::select(cancellation)?
    } else {
        encoder_selection::Selection::default()
    };
    let hw = selection.encoder;
    let run = |hardware: Option<&str>| -> Result<()> {
        cancellation.check()?;
        let args = encoding_args(&before, plan.target, plan.preset, hardware)?;
        // Every attempt starts with a fresh file and fresh measured progress.
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(output)?;
        callback(Progress {
            fraction: before.duration().map(|_| 0.0),
            seconds: 0.0,
            frame: None,
            speed: None,
        });
        let (status, message) = run_ffmpeg(
            &[&plan.input],
            &args,
            output,
            before.duration(),
            callback,
            cancellation,
        )?;
        if !status.success() && hardware.is_some_and(|encoder| hardware_failure(&message, encoder))
        {
            return Err(HardwareUnavailable(message.trim().to_owned()).into());
        }
        ensure!(status.success(), "ffmpeg: {}", message.trim());
        Ok(())
    };
    let hardware_succeeded = match run(hw) {
        Ok(()) => hw.is_some(),
        Err(error) if error.is::<HardwareUnavailable>() => {
            selection.record(Some(&format!("{error:#}")), cancellation);
            run(None).with_context(|| format!("hardware attempt failed: {error:#}"))?;
            false
        }
        Err(error) => return Err(error),
    };
    let after = probe_cancellable(output, cancellation)?;
    validate(&before, &after, plan.target)?;
    let args = encoding_args(&before, plan.target, plan.preset, None)?;
    for (index, (source, result)) in before.streams.iter().zip(&after.streams).enumerate() {
        let option = format!("-c:{index}");
        let codec = args
            .windows(2)
            .find(|pair| pair[0] == option)
            .map(|pair| pair[1].as_str());
        let expected = match codec {
            None => source.codec_name.as_str(),
            Some(codec) => probed_codec_name(codec),
        };
        ensure!(
            result.codec_name == expected,
            "unexpected codec in stream {index}"
        );
    }
    if hardware_succeeded {
        selection.record(None, cancellation);
    }
    Ok(after)
}
// ffmpeg muxers regenerate these fields or store them at a different scope.
// Keep all other tags, including location, rotation tags, and defined languages.
fn validate_tags(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
    preserve_title: bool,
) -> Result<()> {
    for (key, value) in before {
        let key_lower = key.to_ascii_lowercase();
        if matches!(
            key_lower.as_str(),
            "encoder"
                | "duration"
                | "bps"
                | "handler_name"
                | "vendor_id"
                | "creation_time"
                | "major_brand"
                | "minor_version"
                | "compatible_brands"
        ) || key_lower.starts_with("number_of_")
            || key_lower.starts_with("_statistics_")
            || (key_lower == "language" && value == "und")
            || (key_lower == "title" && !preserve_title)
        {
            continue;
        }
        let preserved = after
            .iter()
            .any(|(other, actual)| key.eq_ignore_ascii_case(other) && actual == value);
        ensure!(preserved, "{key} metadata changed during conversion");
    }
    Ok(())
}

pub fn validate(before: &Probe, after: &Probe, target: Format) -> Result<()> {
    ensure!(
        before.streams.len() == after.streams.len(),
        "stream count changed during conversion"
    );
    // The generated MOV -> MP4 and M4A -> MP3 regression fixtures preserve
    // format title at format scope. Reject loss for these proven targets;
    // stream-title mappings and other muxers still need equivalent fixtures.
    let preserve_format_title = matches!(target, Format::Mp4 | Format::Mp3);
    validate_tags(
        &before.format.tags,
        &after.format.tags,
        preserve_format_title,
    )?;
    for (a, b) in before.streams.iter().zip(&after.streams) {
        ensure!(
            a.codec_type == b.codec_type,
            "stream type changed during conversion"
        );
        validate_tags(&a.tags, &b.tags, false)?;
        // ffprobe exposes MOV/MP4 rotation through display-matrix side data.
        for data in &a.side_data_list {
            if let Some(rotation) = data.get("rotation") {
                ensure!(
                    b.side_data_list
                        .iter()
                        .any(|d| d.get("rotation") == Some(rotation)),
                    "rotation metadata changed during conversion"
                );
            }
        }
        for (key, value) in &a.disposition {
            // These are the flags written by ffmpeg's matroskaenc, movenc,
            // mp3enc, and flacenc muxers; other containers have no such fields.
            let supported = match target {
                Format::Mkv | Format::Webm => matches!(
                    key.as_str(),
                    "default"
                        | "forced"
                        | "hearing_impaired"
                        | "visual_impaired"
                        | "descriptions"
                        | "original"
                        | "comment"
                ),
                Format::Mp4 | Format::Mov | Format::M4a => {
                    matches!(key.as_str(), "default" | "forced" | "attached_pic")
                }
                Format::Mp3 | Format::Flac => key == "attached_pic",
                _ => false,
            };
            // Muxers may mark the first track default even when no source
            // track was marked; require only flags set on the source.
            if supported && *value != 0 {
                ensure!(
                    b.disposition.get(key).copied().unwrap_or(0) == *value,
                    "stream disposition {key} changed during conversion"
                );
            }
        }
        if attached(a) {
            ensure!(
                attached(b)
                    && a.codec_name == b.codec_name
                    && a.width == b.width
                    && a.height == b.height,
                "cover art changed during conversion"
            );
        }
    }
    ensure!(
        before.chapters.len() == after.chapters.len(),
        "chapter count changed during conversion"
    );
    // Containers use different chapter time bases; allow 10 ms of rounding.
    const CHAPTER_TIME_TOLERANCE_SECONDS: f64 = 0.01;
    for (a, b) in before.chapters.iter().zip(&after.chapters) {
        ensure!(
            a.get("tags") == b.get("tags"),
            "chapter metadata changed during conversion"
        );
        for key in ["start_time", "end_time"] {
            let time =
                |chapter: &serde_json::Value| chapter.get(key)?.as_str()?.parse::<f64>().ok();
            if let Some(start) = time(a) {
                ensure!(
                    time(b).is_some_and(|end| start.is_finite()
                        && end.is_finite()
                        && (start - end).abs() <= CHAPTER_TIME_TOLERANCE_SECONDS),
                    "chapter timing changed during conversion"
                );
            }
        }
    }
    if let (Some(a), Some(b)) = (before.duration(), after.duration()) {
        ensure!(
            (a - b).abs() <= DURATION_TOLERANCE_SECONDS.max(a * DURATION_TOLERANCE_FRACTION),
            "duration changed during conversion"
        );
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    /// A relative PATH entry gives an absolute path (`Job::spawn` refuses a relative one). Tests run in the package
    /// folder, so `src` is a relative entry holding a file this test knows.
    #[test]
    fn a_tool_on_a_relative_path_entry_comes_back_absolute() {
        let entries = std::env::join_paths(["missing-folder", "src"]).unwrap();
        let found = on_path("media.rs", &entries).unwrap();
        assert!(found.is_absolute(), "{}", found.display());
        assert!(found.ends_with("src/media.rs"));
        assert_eq!(on_path("no-such-tool.exe", &entries), None);
    }
    #[test]
    fn mp4_and_mp3_require_representable_format_title_preservation() {
        let mut before: Probe =
            serde_json::from_str(include_str!("../tests/fixtures/h264-aac.json")).unwrap();
        before
            .format
            .tags
            .insert("title".into(), "Container title".into());
        for target in [Format::Mp4, Format::Mp3] {
            assert!(validate(&before, &before, target).is_ok());
            let mut after = before.clone();
            after.format.tags.remove("title");
            assert!(validate(&before, &after, target).is_err());
            after
                .format
                .tags
                .insert("TITLE".into(), "Container title".into());
            assert!(validate(&before, &after, target).is_ok());
            after
                .format
                .tags
                .insert("TITLE".into(), "Changed title".into());
            assert!(validate(&before, &after, target).is_err());
        }
    }

    #[test]
    fn metadata_loss_is_rejected_and_retry_is_limited_to_hardware_failures() {
        let mut before: Probe =
            serde_json::from_str(include_str!("../tests/fixtures/h264-aac.json")).unwrap();
        before.streams[0]
            .tags
            .insert("language".into(), "eng".into());
        before.streams[0].disposition.insert("default".into(), 1);
        before.chapters = vec![
            serde_json::json!({"start_time":"0.000", "end_time":"1.000", "tags":{"title":"Intro"}}),
        ];
        assert!(validate(&before, &before, Format::Mp4).is_ok());
        let mut after = before.clone();
        after.streams[0].tags.clear();
        assert!(validate(&before, &after, Format::Mp4).is_err());
        after = before.clone();
        after.streams[0].disposition.insert("default".into(), 0);
        assert!(validate(&before, &after, Format::Mp4).is_err());
        after = before.clone();
        after.chapters[0]["tags"]["title"] = "Lost".into();
        assert!(validate(&before, &after, Format::Mp4).is_err());
        for (key, value) in [
            ("location", "+37.0-122.0/"),
            ("com.apple.quicktime.location.ISO6709", "+37.0-122.0/"),
            ("rotate", "90"),
        ] {
            let mut source = before.clone();
            source.format.tags.insert(key.into(), value.into());
            assert!(validate(&source, &before, Format::Mp4).is_err());
            source = before.clone();
            source.streams[0].tags.insert(key.into(), value.into());
            assert!(validate(&source, &before, Format::Mp4).is_err());
        }
        let mut source = before.clone();
        source.streams[0].side_data_list = vec![serde_json::json!({"rotation": 90})];
        assert!(validate(&source, &before, Format::Mp4).is_err());
        source = before.clone();
        source.streams[0]
            .disposition
            .insert("hearing_impaired".into(), 1);
        assert!(validate(&source, &before, Format::Mp4).is_ok());
        assert!(validate(&source, &before, Format::Mkv).is_err());
        assert!(hardware_failure(
            "[h264_nvenc] No capable devices found",
            "h264_nvenc"
        ));
        assert!(hardware_failure(
            "[h264_nvenc @ 0x1] InitializeEncoder failed: invalid param (8): Frame Dimension less than the minimum supported value.",
            "h264_nvenc"
        ));
        assert!(!hardware_failure("No space left on device", "h264_nvenc"));
        assert!(!hardware_failure(
            "Error initializing output stream",
            "h264_nvenc"
        ));
    }

    #[test]
    fn progress_uses_microseconds() {
        let mut p = ProgressParser::default();
        p.line("out_time_us=2500000", Some(10.));
        assert_eq!(
            p.line("progress=continue", Some(10.)).unwrap().fraction,
            Some(0.25)
        );
    }
    #[test]
    fn every_stream_controls_remux() {
        let mut p: Probe =
            serde_json::from_str(include_str!("../tests/fixtures/h264-aac.json")).unwrap();
        assert!(can_remux(&p, Format::Mp4, Preset::Normal));
        assert!(!can_remux(&p, Format::Mp4, Preset::Smaller));
        p.streams.push(Stream {
            index: 2,
            codec_type: "data".into(),
            codec_name: "bin_data".into(),
            ..Default::default()
        });
        assert!(!can_remux(&p, Format::Mp4, Preset::Normal));
        assert!(encoding_args(&p, Format::Mp4, Preset::Normal, None).is_err());
    }
    #[test]
    fn transcodes_incompatible_audio_only() {
        let p: Probe =
            serde_json::from_str(include_str!("../tests/fixtures/h264-flac-subtitle.json"))
                .unwrap();
        let a = encoding_args(&p, Format::Mp4, Preset::Normal, None).unwrap();
        assert!(a.windows(2).any(|x| x == ["-c:1", "aac"]));
        assert!(a.windows(2).any(|x| x == ["-c:2", "mov_text"]));
        assert!(!a.iter().any(|x| x == "libx264"));
    }
}
