//! `scout-index.exe`: Scout's native file index as a SYSTEM service, its `console` mode, and the commands
//! that install, remove, and query it (plan.md stage 3). The index and the pipe server are the `scout-index`
//! library; this crate is the host around them.
mod cli;
mod host;
mod install;
mod log;
mod scm;
mod stop;

/// Every positive wait in a test takes this bound: it exists only to end a hang, so it is long enough for a loaded
/// gate machine (`docs/testing.md`, intro). The same name and value as `peep_viewer::style::UNHURRIED`.
#[cfg(test)]
pub(crate) const UNHURRIED: std::time::Duration = std::time::Duration::from_secs(60);

use cli::{Command, USAGE};
use scout_index_protocol::{Client, ClientError, ErrorCode, QUERY_DEADLINE};
use std::{
    process::ExitCode,
    sync::{Arc, OnceLock},
};
use stop::Stop;
use windows::Win32::System::{
    Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler},
    Services::SERVICE_RUNNING,
};

/// Exit codes, shared with `scout files` (plan.md, "Failure handling"): 2 a usage mistake, 3 the index is
/// unavailable, 4 it didn't answer in time.
const EXIT_USAGE: u8 = 2;
const EXIT_UNAVAILABLE: u8 = 3;
const EXIT_TIMEOUT: u8 = 4;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match cli::parse(&args) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("scout-index: {e}\n\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let result = match command {
        Command::Service => {
            log::to_exe_folder();
            scm::run_service(|reporter, stop| {
                host::run(
                    scout_index_protocol::PIPE_NAME,
                    stop,
                    host::Hooks::default(),
                    true,
                    || reporter.report(SERVICE_RUNNING, None),
                )
            })
        }
        Command::Console { pipe, hooks } => console(&pipe, hooks),
        Command::Install { allow_dev_path } => install::install(allow_dev_path),
        Command::Uninstall { purge } => install::uninstall(purge),
        Command::Status { pipe } => return status(&pipe),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("scout-index: {e:#}");
            ExitCode::FAILURE
        }
    }
}

static CONSOLE_STOP: OnceLock<Arc<Stop>> = OnceLock::new();

unsafe extern "system" fn on_console_event(event: u32) -> windows::core::BOOL {
    if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT) {
        if let Some(stop) = CONSOLE_STOP.get() {
            stop.set();
        }
        return true.into();
    }
    false.into()
}

fn console(pipe: &str, hooks: host::Hooks) -> anyhow::Result<()> {
    let stop = CONSOLE_STOP.get_or_init(Arc::default).clone();
    // SAFETY: a static handler that only sets the stop; Windows runs it on a thread of its own.
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) }?;
    host::run(pipe, stop, hooks, false, || {
        eprintln!("scout-index: serving on {pipe}; Ctrl+C to stop")
    })
}

fn status(pipe: &str) -> ExitCode {
    match Client::new(pipe).status(QUERY_DEADLINE) {
        Ok(json) => {
            let pretty = serde_json::from_str::<serde_json::Value>(&json)
                .and_then(|v| serde_json::to_string_pretty(&v))
                .unwrap_or(json);
            println!("{pretty}");
            ExitCode::SUCCESS
        }
        Err(ClientError::Timeout) => {
            eprintln!("scout-index: {}", ClientError::Timeout);
            ExitCode::from(EXIT_TIMEOUT)
        }
        Err(e) => {
            eprintln!("scout-index: {e}");
            match e {
                ClientError::Refused(r) if r.code != ErrorCode::Unavailable => ExitCode::FAILURE,
                _ => ExitCode::from(EXIT_UNAVAILABLE),
            }
        }
    }
}
