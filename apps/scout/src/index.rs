//! The file index Scout searches, behind one trait so the native index can replace Everything.
//!
//! Three backends (plan: `apps/scout/index/docs/plan.md`, stage 3, "Failure handling"): `Everything` (SDK3,
//! `crate::everything`), `Native` (the `ScoutIndex` service over its pipe, `scout-index-protocol`), and the
//! trial, which asks the native index and falls back to Everything whenever it can't answer or flags its answer
//! as possibly out of date. `Switch` holds all three and answers with the one `"index"` in settings.json names.
use crate::{
    Candidate, DIRECTORY_ATTRIBUTE,
    everything::{self, Order, Pool},
    search::{self, Search},
};
use anyhow::Result;
use scout_index_protocol as protocol;
use std::sync::Arc;

/// Everything Scout asks of a file index.
pub trait FileIndex: std::fmt::Debug + Send + Sync {
    /// Files and folders matching `search`: at most `cap` of them in `order`, with the full match count in
    /// `Pool::total` so the caller can report truncation. Each candidate carries its full path, name,
    /// modified time, and the directory attribute.
    fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool>;

    /// `search`, starting after the first `skip` matches in `order`, for a caller that reads past one pool
    /// (a date word, `Engine::retrieve_since`). `Pool::total` is still the whole match count. Both real
    /// backends page; an index that doesn't can only answer from the start.
    fn search_from(&self, search: &Search, skip: u32, cap: u32, order: Order) -> Result<Pool> {
        anyhow::ensure!(skip == 0, "this index can't page");
        self.search(search, cap, order)
    }
}

/// The installed Everything 1.5 instance over SDK3.
#[derive(Debug, Default, Clone, Copy)]
pub struct Everything;

impl FileIndex for Everything {
    fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool> {
        self.search_from(search, 0, cap, order)
    }

    fn search_from(&self, search: &Search, skip: u32, cap: u32, order: Order) -> Result<Pool> {
        everything::query_page(&search.everything_syntax(), skip, cap, order)
    }
}

/// The index library callers get when they don't choose: Everything. The app and the CLI choose from
/// settings.json through `Switch`.
pub fn default_index() -> Arc<dyn FileIndex> {
    Arc::new(Everything)
}

/// Which index answers, from settings.json's `"index"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    /// Everything only, when the user picks it.
    Everything,
    /// The native index, and Everything whenever it can't answer.
    Trial,
    /// The native index only: the default, answered by the `ScoutIndex` service the installer adds
    /// (`docs/decisions.md`, 2026-11-14 "v1 release shape").
    #[default]
    Native,
}

impl Backend {
    /// The setting's value: `"everything"`, `"trial"`, or `"native"`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "everything" => Some(Self::Everything),
            "trial" => Some(Self::Trial),
            "native" => Some(Self::Native),
            _ => None,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Trial,
            2 => Self::Native,
            _ => Self::Everything,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Everything => 0,
            Self::Trial => 1,
            Self::Native => 2,
        }
    }
}

/// Why the native index gave no usable answer, as the status slot words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// No service (not installed, stopped, restarting), a pipe that isn't the service's, or a volume it can't
    /// index.
    Unavailable,
    /// The service is running its first build.
    Building,
    /// The service speaks another protocol version: an update is half done.
    OtherVersion,
    /// The answer came, flagged as possibly out of date (`State::Stale`).
    Stale,
    /// No answer within `protocol::QUERY_DEADLINE`.
    TooSlow,
    /// Anything else: a refused or malformed request, a broken connection, a query that panicked.
    Failed,
}

impl Problem {
    /// The phrase after "Using Everything: ".
    fn phrase(self) -> &'static str {
        match self {
            Self::Unavailable => "index unavailable",
            Self::Building => "index is building",
            Self::OtherVersion => "index service is a different version",
            Self::Stale => "index may be out of date",
            Self::TooSlow => "index didn't answer in time",
            Self::Failed => "index search failed",
        }
    }
}

/// A native search that got no usable answer. Displays as the status slot's message; `detail` is for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexFailure {
    pub problem: Problem,
    pub detail: String,
}

impl std::fmt::Display for IndexFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.problem {
            Problem::Unavailable => "Index unavailable",
            Problem::Building => "Index is building",
            Problem::OtherVersion => "Index service is a different version",
            Problem::Stale => "Index may be out of date",
            Problem::TooSlow => "Search is taking too long",
            Problem::Failed => "Couldn't search files",
        })
    }
}

impl std::error::Error for IndexFailure {}

/// What the status slot says beside rows that came with a caveat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// Native rows from the old store while a rebuild runs.
    Rebuilding,
    /// Native rows the index flags as possibly out of date (the native backend only; the trial falls back).
    MayBeStale,
    /// The trial answered from Everything because the native index couldn't.
    UsingEverything(IndexFailure),
}

impl std::fmt::Display for Note {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rebuilding => f.write_str("Index is rebuilding"),
            Self::MayBeStale => f.write_str("Index may be out of date"),
            Self::UsingEverything(failure) => {
                write!(f, "Using Everything: {}", failure.problem.phrase())
            }
        }
    }
}

/// As the status slot's text, for `--json` style output of `SearchResults`.
impl serde::Serialize for Note {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl Note {
    /// The line for scout.log, with the native failure's detail.
    pub fn log_line(&self) -> String {
        match self {
            Self::UsingEverything(failure) => format!("{self} ({})", failure.detail),
            _ => self.to_string(),
        }
    }
}

/// Ask `native`; on any failure, or an answer flagged stale, ask `everything` and say why. A timeout falls
/// back too (plan.md: "native, Everything on any failure above"), so a hung service costs one deadline per
/// search rather than every search during the trial.
pub fn trial_search(
    native: &dyn FileIndex,
    everything: &dyn FileIndex,
    search: &Search,
    cap: u32,
    order: Order,
) -> Result<Pool> {
    fallback(native.search(search, cap, order), || {
        everything.search(search, cap, order)
    })
}

/// `trial_search` for the page after the first `skip` matches. Each page decides on its own, so a service that
/// fails between two pages moves the rest to Everything.
pub fn trial_search_from(
    native: &dyn FileIndex,
    everything: &dyn FileIndex,
    search: &Search,
    skip: u32,
    cap: u32,
    order: Order,
) -> Result<Pool> {
    fallback(native.search_from(search, skip, cap, order), || {
        everything.search_from(search, skip, cap, order)
    })
}

fn fallback(answer: Result<Pool>, other: impl FnOnce() -> Result<Pool>) -> Result<Pool> {
    let failure = match answer {
        Ok(pool) if pool.note != Some(Note::MayBeStale) => return Ok(pool),
        Ok(_) => IndexFailure {
            problem: Problem::Stale,
            detail: "the index flagged its answer as possibly out of date".into(),
        },
        Err(error) => match error.downcast::<IndexFailure>() {
            Ok(failure) => failure,
            Err(other) => IndexFailure {
                problem: Problem::Failed,
                detail: format!("{other:#}"),
            },
        },
    };
    let mut pool = other()?;
    pool.note = Some(Note::UsingEverything(failure));
    Ok(pool)
}

/// The pipe request for Scout's search.
pub fn request(search: &Search, cap: u32, order: Order) -> protocol::Search {
    let kind = match search.kind {
        None => protocol::Kind::Any,
        Some(search::Kind::Folders) => protocol::Kind::Folders,
        Some(search::Kind::Extensions(list)) => {
            protocol::Kind::Extensions(list.iter().map(|e| (*e).to_owned()).collect())
        }
    };
    let terms = search
        .terms
        .iter()
        .map(|term| protocol::Term {
            role: match term.role {
                search::Role::Name => protocol::Role::Name,
                search::Role::Path => protocol::Role::Path,
                search::Role::Excluded => protocol::Role::Excluded,
            },
            text: term.text.clone(),
        })
        .collect();
    protocol::Search {
        wait_current: false,
        order: match order {
            Order::Name => protocol::Order::Name,
            Order::RecentFirst => protocol::Order::RecentFirst,
        },
        kind,
        cap,
        terms,
        size: search.size,
    }
}

/// `scout files`' request: each `--in` word and every word but the last must appear in the path, the last in
/// the name (in the path when it holds a `\`), as `ff` passes them; `/` becomes `\` as in Scout's search box.
/// With only `--in` words there is no name term, so everything under a matching path answers. Name order, no
/// ranking.
pub fn files_request(
    inside: &[String],
    words: &[String],
    kind: protocol::Kind,
    cap: u32,
    wait_current: bool,
) -> protocol::Search {
    let term = |role, word: &String| protocol::Term {
        role,
        text: word.replace('/', "\\"),
    };
    let (name, path_words) = match words.split_last() {
        Some((name, rest)) => (Some(name), rest),
        None => (None, &[][..]),
    };
    let terms = inside
        .iter()
        .chain(path_words)
        .map(|word| term(protocol::Role::Path, word))
        .chain(name.map(|word| term(protocol::Role::Name, word)))
        .collect();
    protocol::Search {
        wait_current,
        order: protocol::Order::Name,
        kind,
        cap,
        terms,
        size: None,
    }
}

/// A results reply as Scout's pool. The index keeps no run counts, so `run_count` is 0, as it is from
/// Everything without its run history; dates before 1970 read as none, as Everything's do.
pub fn pool(results: protocol::Results) -> Pool {
    let note = match results.state {
        protocol::State::Ready | protocol::State::CatchingUp => None,
        protocol::State::Rebuilding => Some(Note::Rebuilding),
        protocol::State::Stale => Some(Note::MayBeStale),
    };
    let files = results
        .rows
        .into_iter()
        .map(|row| Candidate {
            name: row.name().to_owned(),
            modified: row.modified.and_then(|seconds| u64::try_from(seconds).ok()),
            attributes: if row.directory {
                DIRECTORY_ATTRIBUTE
            } else {
                0
            },
            run_count: 0,
            path: row.path,
        })
        .collect();
    Pool {
        files,
        total: u32::try_from(results.total).unwrap_or(u32::MAX),
        note,
    }
}

#[cfg(windows)]
pub use native::{Native, Switch, failure};

#[cfg(windows)]
mod native {
    use super::*;
    #[cfg(test)]
    mod dispatch;
    #[cfg(test)]
    use dispatch::Client;
    #[cfg(not(test))]
    use protocol::Client;
    use protocol::{BUILDING_MESSAGE, ClientError, ErrorCode, PIPE_NAME, QUERY_DEADLINE};
    use std::sync::{
        Mutex,
        atomic::{AtomicU8, Ordering},
    };

    /// The `ScoutIndex` service over `\\.\pipe\ScoutIndex`, one connection kept between searches.
    pub struct Native {
        client: Mutex<Client>,
    }

    impl std::fmt::Debug for Native {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Native")
        }
    }

    impl Default for Native {
        fn default() -> Self {
            Self::on(PIPE_NAME)
        }
    }

    impl Native {
        pub fn on(pipe_name: &str) -> Self {
            Self {
                client: Mutex::new(Client::new(pipe_name)),
            }
        }

        /// One search as the protocol has it, for `scout files`, which asks for kinds and extensions Scout's
        /// search box doesn't have.
        pub fn request(&self, search: &protocol::Search) -> Result<protocol::Results, ClientError> {
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            client.search(search, QUERY_DEADLINE)
        }

        /// The service's status JSON, for `scout index status`.
        pub fn status(&self) -> Result<String, ClientError> {
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            client.status(QUERY_DEADLINE)
        }
    }

    impl FileIndex for Native {
        fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool> {
            // A single pool never asks for a continuation. SEARCH_FROM collects and may
            // cache every visible match, even when the caller needs only the top few.
            self.request(&request(search, cap, order))
                .map(pool)
                .map_err(|error| failure(&error).into())
        }

        fn search_from(&self, search: &Search, skip: u32, cap: u32, order: Order) -> Result<Pool> {
            let page = protocol::PagedSearch {
                skip: u64::from(skip),
                search: request(search, cap, order),
            };
            let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
            match client.search_from(&page, QUERY_DEADLINE) {
                Ok(results) => Ok(pool(results)),
                Err(error) => Err(failure(&error).into()),
            }
        }
    }

    /// How the status slot words a client error (plan.md's failure table). A pipe with the wrong owner reads
    /// as unavailable; its detail starts with "security:" so the log shows it for what it is.
    pub fn failure(error: &ClientError) -> IndexFailure {
        let problem = match error {
            ClientError::NotRunning | ClientError::Untrusted { .. } => Problem::Unavailable,
            ClientError::OtherVersion { .. } => Problem::OtherVersion,
            ClientError::Timeout => Problem::TooSlow,
            ClientError::Refused(reply) => match reply.code {
                ErrorCode::Unavailable if reply.message == BUILDING_MESSAGE => Problem::Building,
                ErrorCode::Unavailable => Problem::Unavailable,
                ErrorCode::UnsupportedVersion => Problem::OtherVersion,
                _ => Problem::Failed,
            },
            ClientError::Broken(_) => Problem::Failed,
        };
        let detail = match error {
            ClientError::Untrusted { .. } => format!("security: {error}"),
            _ => error.to_string(),
        };
        IndexFailure { problem, detail }
    }

    /// All three backends, answering with the one last `set`: the popup sets it from settings.json each time
    /// it opens, so a changed `"index"` applies without restarting Scout.
    #[derive(Debug, Default)]
    pub struct Switch {
        backend: AtomicU8,
        everything: Everything,
        native: Native,
    }

    impl Switch {
        pub fn new(backend: Backend) -> Self {
            let switch = Self::default();
            switch.set(backend);
            switch
        }

        pub fn set(&self, backend: Backend) {
            self.backend.store(backend.to_u8(), Ordering::Relaxed);
        }

        pub fn backend(&self) -> Backend {
            Backend::from_u8(self.backend.load(Ordering::Relaxed))
        }

        pub fn native(&self) -> &Native {
            &self.native
        }
    }

    impl FileIndex for Switch {
        fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool> {
            match self.backend() {
                Backend::Everything => self.everything.search(search, cap, order),
                Backend::Native => self.native.search(search, cap, order),
                Backend::Trial => trial_search(&self.native, &self.everything, search, cap, order),
            }
        }

        fn search_from(&self, search: &Search, skip: u32, cap: u32, order: Order) -> Result<Pool> {
            match self.backend() {
                Backend::Everything => self.everything.search_from(search, skip, cap, order),
                Backend::Native => self.native.search_from(search, skip, cap, order),
                Backend::Trial => {
                    trial_search_from(&self.native, &self.everything, search, skip, cap, order)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
