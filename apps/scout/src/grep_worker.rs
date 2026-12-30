//! `scout grep-worker`: the popup's content search, run in a short-lived helper process
//! (`docs/content-search-plan.md`, "Where it runs, and memory"). The popup starts one per search, without
//! uiAccess and at the user's rights (`ui/helper.rs`), reads `content::message` lines from its stdout, and kills
//! it to cancel. It reads untrusted files, which is why it is not the uiAccess resident, and it lowers its own I/O
//! priority so a search doesn't slow a build.
use clap::Args;
use std::path::PathBuf;

#[derive(Args)]
pub struct Arguments {
    /// The search box's text, with the content marker (`"[chip] [path words] > text"`).
    #[arg(long, allow_hyphen_values = true)]
    query: String,
    /// The popup's folder chip: only files under this folder.
    #[arg(long)]
    folder: Option<PathBuf>,
}

#[cfg(not(windows))]
pub fn run(_: &Arguments) -> anyhow::Result<()> {
    anyhow::bail!("content search requires Windows")
}

#[cfg(windows)]
pub fn run(arguments: &Arguments) -> anyhow::Result<()> {
    use scout::content::{
        self,
        files::IndexFiles,
        message::Message,
        scan::{self, Options},
    };
    use std::{
        cell::RefCell,
        io::{self, Write},
        sync::atomic::{AtomicBool, Ordering},
    };

    lower_io_priority();
    let query = match content::parse_scoped(&arguments.query, arguments.folder.as_deref(), true) {
        Some(Ok(query)) => query,
        // The popup starts a helper only for text that parses; anything else is a caller's bug.
        Some(Err(refusal)) => anyhow::bail!("{refusal}"),
        None => anyhow::bail!("no content marker in the query"),
    };
    let options = Options::default();
    let mut source = content::files::Kept::new(
        IndexFiles::new(
            scout_index_protocol::PIPE_NAME,
            content::files::request(&query.files, scout_index_protocol::Order::RecentFirst),
        ),
        &query.files,
        true,
    );
    let cancel = AtomicBool::new(false);
    // Shared by the hit and progress callbacks, which both run on this thread.
    let out = RefCell::new(io::BufWriter::new(io::stdout().lock()));
    // A failed write means the popup closed its end (it moved on, or it exited): stop reading files.
    let send = |message: Message| {
        let mut out = out.borrow_mut();
        let written = writeln!(out, "{}", message.encode()).and_then(|()| out.flush());
        if written.is_err() {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let result = scan::search_with_progress(
        &mut source,
        &query.pattern,
        &options,
        &cancel,
        &mut |hit| send(Message::hit(hit)),
        &mut |progress| send(Message::progress(progress)),
    );
    send(match &result {
        Ok(stats) => Message::done(stats, options.max_files),
        Err(error) => Message::failed(error),
    });
    Ok(())
}

/// Background mode for this process (`PROCESS_MODE_BACKGROUND_BEGIN`): very low I/O priority and low memory
/// priority, so the readers yield the disk to whatever the user is doing. Best effort: a refusal leaves normal
/// priority, which only costs speed for others.
#[cfg(windows)]
fn lower_io_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_MODE_BACKGROUND_BEGIN, SetPriorityClass,
    };
    // SAFETY: a plain call on this process's own pseudo-handle.
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN) };
}
