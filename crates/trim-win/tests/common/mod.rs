//! Shared helpers for the sample-clip tests: find ffmpeg, make a temp dir, generate clips, measure results.
#![allow(dead_code)]

use sill::job::{Job, Pipes, Start};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Where WinGet's Gyan.FFmpeg puts ffmpeg when it isn't on PATH, under the user's %LOCALAPPDATA%.
const WINGET_BIN: &str = r"Microsoft\WinGet\Packages\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe\ffmpeg-9.0.2-full_build\bin";

/// One frame at the sample clips' 30 fps.
pub const FRAME: f64 = 1.0 / 30.0;

/// A wait only a hang outlasts, as in `cut.rs`.
const UNHURRIED: Duration = Duration::from_secs(60);

pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

/// ffmpeg and ffprobe from PATH or the WinGet folder, as full paths (Trim starts its tools inside a job, which takes
/// only a full path), or None (the test then prints why and returns).
pub fn tools() -> Option<Tools> {
    let works = |p: &Path| {
        Command::new(p)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let pick = |name: &str| {
        let exe = format!("{name}.exe");
        let on_path = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .map(|dir| dir.join(&exe))
            .find(|path| path.is_absolute() && path.is_file());
        if let Some(on_path) = on_path.filter(|path| works(path)) {
            return Some(on_path);
        }
        let winget = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join(WINGET_BIN)
            .join(format!("{name}.exe"));
        works(&winget).then_some(winget)
    };
    Some(Tools {
        ffmpeg: pick("ffmpeg")?,
        ffprobe: pick("ffprobe")?,
    })
}

/// Returns the tools or prints why the test is skipped.
pub fn tools_or_skip(test: &str) -> Option<Tools> {
    let found = tools();
    if found.is_none() {
        eprintln!(
            "SKIPPED {test}: ffmpeg and ffprobe were not found on PATH or in the WinGet folder"
        );
    }
    found
}

/// A temp folder for one test, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("trim-win-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Tools {
    /// Runs ffmpeg with `args`; returns whether it succeeded (for encoders a build may lack).
    ///
    /// Through `Job::spawn`, as the trims under test start their tools: an encode std started could inherit the
    /// output pipe a trim in another test had just made, and one longer than `process.rs`'s `PIPE_END_PATIENCE`
    /// then failed that trim as unended.
    pub fn try_run(&self, args: &[&str]) -> bool {
        let mut command = Command::new(&self.ffmpeg);
        command
            .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y"])
            .args(args);
        let start = Start {
            pipes: Pipes {
                stdout: false,
                stderr: true,
            },
            ..Default::default()
        };
        // Dropping the job ends the encode.
        let job = Job::new(None).unwrap();
        let mut child = job.spawn(&command, start).unwrap();
        let mut said = String::new();
        let _ = child.stderr.take().unwrap().read_to_string(&mut said);
        eprint!("{said}");
        // Its stderr has ended, so it is exiting.
        child.wait_for(UNHURRIED).unwrap() == Some(0)
    }

    pub fn run(&self, args: &[&str]) {
        assert!(self.try_run(args), "ffmpeg {args:?} failed");
    }

    /// A 30 fps testsrc2 clip with a sine track, `seconds` long, a keyframe every `gop` frames. `video_args` pick
    /// the codec; returns false when this ffmpeg lacks the encoder.
    pub fn make_video(
        &self,
        out: &Path,
        seconds: u32,
        size: &str,
        gop: u32,
        video_args: &[&str],
    ) -> bool {
        let video = format!("testsrc2=size={size}:rate=30:duration={seconds}");
        let audio = format!("sine=frequency=440:duration={seconds}");
        let gop = gop.to_string();
        let out = out.to_string_lossy();
        let mut args = vec!["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &audio];
        args.extend_from_slice(video_args);
        args.extend([
            "-g",
            &gop,
            "-keyint_min",
            &gop,
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            &out,
        ]);
        self.try_run(&args)
    }

    pub fn make_audio(&self, out: &Path, seconds: u32, codec: &str) {
        let source = format!("sine=frequency=440:duration={seconds}");
        self.run(&[
            "-f",
            "lavfi",
            "-i",
            &source,
            "-c:a",
            codec,
            "-b:a",
            "128k",
            &out.to_string_lossy(),
        ]);
    }

    /// The container duration in seconds.
    pub fn duration(&self, path: &Path) -> f64 {
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
    }

    /// The grayscale pixels of the first video frame at or after `at` seconds, decoded accurately.
    pub fn gray_frame(&self, path: &Path, at: f64) -> Vec<u8> {
        let out = Command::new(&self.ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-loglevel",
                "error",
                "-ss",
                &format!("{at:.6}"),
                "-i",
            ])
            .arg(path)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
            .output()
            .unwrap();
        assert!(
            !out.stdout.is_empty(),
            "no frame at {at} in {}",
            path.display()
        );
        out.stdout
    }
}

/// Peak signal-to-noise ratio between two equal-size gray frames, in dB (99 when identical).
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len(), "frames differ in size");
    let squares: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum();
    let mse = squares / a.len() as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

impl Tools {
    /// Each stream's `type,start,duration,frames`, for failure messages.
    pub fn stream_summary(&self, path: &Path) -> String {
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,start_time,duration,nb_frames",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).replace('\n', " | ")
    }
}

impl Tools {
    /// The first video stream's coded `width x height` and its display-matrix rotation (`0` when it has none).
    pub fn geometry(&self, path: &Path) -> (u32, u32, i32) {
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height:stream_side_data=rotation",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .unwrap();
        let root: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let stream = &root["streams"][0];
        let rotation = stream["side_data_list"]
            .as_array()
            .and_then(|list| list.iter().find_map(|d| d["rotation"].as_i64()))
            .unwrap_or(0);
        (
            stream["width"].as_u64().unwrap() as u32,
            stream["height"].as_u64().unwrap() as u32,
            rotation as i32,
        )
    }
}
