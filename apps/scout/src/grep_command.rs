//! `scout grep`: the content search prototype from the command line (`docs/content-search-plan.md`). It is
//! how the search is tested and measured before the popup has it: hits on stdout, and with `--stats` one JSON
//! line on stderr with the counts, the times, and this process's private memory.
use clap::Args;

#[derive(Args)]
pub struct Arguments {
    /// The search box's text, with the content marker: `"[chip] [path words] > text to find"`.
    query: String,
    /// Stop after this many files have matched (0 for no limit).
    #[arg(short = 'n', default_value_t = scout::content::DEFAULT_MAX_FILES)]
    max_files: usize,
    /// Skip files larger than this many bytes.
    #[arg(long, default_value_t = scout::content::DEFAULT_MAX_FILE_BYTES)]
    max_size: u64,
    /// Reader threads.
    #[arg(long, default_value_t = scout::content::default_threads())]
    threads: usize,
    /// Read files in name order instead of newest first.
    #[arg(long)]
    name_order: bool,
    /// Don't leave out the default folders (node_modules, .git, target, AppData, Windows, ...).
    #[arg(long)]
    no_default_excludes: bool,
    /// Open files with a binary extension too, to measure what skipping them saves.
    #[arg(long)]
    open_binary_extensions: bool,
    /// Print nothing per hit (for timing).
    #[arg(long)]
    quiet: bool,
    /// Print one JSON line of counts, times, and memory on stderr.
    #[arg(long)]
    stats: bool,
    /// The index service's pipe (a test service's, for example).
    #[arg(long, default_value = scout_index_protocol::PIPE_NAME)]
    pipe: String,
}

#[cfg(not(windows))]
pub fn run(_: &Arguments) -> anyhow::Result<()> {
    anyhow::bail!("content search requires Windows")
}

#[cfg(windows)]
pub use windows_run::run;

#[cfg(windows)]
mod windows_run {
    use super::Arguments;
    use anyhow::{Context, Result, bail};
    use scout::content::{
        self,
        files::{FileSource, IndexFiles},
        scan::{self, Options},
    };
    use scout_index_protocol as protocol;
    use std::{
        io::{self, Write},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        time::{Duration, Instant},
    };

    /// How often the sampler reads this process's private bytes: often enough to catch the peak of a search
    /// that lasts a few hundred milliseconds.
    const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_millis(5);

    fn private_bytes() -> u64 {
        sill::memory::usage().map_or(0, |usage| usage.private_bytes)
    }

    pub fn run(arguments: &Arguments) -> Result<()> {
        let query = match content::parse(&arguments.query, !arguments.no_default_excludes) {
            None => bail!(
                "no content marker: write the text to find after `{}`",
                content::CONTENT_MARKER
            ),
            Some(Err(refusal)) => bail!("{refusal}"),
            Some(Ok(query)) => query,
        };
        let order = if arguments.name_order {
            protocol::Order::Name
        } else {
            protocol::Order::RecentFirst
        };
        let options = Options {
            max_file_bytes: arguments.max_size,
            threads: arguments.threads,
            max_files: match arguments.max_files {
                0 => usize::MAX,
                n => n,
            },
            open_binary_extensions: arguments.open_binary_extensions,
        };
        let start_private = private_bytes();
        let peak_private = Arc::new(AtomicU64::new(start_private));
        let sampling = Arc::new(AtomicBool::new(true));
        let sampler = {
            let (peak, sampling) = (peak_private.clone(), sampling.clone());
            std::thread::spawn(move || {
                while sampling.load(Ordering::Relaxed) {
                    peak.fetch_max(private_bytes(), Ordering::Relaxed);
                    std::thread::sleep(MEMORY_SAMPLE_INTERVAL);
                }
            })
        };

        let mut source = content::files::Kept::new(
            IndexFiles::new(
                &arguments.pipe,
                content::files::request(&query.files, order),
            ),
            &query.files,
            order == protocol::Order::RecentFirst,
        );
        let cancel = AtomicBool::new(false);
        let mut out = io::BufWriter::new(io::stdout().lock());
        let started = Instant::now();
        let mut first_hit_ms = None;
        let mut write_error = None;
        let result = scan::search(&mut source, &query.pattern, &options, &cancel, &mut |hit| {
            first_hit_ms.get_or_insert_with(|| started.elapsed().as_secs_f64() * 1000.0);
            if arguments.quiet || write_error.is_some() {
                return;
            }
            // Flushed per hit, so a reader sees results as they are found.
            let written = writeln!(out, "{}:{}: {}", hit.path, hit.line_number, hit.line)
                .and_then(|()| out.flush());
            if let Err(error) = written {
                write_error = Some(error);
                cancel.store(true, Ordering::Relaxed);
            }
        });
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        let index_total = source.total();
        drop(source);
        sampling.store(false, Ordering::Relaxed);
        let _ = sampler.join();
        let stats = result.context("content search failed")?;
        if let Some(error) = write_error {
            return Err(error.into());
        }
        if arguments.stats {
            let peak = peak_private.load(Ordering::Relaxed).max(private_bytes());
            // What a resident Scout would keep after the search: the same heap release its idle path runs.
            let release = sill::memory::finish_idle_release();
            let line = serde_json::json!({
                "query": arguments.query,
                "threads": options.threads,
                "index_total": index_total,
                "first_hit_ms": first_hit_ms,
                "total_ms": total_ms,
                "stats": stats,
                "private_start_bytes": start_private,
                "private_peak_bytes": peak,
                "private_after_bytes": private_bytes(),
                "release": release,
            });
            eprintln!("{line}");
        } else {
            eprintln!(
                "{} files matched; read {} of {} listed in {:.0} ms{}",
                stats.matched,
                stats.searched,
                stats.listed,
                total_ms,
                if stats.stopped_early {
                    " (stopped early)"
                } else {
                    ""
                }
            );
        }
        Ok(())
    }
}
