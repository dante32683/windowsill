//! Shared measured ffmpeg runner; smart presets opt into bounded decoding and job commit.
use super::*;
pub(crate) fn run_ffmpeg(
    inputs: &[&Path],
    args: &[String],
    output: &Path,
    duration: Option<f64>,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
) -> Result<(std::process::ExitStatus, String)> {
    run(
        inputs,
        args,
        output,
        duration,
        callback,
        cancellation,
        false,
    )
}
pub(crate) fn run_ffmpeg_budgeted(
    inputs: &[&Path],
    args: &[String],
    output: &Path,
    duration: Option<f64>,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
) -> Result<(std::process::ExitStatus, String)> {
    run(inputs, args, output, duration, callback, cancellation, true)
}
/// Runs one ffmpeg process with measured progress. Callers inspect the status.
fn run(
    inputs: &[&Path],
    args: &[String],
    output: &Path,
    duration: Option<f64>,
    callback: &dyn Fn(Progress),
    cancellation: &Cancellation,
    bounded: bool,
) -> Result<(std::process::ExitStatus, String)> {
    let mut command = command("ffmpeg")?;
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"]);
    if bounded {
        command.args(["-filter_threads", "1", "-filter_complex_threads", "1"]);
    }
    for input in inputs {
        if bounded {
            command.args(["-threads", "2"]);
        }
        command.arg("-i").arg(input);
    }
    command
        .args(args)
        .args(["-progress", "pipe:1", "-nostats"])
        .arg(output);
    let mut parser = ProgressParser::default();
    let mut pending = Vec::new();
    let receive = |bytes: &[u8]| {
        pending.extend_from_slice(bytes);
        while let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
            if let Some(progress) = parser.line(&String::from_utf8_lossy(&pending[..end]), duration)
            {
                callback(progress);
            }
            pending.drain(..=end);
        }
    };
    if bounded {
        child::run_with_memory_budget(
            &mut command,
            cancellation,
            receive,
            crate::images::IMAGE_MEMORY_BUDGET,
        )
    } else {
        child::run(&mut command, cancellation, receive)
    }
}
