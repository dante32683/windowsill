//! Which files a content search reads: the list from the index, minus names that can't hold text.
use crate::search::{self, Kind, Role, Search};
use anyhow::Result;
use scout_index_protocol as protocol;

/// One file to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub path: String,
    /// Unix seconds, when the index has a date.
    pub modified: Option<i64>,
}

/// A list of files, handed over a page at a time so the whole list is never held.
pub trait FileSource: Send {
    /// The next files, `None` after the last page. An empty page is not the end.
    fn next_page(&mut self) -> Result<Option<Vec<Listed>>>;
    /// How many files the source holds in all, once the first page has said.
    fn total(&self) -> Option<u64>;
}

/// A source's files minus those the search's date word or wildcard words drop (`Search::keeps`): the index can't
/// check either. Listed newest first, the list ends at the first file older than the date window, since every file
/// after it is older still.
pub struct Kept<S> {
    inner: S,
    search: Search,
    clock: crate::search::Clock,
    newest_first: bool,
    done: bool,
}

impl<S: FileSource> Kept<S> {
    pub fn new(inner: S, search: &Search, newest_first: bool) -> Self {
        Self {
            inner,
            search: search.clone(),
            clock: crate::search::Clock::local(),
            newest_first,
            done: false,
        }
    }

    fn filters(&self) -> bool {
        self.search.since.is_some() || !self.search.patterns.is_empty()
    }
}

impl<S: FileSource> FileSource for Kept<S> {
    fn next_page(&mut self) -> Result<Option<Vec<Listed>>> {
        if self.done {
            return Ok(None);
        }
        let Some(mut page) = self.inner.next_page()? else {
            return Ok(None);
        };
        if !self.filters() {
            return Ok(Some(page));
        }
        let modified = |file: &Listed| file.modified.and_then(|m| u64::try_from(m).ok());
        if self.newest_first
            && let Some(since) = self.search.since
        {
            let (from, _) = since.window(&self.clock);
            if page
                .iter()
                .any(|file| modified(file).is_some_and(|m| m < from))
            {
                self.done = true;
            }
        }
        page.retain(|file| self.search.keeps(&file.path, modified(file), &self.clock));
        Ok(Some(page))
    }

    /// The index's count is of its own matches, before this filter, so it is withheld when the filter applies.
    fn total(&self) -> Option<u64> {
        if self.filters() {
            None
        } else {
            self.inner.total()
        }
    }
}

/// A fixed list, for tests and for timing the readers without the index.
pub struct Fixed {
    pages: std::vec::IntoIter<Vec<Listed>>,
    total: u64,
}

impl Fixed {
    pub fn new(paths: impl IntoIterator<Item = String>, page_len: usize) -> Self {
        let all: Vec<Listed> = paths
            .into_iter()
            .map(|path| Listed {
                path,
                modified: None,
            })
            .collect();
        let total = all.len() as u64;
        let pages: Vec<Vec<Listed>> = all
            .chunks(page_len.max(1))
            .map(<[Listed]>::to_vec)
            .collect();
        Self {
            pages: pages.into_iter(),
            total,
        }
    }
}

impl FileSource for Fixed {
    fn next_page(&mut self) -> Result<Option<Vec<Listed>>> {
        Ok(self.pages.next())
    }

    fn total(&self) -> Option<u64> {
        Some(self.total)
    }
}

/// Extensions whose files are never text, so they are dropped from the list without being opened: opening is
/// the expensive step (the antivirus scans a file when it is opened), and on a desktop PC's Documents-like trees
/// these are most of the files. Anything not listed is opened and judged by its bytes (a NUL means binary).
/// PDF and Office files are here because their text is compressed inside them; reading it needs an extractor
/// per format (plan, "Which files").
pub const BINARY_EXTENSIONS: [&str; 134] = [
    // Images.
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "heic",
    "heif",
    "avif",
    "bmp",
    "tif",
    "tiff",
    "ico",
    "cur",
    "psd",
    "xcf",
    "raw",
    "cr2",
    "nef",
    "arw",
    "dng",
    "dds",
    "tga",
    "exr",
    // Video and audio.
    "mp4",
    "mov",
    "mkv",
    "webm",
    "avi",
    "m4v",
    "wmv",
    "flv",
    "mpg",
    "mpeg",
    "mp3",
    "wav",
    "flac",
    "ogg",
    "m4a",
    "aac",
    "opus",
    "wma",
    "mid",
    // Archives, packages, and disk images.
    "zip",
    "7z",
    "rar",
    "gz",
    "tgz",
    "bz2",
    "xz",
    "zst",
    "tar",
    "cab",
    "msi",
    "msix",
    "appx",
    "jar",
    "apk",
    "aab",
    "aar",
    "whl",
    "nupkg",
    "crate",
    "iso",
    "img",
    "vhd",
    "vhdx",
    "vdi",
    "vmdk",
    // Programs, libraries, and build output.
    "exe",
    "dll",
    "sys",
    "ocx",
    "com",
    "scr",
    "pdb",
    "ilk",
    "obj",
    "o",
    "a",
    "lib",
    "exp",
    "so",
    "dylib",
    "rlib",
    "rmeta",
    "class",
    "dex",
    "pyc",
    "pyo",
    "pyd",
    "wasm",
    "node",
    "bin",
    "dat",
    // Documents whose text is packed or encoded inside.
    "pdf",
    "doc",
    "docx",
    "xls",
    "xlsx",
    "ppt",
    "pptx",
    "odt",
    "ods",
    "odp",
    "epub",
    "mobi",
    // Fonts.
    "ttf",
    "otf",
    "woff",
    "woff2",
    "eot",
    // Databases, caches, and models.
    "db",
    "sqlite",
    "sqlite3",
    "mdb",
    "accdb",
    "pak",
    "cache",
    "idx",
    "pack",
    "safetensors",
    "gguf",
    "onnx",
    "pt",
    // CAD and 3D.
    "stl",
    "step",
    "stp",
    "f3d",
    "f3z",
    "sldprt",
    "sldasm",
    "blend",
    "fbx",
    "glb",
];

/// Whether `path`'s extension is in `BINARY_EXTENSIONS` (ASCII case-insensitive). A name with no dot, or one
/// that only starts with a dot (`.gitignore`), has no extension and is kept.
pub fn has_binary_extension(path: &str) -> bool {
    let name = path.rsplit('\\').next().unwrap_or(path);
    let Some((stem, extension)) = name.rsplit_once('.') else {
        return false;
    };
    !stem.is_empty()
        && BINARY_EXTENSIONS
            .iter()
            .any(|binary| binary.eq_ignore_ascii_case(extension))
}

/// The index request for a content search's files: files only (or the chip's extensions), every word as the
/// search has it, in `order`, `protocol::MAX_CAP` rows a page.
pub fn request(files: &Search, order: protocol::Order) -> protocol::Search {
    let kind = match files.kind {
        Some(Kind::Extensions(list)) => {
            protocol::Kind::Extensions(list.iter().map(|e| (*e).to_owned()).collect())
        }
        // `content::parse` refuses the folders chip; a caller that passes one anyway reads files.
        Some(Kind::Folders) | None => protocol::Kind::Files,
    };
    let terms = files
        .terms
        .iter()
        .map(|term| protocol::Term {
            role: match term.role {
                search::Role::Name => protocol::Role::Name,
                Role::Path => protocol::Role::Path,
                Role::Excluded => protocol::Role::Excluded,
            },
            text: term.text.clone(),
        })
        .collect();
    protocol::Search {
        wait_current: false,
        order,
        kind,
        cap: protocol::MAX_CAP,
        terms,
        size: files.size,
    }
}

#[cfg(windows)]
pub use index::IndexFiles;

#[cfg(windows)]
mod index {
    use super::*;
    use crate::content::message::{ListError, ListProblem};
    use protocol::{Client, ClientError, ErrorCode, PagedSearch};
    use std::time::Duration;

    /// How long one page may take. A late page repeats the scan and picks `skip + cap` ids (`serve.rs`,
    /// `write_results`); the slowest measured on a desktop PC's 3.4 million entries took well under a second.
    const PAGE_DEADLINE: Duration = Duration::from_secs(10);
    /// How long the first page waits for a complete answer. The service answers a client's first search before
    /// it has decided which folders that client may list, leaving undecided folders out and saying `CatchingUp`
    /// (index `serve/visible.rs`); its warm-up takes a second or two (1.1 to 1.7 s on a laptop, 2026-11-21).
    /// Later pages are offsets into the list, so a file the first page left out is never read: right after the
    /// service started, the first content search missed the newest file. A follower still behind says
    /// `CatchingUp` too, and also settles within seconds; past this wait the search goes on with what it has.
    const FIRST_PAGE_SETTLE: Duration = Duration::from_secs(4);
    /// The pause between asks for the first page while it settles. Each ask repeats the service's scan.
    const SETTLE_POLL: Duration = Duration::from_millis(250);

    /// The index service's matches for a search, through its paged search. Holds no connection between pages.
    pub struct IndexFiles {
        client: Client,
        page: PagedSearch,
        total: Option<u64>,
        done: bool,
    }

    impl IndexFiles {
        pub fn new(pipe_name: &str, search: protocol::Search) -> Self {
            Self {
                client: Client::new(pipe_name),
                page: PagedSearch { skip: 0, search },
                total: None,
                done: false,
            }
        }
    }

    impl FileSource for IndexFiles {
        fn next_page(&mut self) -> Result<Option<Vec<Listed>>> {
            if self.done {
                return Ok(None);
            }
            let first = self.page.skip == 0;
            let asked = std::time::Instant::now();
            let results = loop {
                let results = self
                    .client
                    .search_from(&self.page, PAGE_DEADLINE)
                    .map_err(|error| anyhow::Error::new(list_error(&error)))?;
                if !first || !settling(results.state, asked.elapsed()) {
                    break results;
                }
                std::thread::sleep(SETTLE_POLL);
            };
            self.total = Some(results.total);
            self.page.skip += results.rows.len() as u64;
            // An empty page with `more` set would never end; the service sends one only when a single path
            // is over the reply limit, which no real path is.
            self.done = !results.more || results.rows.is_empty();
            Ok(Some(
                results
                    .rows
                    .into_iter()
                    .filter(|row| !row.directory)
                    .map(|row| Listed {
                        path: row.path,
                        modified: row.modified,
                    })
                    .collect(),
            ))
        }

        fn total(&self) -> Option<u64> {
            self.total
        }
    }

    /// Whether the first page should be asked for again: the service said it isn't complete yet
    /// (`FIRST_PAGE_SETTLE`), and the wait isn't over.
    fn settling(state: protocol::State, waited: Duration) -> bool {
        state == protocol::State::CatchingUp && waited < FIRST_PAGE_SETTLE
    }

    /// How a failed page reads to the popup. A service from before `SEARCH_FROM` refuses kind 3 as a bad request
    /// ("unknown request kind 3", `protocol::kind::SEARCH_FROM`); the paged search sends nothing else it could
    /// refuse that way, since the same search is accepted as an ordinary request.
    fn list_error(error: &ClientError) -> ListError {
        use crate::index::Problem;
        let old_service =
            matches!(error, ClientError::Refused(reply) if reply.code == ErrorCode::BadRequest);
        let problem = if old_service {
            ListProblem::OldService
        } else {
            match crate::index::failure(error).problem {
                Problem::Unavailable | Problem::OtherVersion => ListProblem::Unavailable,
                Problem::Building => ListProblem::Building,
                Problem::TooSlow => ListProblem::TooSlow,
                Problem::Stale | Problem::Failed => ListProblem::Failed,
            }
        };
        let detail = match problem {
            ListProblem::OldService => {
                format!("{error} (content search needs an index service with paging)")
            }
            _ => error.to_string(),
        };
        ListError { problem, detail }
    }

    #[cfg(test)]
    #[test]
    fn only_an_incomplete_first_page_is_asked_again_and_only_for_a_while() {
        use protocol::State;
        assert!(settling(State::CatchingUp, Duration::ZERO));
        assert!(!settling(State::CatchingUp, FIRST_PAGE_SETTLE));
        for state in [State::Ready, State::Rebuilding, State::Stale] {
            assert!(!settling(state, Duration::ZERO));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_extensions_are_judged_by_the_last_dot_of_the_name() {
        for binary in [
            r"C:\a\photo.JPG",
            r"C:\a.b\setup.exe",
            r"C:\x\archive.tar.gz",
        ] {
            assert!(has_binary_extension(binary), "{binary}");
        }
        for kept in [
            r"C:\a\notes.txt",
            r"C:\a\Makefile",
            r"C:\a\.gitignore",
            r"C:\a.png\readme",
            r"C:\a\data.json",
        ] {
            assert!(!has_binary_extension(kept), "{kept}");
        }
    }

    #[test]
    fn the_list_names_no_extension_twice_and_only_lowercase() {
        let mut sorted = BINARY_EXTENSIONS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), BINARY_EXTENSIONS.len());
        assert!(
            BINARY_EXTENSIONS
                .iter()
                .all(|e| *e == e.to_ascii_lowercase())
        );
    }

    #[test]
    fn a_content_search_asks_the_index_for_files_or_the_chips_extensions() {
        let query = crate::content::parse("pdf dev -old > abc", false)
            .unwrap()
            .unwrap();
        let request = request(&query.files, protocol::Order::RecentFirst);
        assert_eq!(request.kind, protocol::Kind::Extensions(vec!["pdf".into()]));
        assert_eq!(request.cap, protocol::MAX_CAP);
        let roles: Vec<_> = request.terms.iter().map(|t| t.role).collect();
        assert_eq!(roles, [protocol::Role::Path, protocol::Role::Excluded]);
        let all = crate::content::parse("> abc", false).unwrap().unwrap();
        assert_eq!(request_kind(&all.files), protocol::Kind::Files);
    }

    fn request_kind(files: &Search) -> protocol::Kind {
        request(files, protocol::Order::Name).kind
    }

    #[test]
    fn a_fixed_source_pages_its_list() {
        let mut source = Fixed::new((0..5).map(|i| format!("f{i}")), 2);
        assert_eq!(source.total(), Some(5));
        let mut lens = Vec::new();
        while let Some(page) = source.next_page().unwrap() {
            lens.push(page.len());
        }
        assert_eq!(lens, [2, 2, 1]);
    }
}
