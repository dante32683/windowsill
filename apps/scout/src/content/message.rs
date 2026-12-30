//! What the content search helper (`scout grep-worker`) tells the popup: one JSON object per line on its stdout,
//! flushed per line, so the popup reads each row as soon as it's found. The popup and the helper are the same
//! exe, so the format needs no version.
use super::scan::{Hit, Progress, Stats};
use serde::{Deserialize, Serialize};

/// Why a content search couldn't get its file list from the index service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListProblem {
    /// The service answered "unknown request kind 3": it is older than the app and has no paging
    /// (`SEARCH_FROM`). Restarting it after an install loads the new one.
    OldService,
    /// No service is running, or the pipe isn't the service's.
    Unavailable,
    /// The service is running its first build.
    Building,
    /// A page didn't come within its deadline.
    TooSlow,
    /// Anything else.
    Failed,
}

/// A listing failure, as `files::IndexFiles` returns it inside its `anyhow::Error`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListError {
    pub problem: ListProblem,
    /// The client's own words, for the log.
    pub detail: String,
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ListError {}

/// One line from the helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    /// A file with a match, newest files first (`scan::Hit`).
    Hit {
        path: String,
        modified: Option<i64>,
        line_number: u64,
        line: String,
        /// The match in `line`, a byte range (`scan::Hit::found`).
        found: Option<(usize, usize)>,
    },
    /// Files handled so far of the listed total.
    Progress { handled: u64, total: u64 },
    /// The search ended: through the whole list, or stopped at the file limit.
    Done {
        matched: u64,
        listed: u64,
        unreadable: u64,
        /// The file limit stopped it before the list ended.
        stopped: bool,
    },
    /// The search couldn't run.
    Failed {
        problem: ListProblem,
        detail: String,
    },
}

impl Message {
    pub fn hit(hit: Hit) -> Self {
        Self::Hit {
            path: hit.path,
            modified: hit.modified,
            line_number: hit.line_number,
            line: hit.line,
            found: hit.found,
        }
    }

    pub fn progress(progress: Progress) -> Self {
        Self::Progress {
            handled: progress.handled,
            total: progress.total,
        }
    }

    /// The end of a search that read with `max_files` as its limit.
    pub fn done(stats: &Stats, max_files: usize) -> Self {
        Self::Done {
            matched: stats.matched,
            listed: stats.listed,
            unreadable: stats.unreadable,
            stopped: stats.matched >= max_files as u64,
        }
    }

    /// A search that failed: a listing failure keeps its kind; anything else is `Failed`.
    pub fn failed(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<ListError>() {
            Some(list) => Self::Failed {
                problem: list.problem,
                detail: list.detail.clone(),
            },
            None => Self::Failed {
                problem: ListProblem::Failed,
                detail: format!("{error:#}"),
            },
        }
    }

    /// The message as one line, without its newline.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("a message always serializes")
    }

    /// A line from `encode`; None for anything else (a line cut short when the helper was killed).
    pub fn decode(line: &str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_a_line_and_text_with_tabs_quotes_and_newlines_stays_on_it() {
        let messages = [
            Message::hit(Hit {
                path: r#"C:\a "b"\c.txt"#.into(),
                modified: Some(1_700_000_000),
                line_number: 12,
                line: "tab\there\r\nand \"quotes\" é".into(),
                found: Some((0, 3)),
            }),
            Message::progress(Progress {
                handled: 3,
                total: 9,
            }),
            Message::done(
                &Stats {
                    matched: 100,
                    listed: 4000,
                    unreadable: 2,
                    ..Stats::default()
                },
                100,
            ),
            Message::failed(&anyhow::Error::new(ListError {
                problem: ListProblem::OldService,
                detail: "unknown request kind 3".into(),
            })),
            Message::failed(&anyhow::anyhow!("disk on fire")),
        ];
        for message in messages {
            let line = message.encode();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(Message::decode(&line), Some(message));
        }
        assert_eq!(Message::decode(r#"{"hit":{"path":"C:\\a"#), None);
    }

    #[test]
    fn done_says_stopped_only_when_the_file_limit_was_reached() {
        let stats = |matched| Stats {
            matched,
            ..Stats::default()
        };
        assert!(matches!(
            Message::done(&stats(100), 100),
            Message::Done { stopped: true, .. }
        ));
        assert!(matches!(
            Message::done(&stats(7), 100),
            Message::Done { stopped: false, .. }
        ));
    }
}
