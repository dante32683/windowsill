//! WAV trims through `trim_file`, which need no ffmpeg: cut by samples in-process.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use trim::Keep;
use trim_win::{Error, trim_file};

const RATE: u32 = 8_000;

/// `seconds` of 16-bit mono where sample i holds i (wrapping), as a plain PCM WAV.
fn write_ramp(path: &Path, seconds: u32) {
    let frames = (RATE * seconds) as usize;
    let data: Vec<u8> = (0..frames).flat_map(|i| (i as i16).to_le_bytes()).collect();
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    std::fs::write(path, out).unwrap();
}

fn temp(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("trim-win-wav-{}-{name}", std::process::id()))
}

#[test]
fn a_wav_trims_to_the_exact_samples_without_ffmpeg() {
    let (input, output) = (temp("in.wav"), temp("out.wav"));
    // 80 s at 16 KB/s is 1.3 MB, so the kept range streams over more than one 1 MiB copy chunk.
    write_ramp(&input, 80);
    let keep = Keep {
        start: 1.0,
        end: 70.5,
    };
    trim_file(&input, keep, &output, None, &AtomicBool::new(false)).unwrap();
    let bytes = std::fs::read(&output).unwrap();
    let wav = trim::wav::Wav::parse(&bytes).unwrap();
    assert_eq!(wav.frames(), 556_000);
    // The first kept sample is the ramp's sample one second in, and the last the one just before 70.5 s.
    let samples = wav.samples();
    assert_eq!(i16::from_le_bytes([samples[0], samples[1]]), RATE as i16);
    let last = samples.len() - 2;
    let expected_last = (564_000 - 1) as i16;
    assert_eq!(
        i16::from_le_bytes([samples[last], samples[last + 1]]),
        expected_last
    );
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&output);
}

#[test]
fn a_canceled_wav_trim_leaves_no_output() {
    let (input, output) = (temp("cancel-in.wav"), temp("cancel-out.wav"));
    write_ramp(&input, 2);
    let keep = Keep {
        start: 0.5,
        end: 1.5,
    };
    let result = trim_file(&input, keep, &output, None, &AtomicBool::new(true));
    assert!(matches!(result, Err(Error::Canceled)), "got {result:?}");
    assert!(!output.exists(), "a canceled trim left its output");
    let _ = std::fs::remove_file(&input);
}
