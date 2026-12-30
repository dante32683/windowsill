//! A console companion keeps Windows shells waiting for Scout's CLI output.
//! The installer names this scout.com; a shortcut key continues to launch scout.exe.
use std::{
    env,
    process::{Command, ExitCode},
};
fn main() -> ExitCode {
    let result = env::current_exe().and_then(|path| {
        Command::new(path.with_file_name("scout.exe"))
            .args(env::args_os().skip(1))
            .status()
    });
    match result {
        Ok(status) => ExitCode::from(status.code().unwrap_or(2).clamp(0, 255) as u8),
        Err(error) => {
            eprintln!("scout: could not start scout.exe: {error}");
            ExitCode::from(2)
        }
    }
}
