//! The audio and video moves of "Smaller, no loss" (design, Smaller no loss): WAV to FLAC, FLAC recompressed,
//! and a same-container remux, each proved against the original before the engine lets it replace it. A
//! failed proof is `lossless::keep`, which the engine reports as "Already as small as it gets".
use super::{
    Probe, Progress, Stream, attached, child, command, disposition_args, fits, probe_cancellable,
    run_ffmpeg, validate,
};
use crate::{
    batch::Cancellation,
    lossless::{keep, keep_because},
    plan::{Format, Plan, Preset},
};
use anyhow::{Result, bail};
use std::path::Path;

/// FLAC compression level 8, the strongest ffmpeg's encoder offers without its experimental options
/// (design: "FLAC, compression level 8").
const FLAC_COMPRESSION_LEVEL: &str = "8";
/// Codec parameters, as ffprobe names them, that a remux must leave as they were. `same_codec_configuration`
/// compares the codec configuration bytes. `avg_frame_rate` isn't here: ffprobe works it out from the stream's length,
/// which a copy can round differently (a Pixel clip, 2026-12-31), and the packet hashes cover every frame's time.
const CODEC_PARAMETER_KEYS: [&str; 20] = [
    "codec_name",
    "profile",
    "level",
    "width",
    "height",
    "coded_width",
    "coded_height",
    "pix_fmt",
    "color_range",
    "color_space",
    "color_transfer",
    "color_primaries",
    "chroma_location",
    "field_order",
    "sample_aspect_ratio",
    "display_aspect_ratio",
    "sample_fmt",
    "sample_rate",
    "channels",
    "channel_layout",
];
/// Options that make ffmpeg stop at damaged input instead of skipping it, ahead of `-i`: `explode` turns
/// every detected bitstream error into a failure.
const READ_STRICTLY: [&str; 7] = [
    "-nostdin",
    "-hide_banner",
    "-loglevel",
    "error",
    "-err_detect",
    "explode",
    "-nostats",
];
/// Hash algorithm for the sample and packet hashes, and for ffprobe's `extradata_hash`.
const HASH_ALGORITHM: &str = "sha256";

/// Runs a reading command (`what` names it for the reason) and hands its stdout to `sink` in chunks. Any
/// failure to read the file cleanly keeps the original: a nonzero exit, or any stderr text at
/// `-loglevel error` from a run that exited 0, since ffmpeg skips damaged input after printing about it
/// and the source's and the candidate's results could both leave out the same damaged part. Spawn and
/// cancel failures stay errors.
fn clean_run(
    what: &str,
    mut command: std::process::Command,
    kept: Kept,
    cancellation: &Cancellation,
    sink: impl FnMut(&[u8]),
) -> Result<()> {
    let (status, stderr) = child::run(&mut command, cancellation, sink)?;
    let problem = first_problem(&stderr, kept);
    if !status.success() || problem.is_some() {
        return keep(format!(
            "{what} didn't read the file cleanly: {}",
            problem.unwrap_or("it failed")
        ));
    }
    Ok(())
}

/// The first line ffmpeg printed that matters. The bundled 8.0.3 prints "[opus @ ...] Error parsing Opus packet
/// header." at the end of every MKV and WebM with Opus sound, even for a stream it was told to skip (9.0.2 doesn't).
/// That says nothing about the copy when the sound is being dropped.
fn first_problem(stderr: &str, kept: Kept) -> Option<&str> {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !(kept == Kept::NoAudio && line.starts_with("[opus @ ")))
}

/// `clean_run`'s stdout as text, for the short outputs (one hash line, ffprobe's JSON).
fn output_of(
    what: &str,
    command: std::process::Command,
    cancellation: &Cancellation,
) -> Result<String> {
    let mut stdout = Vec::new();
    clean_run(what, command, Kept::Everything, cancellation, |bytes| {
        stdout.extend_from_slice(bytes);
    })?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// A fingerprint of a long text stream computed as it arrives, so a framehash transcript (tens to
/// hundreds of MB for a long recording) is never held in memory. Two differently seeded 64-bit SipHashes
/// and the length; the stream is compared for equality with another run's, not defended against an
/// adversary.
#[derive(Default)]
pub(crate) struct Fingerprint {
    length: u64,
    first: std::hash::DefaultHasher,
    second: std::hash::DefaultHasher,
}

impl Fingerprint {
    pub(crate) fn new() -> Self {
        let mut fingerprint = Self::default();
        std::hash::Hasher::write(&mut fingerprint.second, b"second seed");
        fingerprint
    }
    pub(crate) fn add(&mut self, bytes: &[u8]) {
        self.length += bytes.len() as u64;
        std::hash::Hasher::write(&mut self.first, bytes);
        std::hash::Hasher::write(&mut self.second, bytes);
    }
    pub(crate) fn finish(&self) -> (u64, u64, u64) {
        use std::hash::Hasher;
        (self.length, self.first.finish(), self.second.finish())
    }
}

/// ffmpeg's `hash` muxer's SHA-256 over all of the file's audio decoded to 32-bit PCM. Widening to 32-bit
/// is exact for every accepted source (16 and 24-bit integer), and the muxer ignores timestamps.
fn audio_hash(path: &Path, cancellation: &Cancellation) -> Result<String> {
    let mut ffmpeg = command("ffmpeg")?;
    ffmpeg.args(READ_STRICTLY).arg("-i").arg(path).args([
        "-xerror",
        "-map",
        "0:a",
        "-c:a",
        "pcm_s32le",
        "-f",
        "hash",
        "-hash",
        HASH_ALGORITHM,
        "-",
    ]);
    output_of("ffmpeg's audio hash", ffmpeg, cancellation).map(|text| text.trim().to_owned())
}

/// ffmpeg's `framehash` for every stream copied as it is: header lines (time bases, codec) and one line per packet (stream, dts, pts, duration, size, hash). `-copyts` matters: without it ffmpeg
/// moves each input's first timestamp to zero, which hides a candidate shifted as a whole (measured with
/// `-output_ts_offset 1` on MKV and MP4: identical lines without it, 1000 and 12288 ticks later with it).
/// The `#extradata` header lines are left out, because `same_codec_configuration` compares those bytes.
fn packet_hashes(path: &Path, kept: Kept, cancellation: &Cancellation) -> Result<(u64, u64, u64)> {
    let mut ffmpeg = command("ffmpeg")?;
    ffmpeg
        .args(READ_STRICTLY)
        .args(["-copyts", "-i"])
        .arg(path)
        .arg("-xerror")
        .args(kept.maps())
        .args([
            "-c",
            "copy",
            "-f",
            "framehash",
            "-hash",
            HASH_ALGORITHM,
            "-",
        ]);
    let mut transcript = Fingerprint::new();
    let mut unfinished = Vec::new(); // The start of a line whose end is in the next chunk.
    clean_run(
        "ffmpeg's packet hash",
        ffmpeg,
        kept,
        cancellation,
        |bytes| {
            for piece in bytes.split_inclusive(|b| *b == b'\n') {
                unfinished.extend_from_slice(piece);
                if piece.ends_with(b"\n") {
                    if !unfinished.starts_with(b"#extradata") {
                        transcript.add(&unfinished);
                    }
                    unfinished.clear();
                }
            }
        },
    )?;
    transcript.add(&unfinished);
    Ok(transcript.finish())
}

/// Whether two streams' codec configuration (ffprobe's extradata) means the same. Equal hashes do; for HEVC two
/// fields that ffmpeg rewrites and that don't affect decoding may differ (`hevc_configuration`).
fn same_codec_configuration(
    (input, a): (&Path, &serde_json::Value),
    (temp, b): (&Path, &serde_json::Value),
    cancellation: &Cancellation,
) -> Result<bool> {
    if a.get("extradata_hash") == b.get("extradata_hash") {
        return Ok(true);
    }
    if a["codec_name"] != "hevc" || b["codec_name"] != "hevc" {
        return Ok(false);
    }
    let configuration = |path: &Path, stream: &serde_json::Value| -> Result<Option<Vec<u8>>> {
        Ok(hevc_configuration(extradata(path, stream, cancellation)?))
    };
    let source = configuration(input, a)?;
    Ok(source.is_some() && source == configuration(temp, b)?)
}

/// A stream's extradata bytes, read from ffprobe's hex dump.
fn extradata(
    path: &Path,
    stream: &serde_json::Value,
    cancellation: &Cancellation,
) -> Result<Vec<u8>> {
    /// A dump line is `00000010: 0000 0000 ... 0000  text`: the offset, 16 bytes as hex, then the same as text.
    const HEX_COLUMNS: std::ops::Range<usize> = 10..50;
    let mut ffprobe = command("ffprobe")?;
    ffprobe
        .args(["-v", "error", "-show_data", "-of", "json"])
        .args(["-show_entries", "stream=extradata", "-select_streams"])
        .arg(stream["index"].to_string())
        .arg(path);
    let json: serde_json::Value =
        serde_json::from_str(&output_of("ffprobe", ffprobe, cancellation)?)?;
    let dump = json["streams"][0]["extradata"].as_str().unwrap_or_default();
    let digits: Vec<u8> = dump
        .lines()
        .flat_map(|line| line.bytes().take(HEX_COLUMNS.end).skip(HEX_COLUMNS.start))
        .filter_map(|c| char::from(c).to_digit(16).map(|digit| digit as u8))
        .collect();
    let (bytes, _) = digits.as_chunks::<2>();
    Ok(bytes.iter().map(|[high, low]| high << 4 | low).collect())
}

/// An HEVC configuration record (`hvcC`, ISO/IEC 14496-15, 8.3.3.1) with the two fields cleared that ffmpeg
/// rewrites when it copies a stream: avgFrameRate, a hint where 0 means unspecified (NVENC recordings say 60), and
/// each parameter-set array's array_completeness bit (a Pixel 9 leaves it 0). The parameter sets themselves stay, so
/// a real change still shows. `None` when the bytes aren't such a record.
fn hevc_configuration(mut record: Vec<u8>) -> Option<Vec<u8>> {
    const VERSION: u8 = 1;
    const AVERAGE_FRAME_RATE: std::ops::Range<usize> = 19..21;
    const ARRAY_COUNT: usize = 22;
    const ARRAY_COMPLETENESS: u8 = 0x80;
    if *record.first()? != VERSION {
        return None;
    }
    let arrays = *record.get(ARRAY_COUNT)?;
    record[AVERAGE_FRAME_RATE].fill(0);
    let length_at = |record: &[u8], at: usize| {
        let bytes = record.get(at..at + 2)?;
        Some(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
    };
    // Each array: one byte of flags and type, a 16-bit unit count, then each unit's 16-bit length and bytes.
    let mut at = ARRAY_COUNT + 1;
    for _ in 0..arrays {
        *record.get_mut(at)? &= !ARRAY_COMPLETENESS;
        let units = length_at(&record, at + 1)?;
        at += 3;
        for _ in 0..units {
            at += 2 + length_at(&record, at)?;
        }
    }
    (at <= record.len()).then_some(record)
}

/// ffprobe's streams with `extradata_hash`, as raw JSON values.
fn codec_parameters(path: &Path, cancellation: &Cancellation) -> Result<Vec<serde_json::Value>> {
    let mut ffprobe = command("ffprobe")?;
    ffprobe
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_data_hash",
            HASH_ALGORITHM,
            "-of",
            "json",
        ])
        .arg(path);
    let text = output_of("ffprobe", ffprobe, cancellation)?;
    let mut json: serde_json::Value = serde_json::from_str(&text)?;
    Ok(match json["streams"].take() {
        serde_json::Value::Array(streams) => streams,
        _ => Vec::new(),
    })
}

fn expect_equal(what: &str, before: &str, after: &str) -> Result<()> {
    if before != after {
        return keep(format!("{what} differs after the move"));
    }
    Ok(())
}

/// Runs the ffmpeg copy/encode for `args` into `temp`.
fn make(
    plan: &Plan,
    probe: &Probe,
    args: &[String],
    kept: Kept,
    temp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancellation: &Cancellation,
) -> Result<()> {
    // The temporary file exists but is empty; ffmpeg's `-y` overwrites it.
    progress(Progress {
        fraction: probe.duration().map(|_| 0.0),
        seconds: 0.0,
        frame: None,
        speed: None,
    });
    let strict: Vec<String> = ["-xerror"]
        .into_iter()
        .map(String::from)
        .chain(args.iter().cloned())
        .collect();
    let (status, message) = run_ffmpeg(
        &[&plan.input],
        &strict,
        temp,
        probe.duration(),
        progress,
        cancellation,
    )?;
    if !status.success() {
        bail!("ffmpeg: {}", message.trim());
    }
    // A run that exited 0 but printed errors skipped something; the candidate can't be trusted.
    if let Some(problem) = first_problem(&message, kept) {
        return keep(format!(
            "ffmpeg reported a problem while writing the candidate: {problem}"
        ));
    }
    Ok(())
}

/// Audio streams of `probe` (a WAV or a FLAC has one).
fn audio_streams(probe: &Probe) -> impl Iterator<Item = &Stream> {
    probe.streams.iter().filter(|s| s.codec_type == "audio")
}

/// WAV to FLAC, or a FLAC recompressed at the strongest level: the audio is re-encoded losslessly, other
/// streams (cover art) are copied, and tags, dispositions, and chapters go through ffmpeg as in any
/// conversion (`validate`).
pub(crate) fn audio(
    plan: &Plan,
    temp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancellation: &Cancellation,
) -> Result<()> {
    let before = probe_cancellable(&plan.input, cancellation)?;
    if audio_streams(&before).count() != 1 {
        return keep("FLAC holds exactly one audio stream");
    }
    if let Some(stream) = before
        .streams
        .iter()
        .find(|s| s.codec_type != "audio" && !(fits(s, Format::Flac) && attached(s)))
    {
        return keep(format!(
            "FLAC has no place for the {} stream ({})",
            stream.codec_type, stream.codec_name
        ));
    }
    let mut args: Vec<String> = [
        "-map",
        "0",
        "-map_metadata",
        "0",
        "-map_chapters",
        "0",
        "-c",
        "copy",
    ]
    .map(String::from)
    .into();
    for (index, stream) in before.streams.iter().enumerate() {
        args.extend(disposition_args(index, stream));
        if stream.codec_type == "audio" {
            args.extend([
                format!("-c:{index}"),
                "flac".into(),
                format!("-compression_level:{index}"),
                FLAC_COMPRESSION_LEVEL.into(),
            ]);
        }
    }
    // Read cleanly before encoding, so a damaged original is kept rather than failing the encode.
    let source_hash = audio_hash(&plan.input, cancellation)?;
    make(
        plan,
        &before,
        &args,
        Kept::Everything,
        temp,
        progress,
        cancellation,
    )?;
    prove_audio(&plan.input, temp, &before, Some(source_hash), cancellation)
}

/// Checks the FLAC candidate at `temp` against the original at `input` (`before` is the original's probe):
/// ffmpeg's tags, dispositions, and chapters (`validate`), then the audio parameters and the sample hash.
///
/// `source_hash` is the original's sample hash if the caller already has it, else it is computed here.
fn prove_audio(
    input: &Path,
    temp: &Path,
    before: &Probe,
    source_hash: Option<String>,
    cancellation: &Cancellation,
) -> Result<()> {
    let after = probe_cancellable(temp, cancellation)?;
    validate(before, &after, Format::Flac).map_err(keep_because("the candidate lost something"))?;
    let (Some(original), Some(rebuilt)) =
        (audio_streams(before).next(), audio_streams(&after).next())
    else {
        return keep("the candidate has no audio stream");
    };
    if rebuilt.codec_name != "flac" {
        return keep("the candidate's audio isn't FLAC");
    }
    expect_equal(
        "the sample rate",
        &original.sample_rate,
        &rebuilt.sample_rate,
    )?;
    // A WAV without a channel mask reports "unknown" and FLAC reports the standard layout for the count;
    // the channel count and the order-sensitive sample hash cover that case.
    if !matches!(original.channel_layout.as_str(), "" | "unknown") {
        expect_equal(
            "the channel layout",
            &original.channel_layout,
            &rebuilt.channel_layout,
        )?;
    }
    expect_equal(
        "the channel count",
        &original.channels.to_string(),
        &rebuilt.channels.to_string(),
    )?;
    // Both time bases are 1/sample rate for WAV and FLAC, so the stream duration counts samples.
    if let (Some(a), Some(b)) = (original.duration_ts, rebuilt.duration_ts)
        && original.time_base == rebuilt.time_base
    {
        expect_equal("the sample count", &a.to_string(), &b.to_string())?;
    }
    cancellation.check()?;
    let hash = match source_hash {
        Some(hash) => hash,
        None => audio_hash(input, cancellation)?,
    };
    cancellation.check()?;
    expect_equal("the sample hash", &hash, &audio_hash(temp, cancellation)?)
}

/// Which of the source's streams a remux carries over.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Everything,
    /// "Remove audio": video, subtitles, and attachments. Data tracks (a phone's motion and depth info) stay behind
    /// too: ffmpeg can't copy most of them, and the original keeps them. It writes a camera's timecode track again
    /// from the timecode tag.
    NoAudio,
}

impl Kept {
    /// `-map` options that pick these streams, in the same order from the source and from the copy.
    fn maps(self) -> &'static [&'static str] {
        match self {
            Self::Everything => &["-map", "0"],
            Self::NoAudio => &["-map", "0:v", "-map", "0:s?", "-map", "0:t?"],
        }
    }
    fn has(self, codec_type: &str) -> bool {
        self == Self::Everything || matches!(codec_type, "video" | "subtitle" | "attachment")
    }
    /// `probe` with only these streams. Without its audio a file may rightly be shorter, so its duration no
    /// longer says anything; the packet hashes cover every frame's time.
    fn of(self, probe: &Probe) -> Probe {
        let mut kept = probe.clone();
        if self == Self::NoAudio {
            kept.streams.retain(|s| self.has(&s.codec_type));
            kept.format.duration = None;
        }
        kept
    }
}

/// "Remove audio": the file's own container with every audio track gone and the rest copied, proved like
/// `remux`. `Ok(false)` means there was no audio, and nothing was written.
pub(crate) fn without_audio(
    plan: &Plan,
    temp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancellation: &Cancellation,
) -> Result<bool> {
    let before = probe_cancellable(&plan.input, cancellation)?;
    if audio_streams(&before).next().is_none() {
        return Ok(false);
    }
    let kept = Kept::NoAudio.of(&before);
    if !kept
        .streams
        .iter()
        .any(|s| s.codec_type == "video" && !attached(s))
    {
        bail!(super::NO_VIDEO_TRACK);
    }
    if let Some(s) = kept.streams.iter().find(|s| !fits(s, plan.target)) {
        bail!(
            "cannot preserve stream {} ({} / {}) in {}; original left intact",
            s.index,
            s.codec_type,
            s.codec_name,
            plan.target.extension()
        );
    }
    let args = without_audio_args(&kept, plan.target);
    make(
        plan,
        &before,
        &args,
        Kept::NoAudio,
        temp,
        progress,
        cancellation,
    )?;
    prove_remux(
        &plan.input,
        temp,
        &before,
        None,
        Kept::NoAudio,
        plan.target,
        cancellation,
    )?;
    Ok(true)
}

fn without_audio_args(kept: &Probe, target: Format) -> Vec<String> {
    // Without `-copyts` ffmpeg moves the file's first timestamp to zero, and that is often the audio's (AAC and
    // Opus start a little before the picture), so the picture would shift.
    let mut args: Vec<String> = ["-copyts", "-map_metadata", "0", "-map_chapters", "0"]
        .map(Into::into)
        .to_vec();
    for (output_index, stream) in kept.streams.iter().enumerate() {
        args.extend(["-map".into(), format!("0:{}", stream.index)]);
        args.extend(disposition_args(output_index, stream));
    }
    args.extend(["-c".into(), "copy".into()]);
    if matches!(target, Format::Mp4 | Format::Mov) {
        // `-write_btrt 0`: ffmpeg otherwise adds a bitrate box inside an MP4 subtitle's format description, which
        // changes it (measured, 8.0).
        args.extend(
            [
                "-movflags",
                "+faststart+use_metadata_tags",
                "-write_btrt",
                "0",
            ]
            .map(Into::into),
        );
    }
    args
}

/// A same-container remux: every stream copied. ffmpeg's hashes ignore timestamps, so the proof compares
/// `framehash`'s per-packet lines (timestamps and packet bytes) and ffprobe's codec parameters and
/// configuration, on top of `validate`'s stream, chapter, duration, and tag checks.
pub(crate) fn remux(
    plan: &Plan,
    temp: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancellation: &Cancellation,
) -> Result<()> {
    let before = probe_cancellable(&plan.input, cancellation)?;
    let format = plan.target;
    if !super::can_remux(&before, format, Preset::Normal) {
        return keep("a stream can't be copied into the same container");
    }
    let args = super::encoding_args(&before, format, Preset::Normal, None)?;
    // Read cleanly before writing, so a damaged original is kept rather than failing the remux.
    let source_packets = packet_hashes(&plan.input, Kept::Everything, cancellation)?;
    make(
        plan,
        &before,
        &args,
        Kept::Everything,
        temp,
        progress,
        cancellation,
    )?;
    prove_remux(
        &plan.input,
        temp,
        &before,
        Some(source_packets),
        Kept::Everything,
        format,
        cancellation,
    )
}

/// Checks the remuxed candidate at `temp` against the original at `input` (`before` is the original's probe;
/// `source_packets` is its packet fingerprint if the caller already has it, and `kept` the streams the candidate
/// should hold).
fn prove_remux(
    input: &Path,
    temp: &Path,
    before: &Probe,
    source_packets: Option<(u64, u64, u64)>,
    kept: Kept,
    format: Format,
    cancellation: &Cancellation,
) -> Result<()> {
    let after = probe_cancellable(temp, cancellation)?;
    if kept == Kept::NoAudio && audio_streams(&after).next().is_some() {
        return keep("the candidate still has audio");
    }
    let (before, after) = (&kept.of(before), kept.of(&after));
    validate(before, &after, format).map_err(keep_because("the candidate lost something"))?;
    for (index, (a, b)) in before.streams.iter().zip(&after.streams).enumerate() {
        if a.codec_name != b.codec_name {
            return keep(format!("stream {index}'s codec changed"));
        }
    }
    cancellation.check()?;
    let source_lines = match source_packets {
        Some(lines) => lines,
        None => packet_hashes(input, kept, cancellation)?,
    };
    let candidate_lines = packet_hashes(temp, kept, cancellation)?;
    if source_lines != candidate_lines {
        return keep("the packets differ after the remux (timestamps or packet bytes)");
    }
    cancellation.check()?;
    let (source, rebuilt) = (
        codec_parameters(input, cancellation)?,
        codec_parameters(temp, cancellation)?,
    );
    let of_kept = |s: &&serde_json::Value| s["codec_type"].as_str().is_some_and(|t| kept.has(t));
    let pairs = source
        .iter()
        .filter(of_kept)
        .zip(rebuilt.iter().filter(of_kept));
    for (index, (a, b)) in pairs.enumerate() {
        for key in CODEC_PARAMETER_KEYS {
            if a.get(key) != b.get(key) {
                return keep(format!("stream {index}'s {key} differs after the remux"));
            }
        }
        if !same_codec_configuration((input, a), (temp, b), cancellation)? {
            return keep(format!(
                "stream {index}'s codec configuration differs after the remux"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lossless::Keep;
    use std::process::Command;

    /// Makes a fixture with a full ffmpeg: `FLIP_FIXTURE_FFMPEG` when set (the bundled build has no
    /// lavfi sources or x264 encoder, so the proofs under test run on it while fixtures come from a
    /// full build), else the one `media::tool` finds. A fixture that can't be made fails loudly.
    fn ffmpeg(args: &[&str]) {
        let fixture_tool = std::env::var_os("FLIP_FIXTURE_FFMPEG")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| crate::media::tool("ffmpeg").expect("ffmpeg is required"));
        let made = Command::new(fixture_tool)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            made.status.success(),
            "{}",
            String::from_utf8_lossy(&made.stderr)
        );
    }
    fn reason(error: anyhow::Error) -> String {
        error
            .downcast::<Keep>()
            .expect("a reason to keep the original, not a failure")
            .0
    }
    const CLIP: [&str; 6] = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=12:duration=1",
        "-c:v",
        "libx264",
    ];

    #[test]
    fn an_identical_copy_passes_the_remux_proof_and_shifted_timestamps_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let source = path("clip.mkv");
        ffmpeg(
            &[
                CLIP.as_slice(),
                &["-preset", "ultrafast", source.to_str().unwrap()],
            ]
            .concat(),
        );
        let before = probe_cancellable(&source, &Cancellation::default()).unwrap();
        let cancellation = Cancellation::default();
        let same = path("same.mkv");
        ffmpeg(&[
            "-i",
            source.to_str().unwrap(),
            "-map",
            "0",
            "-c",
            "copy",
            same.to_str().unwrap(),
        ]);
        prove_remux(
            &source,
            &same,
            &before,
            None,
            Kept::Everything,
            Format::Mkv,
            &cancellation,
        )
        .unwrap();
        // `-output_ts_offset 1` moves every packet one second later; the stream hashes ignore timestamps.
        let shifted = path("shifted.mkv");
        ffmpeg(&[
            "-i",
            source.to_str().unwrap(),
            "-map",
            "0",
            "-c",
            "copy",
            "-output_ts_offset",
            "1",
            shifted.to_str().unwrap(),
        ]);
        let message = reason(
            prove_remux(
                &source,
                &shifted,
                &before,
                None,
                Kept::Everything,
                Format::Mkv,
                &cancellation,
            )
            .unwrap_err(),
        );
        assert!(message.contains("packets differ"), "{message}");
    }

    #[test]
    fn a_plain_remux_of_each_container_passes_the_proof() {
        // The design left open whether framehash lines survive a `-c copy` remux in each container
        // (edit lists and WebM's millisecond timestamps were the suspected exceptions).
        let cases: [(&str, Format, &[&str]); 4] = [
            ("mp4", Format::Mp4, &["-c:v", "libx264", "-c:a", "aac"]),
            ("mov", Format::Mov, &["-c:v", "libx264", "-c:a", "aac"]),
            // AAC's negative priming timestamp makes the bundled ffmpeg (8.0.3) shift every MKV
            // timestamp by 23 ms on a `-c copy` remux, where 9.0.2 does not. The proof rightly
            // rejects that shift (the file stays as it was), so this case uses audio with no priming.
            (
                "mkv",
                Format::Mkv,
                &["-c:v", "libx264", "-c:a", "pcm_s16le"],
            ),
            (
                "webm",
                Format::Webm,
                // No audio for the same reason: Opus and Vorbis both carry priming that shifts the timestamps.
                &["-c:v", "libvpx-vp9", "-an"],
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (extension, format, codecs) in cases {
            let source = dir.path().join(format!("clip.{extension}"));
            let copy = dir.path().join(format!("copy.{extension}"));
            ffmpeg(
                &[
                    &[
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc2=size=128x72:rate=24:duration=2",
                    ][..],
                    &[
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=frequency=440:duration=2",
                        "-shortest",
                    ],
                    codecs,
                    &[source.to_str().unwrap()],
                ]
                .concat(),
            );
            let cancellation = Cancellation::default();
            let before = probe_cancellable(&source, &cancellation).unwrap();
            let args = crate::media::encoding_args(&before, format, Preset::Normal, None).unwrap();
            let (status, message) = run_ffmpeg(
                &[&source],
                &args,
                &copy,
                before.duration(),
                &|_| {},
                &cancellation,
            )
            .unwrap();
            assert!(status.success(), "{message}");
            if let Err(error) = prove_remux(
                &source,
                &copy,
                &before,
                None,
                Kept::Everything,
                format,
                &cancellation,
            ) {
                panic!("{extension}: {error:#}");
            }
        }
    }

    #[test]
    fn changed_codec_configuration_fails_the_remux_proof() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let source = path("clip.mkv");
        ffmpeg(
            &[
                CLIP.as_slice(),
                &["-preset", "ultrafast", source.to_str().unwrap()],
            ]
            .concat(),
        );
        let before = probe_cancellable(&source, &Cancellation::default()).unwrap();
        // Same packets, a different level in the H.264 configuration record (the extradata).
        let relabeled = path("relabeled.mkv");
        ffmpeg(&[
            "-i",
            source.to_str().unwrap(),
            "-map",
            "0",
            "-c",
            "copy",
            "-bsf:v",
            "h264_metadata=level=5.1",
            relabeled.to_str().unwrap(),
        ]);
        let message = reason(
            prove_remux(
                &source,
                &relabeled,
                &before,
                None,
                Kept::Everything,
                Format::Mkv,
                &Cancellation::default(),
            )
            .unwrap_err(),
        );
        assert!(message.contains("differ"), "{message}");
    }

    #[test]
    fn a_false_opus_error_is_ignored_only_when_the_sound_is_dropped() {
        let opus = "[opus @ 000001a7] Error parsing Opus packet header.\n";
        assert_eq!(first_problem(opus, Kept::NoAudio), None);
        assert_eq!(first_problem(opus, Kept::Everything), Some(opus.trim()));
        let both = format!("{opus}[h264 @ 000001a7] no frame!\n");
        let picture = Some("[h264 @ 000001a7] no frame!");
        assert_eq!(first_problem(&both, Kept::NoAudio), picture);
        assert_eq!(first_problem("", Kept::NoAudio), None);
    }

    #[test]
    fn one_changed_sample_fails_the_audio_proof() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let wav = path("tone.wav");
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:a",
            "pcm_s16le",
            wav.to_str().unwrap(),
        ]);
        let before = probe_cancellable(&wav, &Cancellation::default()).unwrap();
        let cancellation = Cancellation::default();
        let good = path("good.flac");
        ffmpeg(&[
            "-i",
            wav.to_str().unwrap(),
            "-c:a",
            "flac",
            good.to_str().unwrap(),
        ]);
        prove_audio(&wav, &good, &before, None, &cancellation).unwrap();
        // Flip one bit of one sample (past the 44-byte header), then encode that.
        let mut bytes = std::fs::read(&wav).unwrap();
        bytes[2_000] ^= 1;
        let damaged = path("damaged.wav");
        std::fs::write(&damaged, bytes).unwrap();
        let bad = path("bad.flac");
        ffmpeg(&[
            "-i",
            damaged.to_str().unwrap(),
            "-c:a",
            "flac",
            bad.to_str().unwrap(),
        ]);
        let message = reason(prove_audio(&wav, &bad, &before, None, &cancellation).unwrap_err());
        assert!(message.contains("sample hash"), "{message}");
    }

    #[test]
    fn the_phase_1_muxers_and_encoder_are_present() {
        let list = |flag: &str| {
            let out = Command::new(super::super::tool("ffmpeg").unwrap())
                .args(["-hide_banner", flag])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        assert!(list("-muxers").contains("framehash"));
        assert!(
            list("-muxers")
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some("hash"))
        );
        assert!(list("-encoders").contains("pcm_s32le"));
    }
}
