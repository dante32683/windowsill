#[path = "fixtures/isolate.rs"]
mod isolate;
use flip::{
    Engine, media,
    plan::{Format, Preset},
    undo::StoreOptions,
};
use std::{
    fs,
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `flip::UNHURRIED`, which this integration
/// crate can't see (it is `cfg(test)`).
const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

#[test]
fn media_preserves_tracks_progress_and_undo_when_ffmpeg_is_installed() {
    isolate::encoding_root();
    let Ok(ffmpeg) = media::tool("ffmpeg") else {
        eprintln!("ffmpeg absent; media runtime check skipped");
        return;
    };
    if media::tool("ffprobe").is_err() {
        eprintln!("ffprobe absent; media runtime check skipped");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("two-tracks.mp4");
    let generated = Command::new(ffmpeg)
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=128x72:rate=12:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "1:a",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=fra",
            "-disposition:a:0",
            "default",
            "-disposition:a:1",
            "0",
        ])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let original = fs::read(&input).unwrap();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    let events = AtomicUsize::new(0);
    let output = engine
        .convert(&input, Format::Mkv, Preset::Normal, &|_| {
            events.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap()
        .result
        .output;
    assert!(events.load(Ordering::Relaxed) > 0);
    let probe = media::probe(&output).unwrap();
    assert_eq!(probe.streams.len(), 3);
    assert_eq!(probe.streams[0].codec_name, "h264");
    assert_eq!(probe.streams[1].tags["language"], "eng");
    assert_eq!(probe.streams[2].tags["language"], "fra");
    assert_eq!(probe.streams[1].disposition["default"], 1);
    assert_eq!(probe.streams[2].disposition["default"], 0);
    let webm = engine
        .convert(&output, Format::Webm, Preset::Normal, &|_| {})
        .unwrap()
        .result
        .output;
    let probe = media::probe(&webm).unwrap();
    assert_eq!(probe.streams.len(), 3);
    assert_eq!(probe.streams[0].codec_name, "vp9");
    assert!(probe.streams[1..].iter().all(|s| s.codec_name == "opus"));
    let mkv = engine.undo(&webm).unwrap();
    let mp4 = engine.undo(&mkv).unwrap();
    assert_eq!(fs::read(mp4).unwrap(), original);
}

#[test]
fn container_metadata_differences_allow_real_media_conversions() {
    isolate::encoding_root();
    // All sources are generated in a disposable directory, never user files.
    let ffmpeg = media::tool("ffmpeg").expect("ffmpeg is required for this regression");
    media::tool("ffprobe").expect("ffprobe is required for this regression");
    let temp = tempfile::tempdir().unwrap();
    let subtitles = temp.path().join("captions.srt");
    fs::write(&subtitles, "1\n00:00:00,000 --> 00:00:00,800\nHello\n").unwrap();
    let engine = Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    };
    for (filename, target, args) in [
        (
            "phone.mov",
            Format::Mp4,
            vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=12:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-metadata",
                "creation_time=2026-01-02T03:04:05Z",
                "-metadata",
                "title=Phone clip",
                "-metadata:s:v",
                "creation_time=2026-01-02T03:04:05Z",
            ],
        ),
        (
            "captions.mkv",
            Format::Mp4,
            vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=12:duration=1",
                "-i",
                subtitles.to_str().unwrap(),
                "-map",
                "0:v",
                "-map",
                "1:s",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:s",
                "srt",
                "-disposition:s:0",
                "forced",
                "-metadata:s:s:0",
                "language=eng",
                "-metadata:s:s:0",
                "title=English captions",
            ],
        ),
        (
            "music.m4a",
            Format::Mp3,
            vec![
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "aac",
                "-metadata",
                "title=Test song",
                "-metadata",
                "artist=Test artist",
                "-metadata",
                "creation_time=2026-01-02T03:04:05Z",
            ],
        ),
    ] {
        let input = temp.path().join(filename);
        let generated = Command::new(&ffmpeg)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error"])
            .args(args)
            .arg(&input)
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{filename}: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let before = media::probe(&input).unwrap();
        match filename {
            "phone.mov" => {
                assert!(before.format.tags.contains_key("creation_time"));
                assert_eq!(before.format.tags["title"], "Phone clip");
            }
            "captions.mkv" => assert_eq!(before.streams[1].disposition["forced"], 1),
            "music.m4a" => assert_eq!(before.format.tags["artist"], "Test artist"),
            _ => unreachable!(),
        }
        let original = fs::read(&input).unwrap();
        let result = engine
            .convert(&input, target, Preset::Normal, &|_| {})
            .unwrap_or_else(|e| panic!("{filename}: {e:#}"));
        let after = media::probe(&result.result.output).unwrap();
        assert_eq!(before.streams.len(), after.streams.len());
        if matches!(filename, "phone.mov" | "music.m4a") {
            assert_eq!(after.format.tags["title"], before.format.tags["title"]);
        }
        if filename == "captions.mkv" {
            assert_eq!(after.streams[1].tags["language"], "eng");
        }
        if filename == "music.m4a" {
            assert_eq!(after.format.tags["artist"], "Test artist");
        }
        let restored = engine.undo(&result.result.output).unwrap();
        assert_eq!(fs::read(restored).unwrap(), original);
    }
}

#[test]
fn stop_hidden_media_process_and_cancel_a_batch_waiting_for_the_media_lock() {
    isolate::encoding_root();
    use flip::batch::{self, Canceled, Cancellation};
    use std::{
        sync::{Arc, Mutex, mpsc},
        thread,
        time::Duration,
    };

    media::tool("ffmpeg").expect("ffmpeg is required for cancellation regression");
    media::tool("ffprobe").expect("ffprobe is required for cancellation regression");
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("long.mp4");
    // A cheap source and a slower VP9 target ensure cancellation reaches an
    // already-running encoder. command uses CREATE_NO_WINDOW on Windows.
    let generated = media::command("ffmpeg")
        .unwrap()
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=10",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ])
        .arg(&input)
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let original = fs::read(&input).unwrap();
    let queued = temp.path().join("queued.mp4");
    fs::copy(&input, &queued).unwrap();
    let engine = Arc::new(Engine {
        store: StoreOptions {
            root: Some(temp.path().join("undo")),
            ..Default::default()
        },
    });
    let stop = Cancellation::default();
    let (release_tx, release_rx) = mpsc::channel();
    let (started_tx, started_rx) = mpsc::channel();
    let active = {
        let engine = engine.clone();
        let input = input.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let once = std::sync::atomic::AtomicBool::new(false);
            let release_rx = Mutex::new(release_rx);
            engine.convert_cancellable(
                &input,
                Format::Webm,
                Preset::Normal,
                &|progress| {
                    if progress.frame.is_some_and(|frame| frame > 0)
                        && !once.swap(true, Ordering::Relaxed)
                    {
                        // A failed main-thread assertion must not strand the
                        // encoder or poison the global media lock forever.
                        if started_tx.send(()).is_ok() {
                            // Timeout/disconnect also releases the test callback;
                            // stop is requested below on every path.
                            let _ = release_rx.lock().unwrap().recv_timeout(UNHURRIED);
                        }
                        stop.cancel();
                    }
                },
                &stop,
            )
        })
    };
    if let Err(error) = started_rx.recv_timeout(UNHURRIED) {
        stop.cancel();
        // Receiver may already have exited; either outcome allows cleanup.
        let _ = release_tx.send(());
        let result = active.join().unwrap();
        panic!("encoder never emitted progress: {error}; {result:?}");
    }
    let queued_stop = Cancellation::default();
    let (done_tx, done_rx) = mpsc::channel();
    let queued_worker = {
        let engine = engine.clone();
        let queued = queued.clone();
        let queued_stop = queued_stop.clone();
        thread::spawn(move || {
            let result = batch::convert_cancellable(
                &engine,
                &[queued],
                Some(Format::Webm),
                Preset::Normal,
                &|_, _| panic!("queued media entered its encoder"),
                &|_, _| {},
                &queued_stop,
            );
            done_tx.send(result).unwrap();
        })
    };
    // Hold the first job inside its measured-progress callback so the second
    // job must acquire the media lock before it can start subprocesses.
    thread::sleep(Duration::from_millis(100));
    queued_stop.cancel();
    let queued_result = done_rx.recv_timeout(UNHURRIED);
    // Release even when the queue check fails, avoiding a stranded test worker.
    release_tx.send(()).unwrap();
    queued_worker.join().unwrap();
    let results = queued_result
        .expect("canceled queued batch waited for active media")
        .unwrap();
    assert!(results[0].as_ref().unwrap_err().is::<Canceled>());
    let active_result = active.join().unwrap();
    assert!(active_result.unwrap_err().is::<Canceled>());
    for path in [&input, &queued] {
        assert_eq!(fs::read(path).unwrap(), original);
        assert!(!path.with_extension("webm").exists());
        assert!(engine.recovery_status(path).unwrap().is_empty());
    }
    assert!(!fs::read_dir(temp.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".flip-")
    }));
}
