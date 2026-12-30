//! Real cuts on clips generated at test time with ffmpeg (skipped with a printed reason when it isn't found).

mod common;

use common::{FRAME, TempDir, Tools, psnr, tools_or_skip};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use trim::plan::{Piece, pieces};
use trim::{Cutter, Keep, smart_cut};
use trim_win::{Error, FfmpegCutter, trim_file, trim_file_in};

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
const UNHURRIED: Duration = Duration::from_secs(60);

/// A decoded first frame this close (dB) to the source's frame at the cut counts as the same frame. Lossy
/// re-encoding of a test pattern lands well above it; the neighbouring frame lands far below (checked too).
const SAME_FRAME_DB: f64 = 35.0;

/// Records which Cutter calls a smart cut made, delegating to the real cutter.
struct Counting<'a> {
    inner: &'a FfmpegCutter<'a>,
    calls: RefCell<Vec<&'static str>>,
}

impl Cutter for Counting<'_> {
    type Error = Error;
    fn keyframes(&self, input: &Path) -> Result<Vec<f64>, Error> {
        self.inner.keyframes(input)
    }
    fn copy(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Error> {
        self.calls.borrow_mut().push("copy");
        self.inner.copy(input, range, output)
    }
    fn encode(&self, input: &Path, range: Keep, output: &Path) -> Result<(), Error> {
        self.calls.borrow_mut().push("encode");
        self.inner.encode(input, range, output)
    }
    fn join(&self, input: &Path, keep: Keep, pieces: &[&Path], output: &Path) -> Result<(), Error> {
        self.calls.borrow_mut().push("join");
        self.inner.join(input, keep, pieces, output)
    }
}

fn cutter<'a>(tools: &Tools, cancel: &'a AtomicBool) -> FfmpegCutter<'a> {
    FfmpegCutter::new(&tools.ffmpeg, &tools.ffprobe, cancel)
}

/// Trims `input` with `trim_file`, then checks the duration (within one frame) and the first frame against the
/// source's frame at the cut.
fn assert_cut_video(tools: &Tools, input: &Path, keep: Keep, dir: &TempDir) {
    let output = dir.join("out.mp4");
    let cancel = AtomicBool::new(false);
    trim_file(
        input,
        keep,
        &output,
        Some((&tools.ffmpeg, &tools.ffprobe)),
        &cancel,
    )
    .unwrap();
    let expected = keep.end - keep.start;
    let got = tools.duration(&output);
    assert!(
        (got - expected).abs() <= FRAME,
        "duration {got}, expected {expected} within {FRAME}: {}",
        tools.stream_summary(&output)
    );
    let first = tools.gray_frame(&output, 0.0);
    let same = psnr(&first, &tools.gray_frame(input, keep.start));
    let before = psnr(&first, &tools.gray_frame(input, keep.start - FRAME));
    let after = psnr(&first, &tools.gray_frame(input, keep.start + FRAME));
    eprintln!("first frame PSNR: cut {same:.1} dB, previous {before:.1} dB, next {after:.1} dB");
    assert!(
        same > SAME_FRAME_DB,
        "first frame differs from the source at the cut ({same} dB)"
    );
    assert!(
        same > before && same > after,
        "a neighbouring frame matches better ({before}, {after})"
    );
}

#[test]
fn h264_cut_between_keyframes_encodes_two_short_ends_and_copies_the_middle() {
    let Some(tools) = tools_or_skip("h264 smart cut") else {
        return;
    };
    let dir = TempDir::new("h264");
    let source = dir.join("src.mp4");
    // A keyframe every 2 s: g = 60 frames at 30 fps.
    assert!(tools.make_video(
        &source,
        10,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    let keep = Keep {
        start: 1.5,
        end: 7.3,
    };

    let cancel = AtomicBool::new(false);
    let real = cutter(&tools, &cancel);
    let keyframes = real.keyframes(&source).unwrap();
    assert_eq!(keyframes.len(), 5, "keyframes {keyframes:?}");
    let plan = pieces(&keyframes, keep);
    match plan.as_slice() {
        [
            Piece::Encode(head),
            Piece::Copy(middle),
            Piece::Encode(tail),
        ] => {
            assert!(
                head.end - head.start < 2.0 && tail.end - tail.start < 2.0,
                "ends are one GOP at most"
            );
            assert!((middle.start - 2.0).abs() < 0.01 && (middle.end - 6.0).abs() < 0.01);
        }
        other => panic!("unexpected plan {other:?}"),
    }
    let counting = Counting {
        inner: &real,
        calls: RefCell::new(Vec::new()),
    };
    smart_cut(&counting, &source, keep, &dir.0, &dir.join("counted.mp4")).unwrap();
    assert_eq!(
        *counting.calls.borrow(),
        ["encode", "copy", "encode", "join"]
    );

    assert_cut_video(&tools, &source, keep, &dir);
}

#[test]
fn a_rotated_phone_clip_keeps_its_rotation_and_every_piece_matches() {
    let Some(tools) = tools_or_skip("rotated smart cut") else {
        return;
    };
    let dir = TempDir::new("rotated");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(
        &plain,
        8,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    // A phone held upright stores landscape pixels and a 90-degree display matrix; `-display_rotation` before the
    // input sets one on a stream copy.
    let source = dir.join("src.mp4");
    tools.run(&[
        "-display_rotation",
        "90",
        "-i",
        &plain.to_string_lossy(),
        "-c",
        "copy",
        &source.to_string_lossy(),
    ]);
    let rotated = tools.geometry(&source);
    assert_eq!(rotated, (640, 360, 90), "the test clip isn't rotated");
    // Between keyframes, so an encoded head, a copied middle, and an encoded tail.
    let keep = Keep {
        start: 1.5,
        end: 5.3,
    };
    assert_cut_video(&tools, &source, keep, &dir);
    let output = dir.join("out.mp4");
    assert_eq!(
        tools.geometry(&output),
        rotated,
        "the cut lost the rotation or the stored size"
    );
    // A frame in the copied middle and one in the encoded tail, each against the source at the same instant.
    for at in [2.5, 4.9] {
        let same = psnr(
            &tools.gray_frame(&output, at - keep.start),
            &tools.gray_frame(&source, at),
        );
        assert!(
            same > SAME_FRAME_DB,
            "the frame at {at} s differs ({same} dB)"
        );
    }
}

#[test]
fn a_cut_on_keyframes_is_one_copy_and_no_encode() {
    let Some(tools) = tools_or_skip("keyframe cut") else {
        return;
    };
    let dir = TempDir::new("keyframes");
    let source = dir.join("src.mp4");
    assert!(tools.make_video(
        &source,
        10,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    let keep = Keep {
        start: 2.0,
        end: 6.0,
    };
    let cancel = AtomicBool::new(false);
    let real = cutter(&tools, &cancel);
    let counting = Counting {
        inner: &real,
        calls: RefCell::new(Vec::new()),
    };
    let output = dir.join("out.mp4");
    smart_cut(&counting, &source, keep, &dir.0, &output).unwrap();
    assert_eq!(*counting.calls.borrow(), ["copy"]);
    let got = tools.duration(&output);
    assert!((got - 4.0).abs() <= FRAME, "duration {got}");
}

fn other_codec(name: &str, video_args: &[&str]) {
    let Some(tools) = tools_or_skip(name) else {
        return;
    };
    let dir = TempDir::new(name);
    let source = dir.join("src.mp4");
    if !tools.make_video(&source, 10, "640x360", 60, video_args) {
        eprintln!("SKIPPED {name}: this ffmpeg lacks the encoder");
        return;
    }
    assert_cut_video(
        &tools,
        &source,
        Keep {
            start: 1.5,
            end: 7.3,
        },
        &dir,
    );
}

#[test]
fn hevc_cut_matches_duration_and_first_frame() {
    other_codec(
        "hevc",
        &[
            "-c:v",
            "libx265",
            "-tag:v",
            "hvc1",
            "-x265-params",
            "scenecut=0:log-level=error",
        ],
    );
}

#[test]
fn av1_cut_matches_duration_and_first_frame() {
    other_codec("av1", &["-c:v", "libsvtav1", "-svtav1-params", "scd=0"]);
}

/// The folder of an ffmpeg build without the source's software encoder: Flip's pinned minimal build
/// (`tools/ffmpeg/build.sh`: no libx265, no software AV1 encoder). The test is skipped when this isn't set.
const MINIMAL_FFMPEG_DIR: &str = "TRIM_WIN_MINIMAL_FFMPEG_DIR";

fn minimal_ffmpeg_or_skip(test: &str) -> Option<(PathBuf, PathBuf)> {
    let Some(dir) = std::env::var_os(MINIMAL_FFMPEG_DIR) else {
        eprintln!("SKIPPED {test}: {MINIMAL_FFMPEG_DIR} names no minimal ffmpeg folder");
        return None;
    };
    let dir = PathBuf::from(dir);
    Some((dir.join("ffmpeg.exe"), dir.join("ffprobe.exe")))
}

/// The formats the installed ffmpeg itself must cut and join. A missing demuxer, muxer, or encoder in the minimal
/// build fails here and nowhere else, since every other test uses the full ffmpeg.
#[test]
fn the_minimal_ffmpeg_cuts_and_joins_every_format_trim_offers() {
    let name = "minimal-join";
    let (Some(maker), Some(minimal)) = (tools_or_skip(name), minimal_ffmpeg_or_skip(name)) else {
        return;
    };
    let dir = TempDir::new(name);
    let video = dir.join("video.mp4");
    let args = ["-c:v", "libx264", "-sc_threshold", "0"];
    assert!(maker.make_video(&video, 10, "640x360", 60, &args));
    let mut sources = vec![video];
    for (extension, codec) in [("mp3", "libmp3lame"), ("m4a", "aac"), ("opus", "libopus")] {
        let source = dir.join(&format!("audio.{extension}"));
        maker.make_audio(&source, 10, codec);
        sources.push(source);
    }
    for source in sources {
        let extension = source.extension().unwrap().to_string_lossy().into_owned();
        let output = dir.join(&format!("out.{extension}"));
        let (start, end) = (1.5, 7.3);
        let tools = Some((minimal.0.as_path(), minimal.1.as_path()));
        trim_file(
            &source,
            Keep { start, end },
            &output,
            tools,
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|error| panic!("{extension}: {error}: {}", error.detail()));
        let got = maker.duration(&output);
        assert!(
            (got - (end - start)).abs() <= 2.0 * FRAME,
            "{extension}: kept {got} s"
        );
    }
}

/// HEVC and AV1 through a minimal ffmpeg: the smart cut can't match the source, so `trim_file` encodes the whole
/// range through Windows instead of failing. The full ffmpeg makes the clips; the minimal one is the cutter's.
#[test]
fn a_codec_the_minimal_ffmpeg_cannot_encode_still_trims() {
    let name = "minimal-ffmpeg";
    let Some(maker) = tools_or_skip(name) else {
        return;
    };
    let Some(minimal) = minimal_ffmpeg_or_skip(name) else {
        return;
    };
    let temp = TempDir::new(name);
    let cases: [(&str, &[&str]); 2] = [
        (
            "hevc",
            &[
                "-c:v",
                "libx265",
                "-tag:v",
                "hvc1",
                "-x265-params",
                "log-level=error",
            ],
        ),
        ("av1", &["-c:v", "libsvtav1"]),
    ];
    for (codec, args) in cases {
        let source = temp.join(&format!("{codec}.mp4"));
        if !maker.make_video(&source, 6, "640x360", 60, args) {
            eprintln!("SKIPPED {name} {codec}: the full ffmpeg lacks the encoder");
            continue;
        }
        let output = temp.join(&format!("{codec}-out.mp4"));
        let keep = Keep {
            start: 1.0,
            end: 4.0,
        };
        let cancel = AtomicBool::new(false);
        match trim_file(
            &source,
            keep,
            &output,
            Some((&minimal.0, &minimal.1)),
            &cancel,
        ) {
            Ok(()) => {}
            // MediaComposition can't run on every machine (no codec, no session); that skips, as its own test does.
            Err(Error::Compose(why)) => {
                eprintln!("SKIPPED {name} {codec}: MediaComposition failed: {why}");
                continue;
            }
            Err(error) => panic!("{codec}: {error}: {}", error.detail()),
        }
        let got = maker.duration(&output);
        assert!(
            (got - 3.0).abs() <= 2.0 * FRAME,
            "{codec}: kept {got} s of 3 s"
        );
    }
}

/// Trims a clip that another program already cut without re-encoding, and checks the length, the first frame, and a
/// frame past the middle against the source.
fn assert_recut(tools: &Tools, input: &Path, keep: Keep, dir: &TempDir) {
    assert_cut_video(tools, input, keep, dir);
    let at = keep.start + (keep.end - keep.start) * 0.7;
    let same = psnr(
        &tools.gray_frame(&dir.join("out.mp4"), at - keep.start),
        &tools.gray_frame(input, at),
    );
    assert!(
        same > SAME_FRAME_DB,
        "{keep:?}: the frame at {at} s differs ({same} dB)"
    );
}

#[test]
fn a_clip_already_cut_without_re_encoding_keeps_every_second() {
    let Some(tools) = tools_or_skip("recut") else {
        return;
    };
    let dir = TempDir::new("recut");
    let whole = dir.join("whole.mp4");
    // libx264's default B-frames, and a keyframe every 2 s.
    assert!(tools.make_video(
        &whole,
        20,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    // Cut between keyframes, so an edit list hides the frames from the keyframe before 3.3 s.
    let source = dir.join("src.mp4");
    let (whole, cut) = (whole.to_string_lossy(), source.to_string_lossy());
    tools.run(&["-ss", "3.3", "-to", "17", "-i", &whole, "-c", "copy", &cut]);
    // The source's keyframes are at 0.7, 2.7, 4.7, ...: a copy alone, a copied middle, and starts before the first.
    for (start, end) in [(0.7, 4.7), (1.5, 6.5), (0.2, 12.0), (3.0, 8.0)] {
        assert_recut(&tools, &source, Keep { start, end }, &dir);
    }
}

#[test]
fn a_clip_whose_timestamps_start_late_is_cut_where_the_player_shows() {
    let Some(tools) = tools_or_skip("late start") else {
        return;
    };
    let dir = TempDir::new("late-start");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(
        &plain,
        12,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    let source = dir.join("src.mp4");
    let (plain, late) = (plain.to_string_lossy(), source.to_string_lossy());
    tools.run(&["-itsoffset", "1", "-i", &plain, "-c", "copy", &late]);
    // The AAC encoder's priming, 1024 samples at the test clip's 44.1 kHz, plays before the first video frame, so the
    // player shows frame n at PRIMING + n / 30.
    const PRIMING: f64 = 1024.0 / 44100.0;
    for (start, end) in [(1.5, 7.3), (2.0, 6.0)] {
        let keep = Keep {
            start: PRIMING + start,
            end: PRIMING + end,
        };
        assert_recut(&tools, &source, keep, &dir);
    }
}

/// Audio-only cut: duration within 30 ms.
const AUDIO_TOLERANCE: f64 = 0.030;

fn audio_cut(codec: &str, extension: &str) {
    let name = format!("audio-{extension}");
    let Some(tools) = tools_or_skip(&name) else {
        return;
    };
    let dir = TempDir::new(&name);
    let source = dir.join(&format!("src.{extension}"));
    tools.make_audio(&source, 10, codec);
    let output = dir.join(&format!("out.{extension}"));
    let cancel = AtomicBool::new(false);
    trim_file(
        &source,
        Keep {
            start: 1.3,
            end: 6.1,
        },
        &output,
        Some((&tools.ffmpeg, &tools.ffprobe)),
        &cancel,
    )
    .unwrap();
    let got = tools.duration(&output);
    assert!(
        (got - 4.8).abs() <= AUDIO_TOLERANCE,
        "duration {got}, expected 4.8: {}",
        tools.stream_summary(&output)
    );
}

#[test]
fn mp3_cut_duration_within_30_ms() {
    audio_cut("libmp3lame", "mp3");
}

#[test]
fn m4a_cut_duration_within_30_ms() {
    audio_cut("aac", "m4a");
}

#[test]
fn canceling_a_long_encode_returns_fast_and_leaves_nothing() {
    let Some(tools) = tools_or_skip("cancel") else {
        return;
    };
    let dir = TempDir::new("cancel");
    // A 1080p clip with one keyframe at 0, so any cut inside it is one whole-range encode that takes seconds.
    let source = dir.join("long.mp4");
    assert!(tools.make_video(
        &source,
        40,
        "1920x1080",
        100_000,
        &["-c:v", "libx264", "-preset", "ultrafast"]
    ));
    let scratch_root = dir.join("scratch-root");
    std::fs::create_dir_all(&scratch_root).unwrap();
    let output = dir.join("out.mp4");
    let cancel = AtomicBool::new(false);
    let (ffmpeg, ffprobe) = (tools.ffmpeg.clone(), tools.ffprobe.clone());

    let elapsed = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            trim_file_in(
                &source,
                Keep {
                    start: 0.5,
                    end: 39.0,
                },
                &output,
                Some((&ffmpeg, &ffprobe)),
                &cancel,
                &scratch_root,
            )
        });
        // Long enough for ffmpeg to be encoding, far shorter than the encode takes.
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            !worker.is_finished(),
            "the encode finished before it could be canceled"
        );
        let asked = Instant::now();
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let result = worker.join().unwrap();
        assert!(matches!(result, Err(Error::Canceled)), "got {result:?}");
        asked.elapsed()
    });
    // `Canceled` above already tells the cancel from the encode finishing; this only ends a hang.
    assert!(elapsed < UNHURRIED, "took {elapsed:?} to stop");
    assert!(!output.exists(), "a partial output was left");
    assert_eq!(
        std::fs::read_dir(scratch_root.join("windowsill-trim"))
            .unwrap()
            .count(),
        0,
        "scratch folder left behind"
    );
    assert_eq!(
        ffmpeg_children_using(&dir.0),
        0,
        "an ffmpeg child is still running"
    );
}

/// How many ffmpeg processes have `marker` in their command line (the test's own temp folder identifies its
/// children).
fn ffmpeg_children_using(marker: &Path) -> usize {
    let script = format!(
        "@(Get-CimInstance Win32_Process -Filter \"Name='ffmpeg.exe'\" | Where-Object {{ $_.CommandLine -like '*{}*' }}).Count",
        marker.display()
    );
    let out = std::process::Command::new("pwsh")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// ffprobe's view of what a trim must carry: each stream's type, codec, and language, the chapter times, and the
/// title tag.
fn inventory(tools: &Tools, path: &Path) -> String {
    let out = std::process::Command::new(&tools.ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name:stream_tags=language:stream_disposition=attached_pic:chapter=start_time:format_tags=title",
            "-of",
            "compact",
        ])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

/// Chapters at 0 and 4 s, and a title, as ffmpeg's metadata file format.
const CHAPTERS: &str = ";FFMETADATA1\ntitle=Trip\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=4000\ntitle=One\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=10000\ntitle=Two\n";

#[test]
fn every_audio_track_chapters_and_tags_survive_a_cut() {
    let Some(tools) = tools_or_skip("all streams") else {
        return;
    };
    let dir = TempDir::new("streams");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(
        &plain,
        10,
        "640x360",
        60,
        &["-c:v", "libx264", "-sc_threshold", "0"]
    ));
    let chapters = dir.join("chapters.txt");
    std::fs::write(&chapters, CHAPTERS).unwrap();
    // A second audio track in French: commentary, a dub.
    let source = dir.join("src.mp4");
    tools.run(&[
        "-i",
        &plain.to_string_lossy(),
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=660:duration=10",
        "-i",
        &chapters.to_string_lossy(),
        "-map",
        "0:v",
        "-map",
        "0:a",
        "-map",
        "1:a",
        "-map_metadata",
        "2",
        "-map_chapters",
        "2",
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-metadata:s:a:1",
        "language=fra",
        &source.to_string_lossy(),
    ]);
    let keep = Keep {
        start: 1.5,
        end: 7.3,
    };
    assert_cut_video(&tools, &source, keep, &dir);
    let got = inventory(&tools, &dir.join("out.mp4"));
    assert_eq!(got.matches("codec_type=audio").count(), 2, "{got}");
    assert!(
        got.contains("language=fra"),
        "the second track's language: {got}"
    );
    // The chapter at 4 s lands 1.5 s earlier.
    assert!(got.contains("chapter|start_time=2.500000"), "{got}");
    assert!(got.contains("title=Trip"), "{got}");
}

#[test]
fn a_clip_with_subtitles_is_refused_not_stripped() {
    let Some(tools) = tools_or_skip("subtitles") else {
        return;
    };
    let dir = TempDir::new("subtitles");
    let plain = dir.join("plain.mp4");
    assert!(tools.make_video(&plain, 6, "320x180", 60, &["-c:v", "libx264"]));
    let srt = dir.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:03,000\nhello\n").unwrap();
    let source = dir.join("src.mp4");
    tools.run(&[
        "-i",
        &plain.to_string_lossy(),
        "-i",
        &srt.to_string_lossy(),
        "-map",
        "0",
        "-map",
        "1",
        "-c",
        "copy",
        "-c:s",
        "mov_text",
        &source.to_string_lossy(),
    ]);
    let output = dir.join("out.mp4");
    let result = trim_file(
        &source,
        Keep {
            start: 1.0,
            end: 4.0,
        },
        &output,
        Some((&tools.ffmpeg, &tools.ffprobe)),
        &AtomicBool::new(false),
    );
    match result {
        Err(Error::Unkept(why)) => assert!(why.contains("subtitles"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(!output.exists());
}

#[test]
fn an_mp3_keeps_its_cover_art_and_tags() {
    let Some(tools) = tools_or_skip("cover art") else {
        return;
    };
    let dir = TempDir::new("cover");
    let cover = dir.join("cover.png");
    tools.run(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:size=64x64",
        "-frames:v",
        "1",
        &cover.to_string_lossy(),
    ]);
    let source = dir.join("song.mp3");
    tools.run(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=6",
        "-i",
        &cover.to_string_lossy(),
        "-map",
        "0",
        "-map",
        "1",
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        "-c:v",
        "png",
        "-disposition:v",
        "attached_pic",
        "-metadata",
        "title=Trip",
        &source.to_string_lossy(),
    ]);
    let output = dir.join("out.mp3");
    trim_file(
        &source,
        Keep {
            start: 1.0,
            end: 4.0,
        },
        &output,
        Some((&tools.ffmpeg, &tools.ffprobe)),
        &AtomicBool::new(false),
    )
    .unwrap();
    let got = inventory(&tools, &output);
    assert!(
        got.contains("attached_pic=1"),
        "the cover art is gone: {got}"
    );
    assert!(got.contains("title=Trip"), "{got}");
    assert!((tools.duration(&output) - 3.0).abs() < 0.05);
}
