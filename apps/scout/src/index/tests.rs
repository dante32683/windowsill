use super::*;
use crate::search::parse_search;

/// A backend that answers every search the same way, counting its calls.
struct Fake {
    answer: Box<dyn Fn() -> Result<Pool> + Send + Sync>,
    calls: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for Fake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Fake")
    }
}

impl Fake {
    fn new(answer: impl Fn() -> Result<Pool> + Send + Sync + 'static) -> Self {
        Self {
            answer: Box::new(answer),
            calls: Default::default(),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl FileIndex for Fake {
    fn search(&self, _: &Search, _: u32, _: Order) -> Result<Pool> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (self.answer)()
    }
}

fn one(path: &str, note: Option<Note>) -> Result<Pool> {
    Ok(Pool {
        files: vec![Candidate {
            path: path.into(),
            name: path.rsplit('\\').next().unwrap().into(),
            modified: None,
            attributes: 0,
            run_count: 0,
        }],
        total: 1,
        note,
    })
}

fn failing(problem: Problem) -> Fake {
    Fake::new(move || {
        Err(IndexFailure {
            problem,
            detail: format!("{problem:?} detail"),
        }
        .into())
    })
}

fn everything() -> Fake {
    Fake::new(|| one(r"C:\from\everything.txt", None))
}

fn trial(native: &Fake, everything: &Fake) -> Result<Pool> {
    trial_search(native, everything, &parse_search("notes"), 100, Order::Name)
}

#[test]
fn the_trial_uses_native_answers_unless_they_are_flagged_stale() {
    for (note, kept) in [
        (None, None),
        (Some(Note::Rebuilding), Some(Note::Rebuilding)),
    ] {
        let native = Fake::new(move || one(r"C:\from\native.txt", note.clone()));
        let fallback = everything();
        let pool = trial(&native, &fallback).unwrap();
        assert_eq!(pool.files[0].path, r"C:\from\native.txt");
        assert_eq!(pool.note, kept);
        assert_eq!(fallback.calls(), 0);
    }
    let native = Fake::new(|| one(r"C:\from\native.txt", Some(Note::MayBeStale)));
    let fallback = everything();
    let pool = trial(&native, &fallback).unwrap();
    assert_eq!(pool.files[0].path, r"C:\from\everything.txt");
    let Some(Note::UsingEverything(failure)) = &pool.note else {
        panic!("{:?}", pool.note)
    };
    assert_eq!(failure.problem, Problem::Stale);
    assert_eq!(
        pool.note.unwrap().to_string(),
        "Using Everything: index may be out of date"
    );
}

#[test]
fn the_trial_falls_back_on_every_failure_and_says_which() {
    for (problem, slot) in [
        (Problem::Unavailable, "Using Everything: index unavailable"),
        (Problem::Building, "Using Everything: index is building"),
        (
            Problem::OtherVersion,
            "Using Everything: index service is a different version",
        ),
        (
            Problem::TooSlow,
            "Using Everything: index didn't answer in time",
        ),
        (Problem::Failed, "Using Everything: index search failed"),
    ] {
        let native = failing(problem);
        let fallback = everything();
        let pool = trial(&native, &fallback).unwrap();
        assert_eq!(pool.files[0].path, r"C:\from\everything.txt");
        let note = pool.note.unwrap();
        assert_eq!(note.to_string(), slot);
        assert_eq!(note.log_line(), format!("{slot} ({problem:?} detail)"));
        assert_eq!((native.calls(), fallback.calls()), (1, 1));
    }
    // An error that isn't an IndexFailure still falls back, as a failed search.
    let native = Fake::new(|| Err(anyhow::anyhow!("something else")));
    let pool = trial(&native, &everything()).unwrap();
    assert_eq!(
        pool.note,
        Some(Note::UsingEverything(IndexFailure {
            problem: Problem::Failed,
            detail: "something else".into()
        }))
    );
}

#[test]
fn when_both_fail_the_trial_reports_everythings_error() {
    let native = failing(Problem::Unavailable);
    let broken = Fake::new(|| Err(everything::SearchFailure::Unavailable.into()));
    let error = trial(&native, &broken).unwrap_err();
    assert!(error.downcast_ref::<everything::SearchFailure>().is_some());
}

#[test]
fn native_failures_word_the_status_slot() {
    for (problem, slot) in [
        (Problem::Unavailable, "Index unavailable"),
        (Problem::Building, "Index is building"),
        (
            Problem::OtherVersion,
            "Index service is a different version",
        ),
        (Problem::Stale, "Index may be out of date"),
        (Problem::TooSlow, "Search is taking too long"),
        (Problem::Failed, "Couldn't search files"),
    ] {
        let failure = IndexFailure {
            problem,
            detail: String::new(),
        };
        assert_eq!(failure.to_string(), slot);
    }
    assert_eq!(Note::Rebuilding.to_string(), "Index is rebuilding");
    assert_eq!(Note::MayBeStale.to_string(), "Index may be out of date");
}

#[test]
fn rows_become_candidates() {
    let row = |path: &str, name_start, modified, directory| protocol::Row {
        modified,
        directory,
        path: path.into(),
        name_start,
    };
    let results = protocol::Results {
        more: true,
        state: protocol::State::Rebuilding,
        lag_ms: 0,
        total: u64::MAX,
        rows: vec![
            row(r"C:\", 0, None, true),
            row(r"C:\Users\notes.txt", 9, Some(1_700_000_000), false),
            row(r"C:\old", 3, Some(-5), true),
        ],
    };
    let pool = pool(results);
    assert_eq!(pool.total, u32::MAX);
    assert_eq!(pool.note, Some(Note::Rebuilding));
    let got: Vec<_> = pool
        .files
        .iter()
        .map(|c| (c.path.as_str(), c.name.as_str(), c.modified, c.attributes))
        .collect();
    assert_eq!(
        got,
        [
            (r"C:\", r"C:\", None, DIRECTORY_ATTRIBUTE),
            (r"C:\Users\notes.txt", "notes.txt", Some(1_700_000_000), 0),
            (r"C:\old", "old", None, DIRECTORY_ATTRIBUTE),
        ]
    );
    for (state, note) in [
        (protocol::State::Ready, None),
        (protocol::State::CatchingUp, None),
        (protocol::State::Stale, Some(Note::MayBeStale)),
    ] {
        let results = protocol::Results {
            more: false,
            state,
            lag_ms: 0,
            total: 0,
            rows: vec![],
        };
        assert_eq!(super::pool(results).note, note);
    }
}

#[test]
fn searches_become_requests() {
    let request = request(&parse_search("pdf work -draft notes"), 500, Order::Name);
    assert_eq!(request.kind, protocol::Kind::Extensions(vec!["pdf".into()]));
    assert_eq!(request.order, protocol::Order::Name);
    assert_eq!(request.cap, 500);
    assert!(!request.wait_current);
    let terms: Vec<_> = request
        .terms
        .iter()
        .map(|t| (t.role, t.text.as_str()))
        .collect();
    assert_eq!(
        terms,
        [
            (protocol::Role::Path, "work"),
            (protocol::Role::Excluded, "draft"),
            (protocol::Role::Name, "notes"),
        ]
    );
    let folders = super::request(&parse_search("folder src"), 1, Order::RecentFirst);
    assert_eq!(folders.kind, protocol::Kind::Folders);
    assert_eq!(folders.order, protocol::Order::RecentFirst);
    assert_eq!(
        super::request(&parse_search("x"), 1, Order::Name).kind,
        protocol::Kind::Any
    );
    // The code chip, the longest, fits the protocol's limit.
    let code = super::request(&parse_search("code x"), 1, Order::Name);
    let protocol::Kind::Extensions(list) = code.kind else {
        panic!()
    };
    assert!(list.len() <= protocol::MAX_EXTENSIONS);
}

#[test]
fn files_words_take_roles_by_position() {
    let words: Vec<String> = ["lathe", "src/app", "config"]
        .iter()
        .map(|w| w.to_string())
        .collect();
    let request = files_request(&[], &words, protocol::Kind::Files, 4000, true);
    let terms: Vec<_> = request
        .terms
        .iter()
        .map(|t| (t.role, t.text.as_str()))
        .collect();
    assert_eq!(
        terms,
        [
            (protocol::Role::Path, "lathe"),
            (protocol::Role::Path, r"src\app"),
            (protocol::Role::Name, "config"),
        ]
    );
    assert_eq!(request.kind, protocol::Kind::Files);
    assert_eq!((request.cap, request.wait_current), (4000, true));
    assert_eq!(request.order, protocol::Order::Name);
}

#[test]
fn files_in_words_alone_ask_for_no_name() {
    let inside = vec!["lathe".to_string()];
    let request = files_request(&inside, &[], protocol::Kind::Files, 10, false);
    assert_eq!(request.terms.len(), 1);
    assert_eq!(request.terms[0].role, protocol::Role::Path);
    assert_eq!(request.terms[0].text, "lathe");
}

#[test]
fn backend_names() {
    assert_eq!(Backend::parse("everything"), Some(Backend::Everything));
    assert_eq!(Backend::parse("trial"), Some(Backend::Trial));
    assert_eq!(Backend::parse("native"), Some(Backend::Native));
    assert_eq!(Backend::parse("Native"), None);
    for backend in [Backend::Everything, Backend::Trial, Backend::Native] {
        assert_eq!(Backend::from_u8(backend.to_u8()), backend);
    }
}

#[cfg(windows)]
#[test]
fn client_errors_map_to_the_failure_table() {
    use protocol::{ClientError, ErrorCode, ErrorReply};
    let refused = |code, message: &str| ClientError::Refused(ErrorReply::new(code, message));
    for (error, problem) in [
        (ClientError::NotRunning, Problem::Unavailable),
        (
            ClientError::Untrusted {
                owner: "S-1-5-21-1".into(),
            },
            Problem::Unavailable,
        ),
        (
            ClientError::OtherVersion { server: 9 },
            Problem::OtherVersion,
        ),
        (ClientError::Timeout, Problem::TooSlow),
        (
            refused(ErrorCode::Unavailable, protocol::BUILDING_MESSAGE),
            Problem::Building,
        ),
        (
            refused(ErrorCode::Unavailable, "C: can't be indexed: access denied"),
            Problem::Unavailable,
        ),
        (
            refused(ErrorCode::BadRequest, "too many terms"),
            Problem::Failed,
        ),
        (refused(ErrorCode::Internal, "panicked"), Problem::Failed),
        (ClientError::Broken("pipe closed".into()), Problem::Failed),
    ] {
        assert_eq!(failure(&error).problem, problem, "{error}");
    }
    let untrusted = failure(&ClientError::Untrusted {
        owner: "S-1-5-21-1".into(),
    });
    assert!(
        untrusted.detail.starts_with("security: "),
        "{}",
        untrusted.detail
    );
}

#[cfg(windows)]
#[test]
fn the_switch_answers_with_the_backend_last_set() {
    let switch = Switch::new(Backend::Trial);
    assert_eq!(switch.backend(), Backend::Trial);
    switch.set(Backend::Native);
    assert_eq!(switch.backend(), Backend::Native);
}

#[test]
fn a_single_pool_and_the_first_page_are_different_requests() {
    #[derive(Debug)]
    struct Route;
    impl FileIndex for Route {
        fn search(&self, _: &Search, _: u32, _: Order) -> Result<Pool> {
            one("bounded", None)
        }
        fn search_from(&self, _: &Search, skip: u32, _: u32, _: Order) -> Result<Pool> {
            one(&format!("page-{skip}"), None)
        }
    }
    let search = parse_search("readme");
    let single = trial_search(&Route, &Route, &search, 1, Order::Name).unwrap();
    assert_eq!(single.files[0].path, "bounded");
    for skip in [0, 1] {
        let page = trial_search_from(&Route, &Route, &search, skip, 1, Order::Name).unwrap();
        assert_eq!(page.files[0].path, format!("page-{skip}"));
    }
    #[derive(Debug)]
    struct Down;
    impl FileIndex for Down {
        fn search(&self, search: &Search, cap: u32, order: Order) -> Result<Pool> {
            failing(Problem::Unavailable).search(search, cap, order)
        }
        fn search_from(&self, search: &Search, _: u32, cap: u32, order: Order) -> Result<Pool> {
            self.search(search, cap, order)
        }
    }
    let down = Down;
    let single = trial_search(&down, &Route, &search, 1, Order::Name).unwrap();
    let page = trial_search_from(&down, &Route, &search, 2, 1, Order::Name).unwrap();
    assert_eq!(single.files[0].path, "bounded");
    assert_eq!(page.files[0].path, "page-2");
    for answer in [single, page] {
        assert!(matches!(
            answer.note,
            Some(Note::UsingEverything(IndexFailure {
                problem: Problem::Unavailable,
                ..
            }))
        ));
    }
}
