//! The server and the client together, each test on its own pipe name. Test pipes leave the owner to the
//! token's default (Administrators when elevated, the user when not) and the client trusts its own user too,
//! so the tests run elevated or not; `the_service_descriptor_gives_a_trusted_owner` checks the real one.
use super::*;
use crate::store::tests::sample;
use scout_index_protocol::{
    Client, ClientError, Kind, MAX_REPLY_BYTES, Order, Results, Term,
    os::{self as pipe_os, Pipe},
};
use std::time::{Duration, Instant};

/// The service's DACL without its owner, plus full control for this test's own user: making the second and
/// later instances needs `FILE_CREATE_PIPE_INSTANCE`, which only SYSTEM and Administrators have otherwise.
fn test_sddl() -> String {
    let me = pipe_os::current_user().unwrap();
    format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{me})(A;;0x12008b;;;AU)")
}

/// The sample store, plus three test hooks keyed on the first term's text.
struct Fixed {
    store: Store,
}

/// Term texts the test source treats specially.
const PANIC: &str = "please panic";
const SLOW: &str = "please be slow";
const BIG: &str = "please be big";
const SLOW_FOR: Duration = Duration::from_millis(1500);

impl Source for Fixed {
    fn search(
        &self,
        search: &Search,
        viewer: &Viewer<'_>,
        paging: Option<Paging<'_>>,
        frame: &mut Vec<u8>,
    ) -> Result<(), ErrorReply> {
        match search.terms.first().map(|t| t.text.as_str()) {
            Some(PANIC) => panic!("a test query panicked on purpose"),
            Some(SLOW) => std::thread::sleep(SLOW_FOR),
            Some(BIG) => {
                // About 8 MiB of 1 KiB paths: far more than the pipe buffers.
                let mut writer = ResultsWriter::new(frame, State::Ready, 0);
                let mut rows = 0u64;
                while writer.row(None, false, 1, |out| {
                    out.extend(std::iter::repeat_n(b'a', 1024))
                }) {
                    rows += 1;
                }
                writer.finish(rows, 0);
                return Ok(());
            }
            _ => {}
        }
        let view = viewer.view(&self.store, true);
        write_results(&self.store, search, &view, paging, State::Ready, 0, frame)
    }

    fn status(&self, _server: &ServerMemory, full: bool) -> String {
        format!(r#"{{"full":{full}}}"#)
    }
}

fn pipe_name(test: &str) -> String {
    format!(r"\\.\pipe\scout-index-test-{}-{test}", std::process::id())
}

fn start(test: &str, limits: Limits) -> (Server, String) {
    start_hiding(test, limits, &[])
}

/// Hides the entries of the sample's folders at these paths (and below); a path written with a leading `!`
/// fails its check instead. Held as the folders' references, which is what a check is given.
struct Hide {
    hidden: Vec<u64>,
    failing: Vec<u64>,
}

impl Hide {
    fn new(paths: &[String]) -> Self {
        let store = sample();
        let reference = |path: &str| {
            (0..store.folders.len())
                .find(|&s| {
                    store.folders[s] != crate::store::NONE
                        && store.full_path(store.folders[s]) == path
                })
                .map(|s| store.folder_reference[s])
                .unwrap_or_else(|| panic!("no folder {path} in the sample"))
        };
        Self {
            hidden: paths
                .iter()
                .filter(|p| !p.starts_with('!'))
                .map(|p| reference(p))
                .collect(),
            failing: paths
                .iter()
                .filter_map(|p| p.strip_prefix('!'))
                .map(reference)
                .collect(),
        }
    }
}

/// A folder of the sample whose access check `a_check_that_fails_hides_the_folder_and_is_logged_once` fails.
const CHECK_FAILS: &str = "C:\\Users\\ellis\\dev";

impl Access for Hide {
    fn may_list(&self, folder: Folder) -> Result<bool, String> {
        if self.failing.contains(&folder.reference) {
            return Err("the test fails this check".into());
        }
        Ok(!self.hidden.contains(&folder.reference))
    }
}

/// Lines the tests' servers logged.
static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn test_log(line: &str) {
    LOGGED.lock().unwrap().push(line.to_owned());
}

/// Each connection's client is the real pipe client's token (`ClientToken`, as the service takes it), with
/// access checks that hide `hidden`.
fn hiding(hidden: &[&str]) -> ClientMaker {
    let hidden: Vec<String> = hidden.iter().map(|s| s.to_string()).collect();
    Arc::new(move |pipe: &Pipe| {
        let token =
            crate::os::ClientToken::of_pipe_client(pipe.raw()).map_err(|e| e.to_string())?;
        let identity = token.identity().map_err(|e| e.to_string())?;
        Ok(super::Client {
            identity: identity.into(),
            admin: token.is_admin_account(),
            unshared: !token.shares_answers(),
            access: Arc::new(Hide::new(&hidden)),
        })
    })
}

fn start_hiding(test: &str, limits: Limits, hidden: &[&str]) -> (Server, String) {
    let name = pipe_name(test);
    let server = start_fixed(&name, &test_sddl(), limits, hiding(hidden)).unwrap();
    (server, name)
}

fn start_fixed(name: &str, sddl: &str, limits: Limits, clients: ClientMaker) -> Result<Server> {
    let source = Arc::new(Fixed { store: sample() });
    Server::start_with(name, sddl, source, limits, clients, test_log)
}

fn client(name: &str) -> Client {
    Client::trusting_own_user(name)
}

fn search(text: &str) -> Search {
    Search {
        wait_current: false,
        order: Order::Name,
        kind: Kind::Any,
        cap: 100,
        terms: vec![Term {
            role: Role::Name,
            text: text.into(),
        }],
        size: None,
    }
}

fn paths(results: &Results) -> Vec<&str> {
    results.rows.iter().map(|r| r.path.as_str()).collect()
}

/// A connection with no owner check and no framing help, for sending what a real client wouldn't.
fn raw(name: &str) -> Pipe {
    pipe_os::open(name, Instant::now() + crate::UNHURRIED).unwrap()
}

fn send(pipe: &mut Pipe, bytes: &[u8]) {
    pipe.write_all(bytes, Some(Instant::now() + crate::UNHURRIED), None)
        .unwrap();
}

fn frame(kind: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    protocol::write_frame(&mut out, kind, flags, payload).unwrap();
    out
}

fn search_frame(text: &str) -> Vec<u8> {
    let (flags, payload) = search(text).encode().unwrap();
    frame(kind::SEARCH, flags, &payload)
}

fn read_reply(pipe: &mut Pipe) -> (Header, Vec<u8>) {
    let deadline = Some(Instant::now() + crate::UNHURRIED);
    let mut head = [0u8; HEADER_BYTES];
    pipe.read_exact(&mut head, deadline, None).unwrap();
    let header = Header::from_bytes(&head).unwrap();
    let mut payload = vec![0u8; header.length as usize];
    pipe.read_exact(&mut payload, deadline, None).unwrap();
    (header, payload)
}

fn read_error(pipe: &mut Pipe) -> ErrorReply {
    let (header, payload) = read_reply(pipe);
    assert_eq!(header.kind, kind::ERROR);
    ErrorReply::decode(header.flags, &payload).unwrap()
}

/// Whether the server has closed this connection: reads end with `Closed` (after any bytes still buffered).
fn is_closed(pipe: &mut Pipe) -> bool {
    let deadline = Some(Instant::now() + crate::UNHURRIED);
    let mut scratch = [0u8; 4096];
    loop {
        match pipe.read_some(&mut scratch, deadline, None) {
            Ok(_) => continue,
            Err(pipe_os::IoError::Closed) => return true,
            Err(_) => return false,
        }
    }
}

#[test]
fn search_and_status_round_trip() {
    let (_server, name) = start("round-trip", Limits::default());
    let mut client = client(&name);
    let results = client.search(&search("readme"), crate::UNHURRIED).unwrap();
    assert_eq!(
        paths(&results),
        ["C:\\proj\\readme.MD", "C:\\Users\\README.md"]
    );
    assert_eq!(results.total, 2);
    assert!(!results.more);
    assert_eq!(results.state, State::Ready);
    assert_eq!(results.rows[1].name(), "README.md");
    assert!(!results.rows[1].directory);
    // The counts go to administrators only; this test's own account decides which reply it gets.
    let admin = crate::os::ClientToken::of_this_thread()
        .unwrap()
        .is_admin_account();
    assert_eq!(
        client.status(crate::UNHURRIED).unwrap(),
        format!(r#"{{"full":{admin}}}"#)
    );
}

#[test]
fn rows_match_the_stores_own_hits_and_a_root_is_named_by_its_path() {
    let store = sample();
    let (_server, name) = start("rows", Limits::default());
    let mut all = search("");
    all.terms.clear();
    let results = client(&name).search(&all, crate::UNHURRIED).unwrap();
    let hits = store
        .search(&to_query(&all), 100, query::Order::Name)
        .unwrap();
    assert_eq!(results.rows.len(), hits.hits.len());
    for (row, hit) in results.rows.iter().zip(&hits.hits) {
        assert_eq!(row.path, hit.path);
        assert_eq!(row.directory, hit.is_folder);
        assert_eq!(row.modified, hit.modified.map(|s| s as i64));
        if row.path.ends_with('\\') {
            assert_eq!(row.name(), row.path, "a root's name is its whole path");
        } else {
            assert_eq!(row.name(), hit.name);
        }
    }
    assert!(results.rows.iter().any(|r| r.path == "C:\\"));
    // Files only leaves out every folder.
    all.kind = Kind::Files;
    let files = client(&name).search(&all, crate::UNHURRIED).unwrap();
    assert!(!files.rows.is_empty() && files.rows.iter().all(|r| !r.directory));
}

/// A size range crosses the pipe and the index filters by it: the sample's files are 100 bytes, its folders
/// have no size.
#[test]
fn a_size_range_keeps_files_of_that_size() {
    let (_server, name) = start("size", Limits::default());
    let mut all = search("");
    all.terms.clear();
    let sized = |min, max| Search {
        size: Some(protocol::SizeRange { min, max }),
        ..all.clone()
    };
    let every = client(&name).search(&all, crate::UNHURRIED).unwrap();
    let files = every.rows.iter().filter(|r| !r.directory).count();
    let hundred = client(&name)
        .search(&sized(100, 100), crate::UNHURRIED)
        .unwrap();
    assert_eq!(hundred.rows.len(), files);
    assert!(files > 0 && hundred.rows.iter().all(|r| !r.directory));
    let none = client(&name)
        .search(&sized(0, 99), crate::UNHURRIED)
        .unwrap();
    assert_eq!((none.rows.len(), none.total), (0, 0));
}

#[test]
fn many_requests_share_one_connection() {
    let (_server, name) = start("many", Limits::default());
    let mut pipe = raw(&name);
    for _ in 0..20 {
        send(&mut pipe, &search_frame("readme"));
        let (header, payload) = read_reply(&mut pipe);
        assert_eq!(header.kind, kind::RESULTS);
        assert_eq!(Results::decode(header.flags, &payload).unwrap().total, 2);
        send(&mut pipe, &frame(kind::STATUS, 0, &[]));
        assert_eq!(read_reply(&mut pipe).0.kind, kind::STATUS_REPLY);
    }
}

#[test]
fn a_capped_reply_sets_more_and_agrees_with_a_larger_one() {
    let (_server, name) = start("capped", Limits::default());
    let mut client = client(&name);
    let mut all = search("");
    all.terms.clear();
    let full = client.search(&all, crate::UNHURRIED).unwrap();
    all.cap = 3;
    let capped = client.search(&all, crate::UNHURRIED).unwrap();
    assert!(capped.more && !full.more);
    assert_eq!(capped.total, full.total);
    assert_eq!(capped.rows, full.rows[..3]);
}

#[test]
fn pages_of_a_search_join_into_the_whole_set_and_only_the_last_clears_more() {
    let (_server, name) = start("pages", Limits::default());
    let mut client = client(&name);
    let mut all = search("");
    all.terms.clear();
    let full = client.search(&all, crate::UNHURRIED).unwrap();
    assert!(full.rows.len() > 4, "the sample needs a few pages' worth");
    all.cap = 2;
    let mut joined = Vec::new();
    loop {
        let page = protocol::PagedSearch {
            skip: joined.len() as u64,
            search: all.clone(),
        };
        let results = client.search_from(&page, crate::UNHURRIED).unwrap();
        assert_eq!(results.total, full.total);
        joined.extend(results.rows);
        assert_eq!(results.more, joined.len() < full.rows.len());
        if !results.more {
            break;
        }
    }
    assert_eq!(joined, full.rows);
    // Past the end: no rows, nothing more.
    let past = protocol::PagedSearch {
        skip: full.total + 5,
        search: all,
    };
    let results = client.search_from(&past, crate::UNHURRIED).unwrap();
    assert!(results.rows.is_empty() && !results.more);
}

#[test]
fn bad_requests_get_the_right_error_and_the_server_keeps_serving() {
    let (_server, name) = start("bad", Limits::default());
    // Over the request limit: TooLarge, payload unread, connection closed.
    let mut pipe = raw(&name);
    send(
        &mut pipe,
        &Header::new(kind::SEARCH, 0, MAX_REQUEST_BYTES + 1).to_bytes(),
    );
    assert_eq!(read_error(&mut pipe).code, ErrorCode::TooLarge);
    assert!(is_closed(&mut pipe));
    // Garbage payload, an unknown kind, a status with a payload: BadRequest, and the connection still works.
    let mut pipe = raw(&name);
    send(&mut pipe, &frame(kind::SEARCH, 0, &[0xff; 9]));
    assert_eq!(read_error(&mut pipe).code, ErrorCode::BadRequest);
    send(&mut pipe, &frame(77, 0, b"what"));
    assert_eq!(read_error(&mut pipe).code, ErrorCode::BadRequest);
    send(&mut pipe, &frame(kind::STATUS, 0, b"x"));
    assert_eq!(read_error(&mut pipe).code, ErrorCode::BadRequest);
    send(&mut pipe, &search_frame("readme"));
    assert_eq!(read_reply(&mut pipe).0.kind, kind::RESULTS);
    // Another version: UnsupportedVersion with the accepted range, then closed.
    let mut pipe = raw(&name);
    let mut other = Header::new(kind::STATUS, 0, 0);
    other.version = protocol::VERSION + 1;
    send(&mut pipe, &other.to_bytes());
    let error = read_error(&mut pipe);
    assert_eq!(error.code, ErrorCode::UnsupportedVersion);
    assert_eq!(error.versions, Some((protocol::VERSION, protocol::VERSION)));
    assert!(is_closed(&mut pipe));
    // Not this protocol at all: closed without a reply.
    let mut pipe = raw(&name);
    send(&mut pipe, b"GET / HTTP/1.1\r\n");
    assert!(is_closed(&mut pipe));
    assert_eq!(
        client(&name)
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
}

#[test]
fn a_client_that_never_reads_is_dropped_and_others_are_served_meanwhile() {
    // The write limit is long next to a search, so a loaded machine (a gate
    // building other crates) still answers the second client well inside it.
    const WRITE_LIMIT: Duration = Duration::from_millis(1500);
    let limits = Limits {
        write: WRITE_LIMIT,
        ..Limits::default()
    };
    let (_server, name) = start("no-reader", limits);
    let mut stuck = raw(&name);
    send(&mut stuck, &search_frame(BIG));
    // While that reply sits unread, another client is answered without
    // waiting for the stuck write to give up.
    let start = Instant::now();
    assert_eq!(
        client(&name)
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
    let answered = start.elapsed();
    // clock: a server that waited for the stuck write would answer only once it gave up, at WRITE_LIMIT.
    assert!(answered < WRITE_LIMIT, "{answered:?}");
    std::thread::sleep(WRITE_LIMIT * 2 - answered);
    // The server gave up on the write and disconnected: the reply ends early.
    let mut read = 0usize;
    let mut scratch = vec![0u8; 1 << 16];
    let ended = loop {
        match stuck.read_some(&mut scratch, Some(Instant::now() + crate::UNHURRIED), None) {
            Ok(n) => read += n,
            Err(e) => break e,
        }
    };
    assert!(matches!(ended, pipe_os::IoError::Closed), "{ended}");
    assert!(read < MAX_REPLY_BYTES as usize, "read {read} bytes");
}

#[test]
fn a_half_sent_request_times_out() {
    let limits = Limits {
        first_request: Duration::from_millis(300),
        read: Duration::from_millis(300),
        ..Limits::default()
    };
    let (_server, name) = start("half", limits);
    // The first request: header and part of the payload, then nothing.
    let mut pipe = raw(&name);
    let whole = search_frame("readme");
    let start = Instant::now();
    send(&mut pipe, &whole[..HEADER_BYTES + 3]);
    assert!(is_closed(&mut pipe));
    assert!(start.elapsed() >= Duration::from_millis(250));
    // A later request: one whole, then half of the next.
    let mut pipe = raw(&name);
    send(&mut pipe, &whole);
    read_reply(&mut pipe);
    let start = Instant::now();
    send(&mut pipe, &whole[..HEADER_BYTES + 3]);
    assert!(is_closed(&mut pipe));
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(250) && waited < crate::UNHURRIED,
        "{waited:?}"
    );
}

#[test]
fn a_silent_connection_loses_its_instance_after_the_first_request_deadline() {
    let limits = Limits {
        instances: 1,
        first_request: Duration::from_millis(300),
        ..Limits::default()
    };
    let (_server, name) = start("silent", limits);
    let mut silent = raw(&name);
    let start = Instant::now();
    assert_eq!(
        client(&name)
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
    assert!(start.elapsed() >= Duration::from_millis(250));
    assert!(is_closed(&mut silent));
}

#[test]
fn the_ninth_connection_waits_and_is_served_when_one_frees() {
    let limits = Limits {
        per_user: MAX_INSTANCES,
        first_request: Duration::from_secs(10),
        idle: Duration::from_secs(10),
        ..Limits::default()
    };
    let (_server, name) = start("ninth", limits);
    let mut held: Vec<Pipe> = (0..MAX_INSTANCES).map(|_| raw(&name)).collect();
    for pipe in &mut held {
        send(pipe, &frame(kind::STATUS, 0, &[]));
        read_reply(pipe);
    }
    let waiting_name = name.clone();
    let waiter = std::thread::spawn(move || {
        let results = client(&waiting_name).search(&search("readme"), crate::UNHURRIED);
        (results.map(|r| r.total), Instant::now())
    });
    std::thread::sleep(Duration::from_millis(300));
    // Answered only once a connection frees; instants, not a duration timed inside a thread a loaded
    // machine may start late.
    let released = Instant::now();
    held.remove(0);
    let (total, answered) = waiter.join().unwrap();
    assert_eq!(total.unwrap(), 2);
    assert!(answered >= released, "answered before a connection freed");
}

#[test]
fn a_user_past_its_instances_gets_busy_and_the_client_retries() {
    let limits = Limits {
        instances: 4,
        per_user: 2,
        first_request: Duration::from_secs(10),
        idle: Duration::from_secs(10),
        ..Limits::default()
    };
    let (_server, name) = start("busy", limits);
    let mut held: Vec<Pipe> = (0..2).map(|_| raw(&name)).collect();
    for pipe in &mut held {
        send(pipe, &frame(kind::STATUS, 0, &[]));
        read_reply(pipe);
    }
    let mut third = raw(&name);
    assert_eq!(read_error(&mut third).code, ErrorCode::Busy);
    drop(third);
    let waiting_name = name.clone();
    let waiter = std::thread::spawn(move || {
        let results = client(&waiting_name).search(&search("readme"), crate::UNHURRIED);
        (results.map(|r| r.total), Instant::now())
    });
    std::thread::sleep(Duration::from_millis(300));
    // The client keeps retrying Busy and is answered only once a seat frees.
    // Comparing instants, not a duration measured inside the thread, holds
    // however late a loaded machine starts the thread.
    let released = Instant::now();
    held.remove(0);
    let (total, answered) = waiter.join().unwrap();
    assert_eq!(total.unwrap(), 2);
    assert!(answered >= released, "answered before the seat was freed");
}

#[test]
fn seats_count_per_user_and_free_on_drop() {
    let seats = Seats::new(2);
    let a1 = seats.take("A").unwrap();
    let _a2 = seats.take("A").unwrap();
    assert!(seats.take("A").is_none());
    let _b = seats.take("B").unwrap();
    drop(a1);
    assert!(seats.take("A").is_some());
}

/// Review (index stage 3), High: a client whose user couldn't be read got a share of its own under `?`.
#[test]
fn a_client_whose_user_cant_be_read_is_refused_and_takes_no_seat() {
    let seats = Seats::new(1);
    let refused = admit(&seats, None).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unavailable);
    assert!(seats.held.lock().unwrap().is_empty());
    let _a = admit(&seats, Some("A")).unwrap();
    assert_eq!(admit(&seats, Some("A")).unwrap_err().code, ErrorCode::Busy);
    assert_eq!(
        admit(&seats, None).unwrap_err().code,
        ErrorCode::Unavailable
    );
}

#[test]
fn a_second_server_on_the_same_name_fails_to_start() {
    let (_server, name) = start("twice", Limits::default());
    assert!(start_fixed(&name, &test_sddl(), Limits::default(), hiding(&[])).is_err());
}

#[test]
fn the_client_refuses_a_pipe_whose_owner_isnt_trusted() {
    let me = pipe_os::current_user().unwrap();
    // What a standard user's pipe looks like: owned by that user.
    let sddl = format!("O:{me}D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{me})");
    let name = pipe_name("untrusted");
    let _server = start_fixed(&name, &sddl, Limits::default(), hiding(&[])).unwrap();
    match Client::new(&name).search(&search("readme"), crate::UNHURRIED) {
        Err(ClientError::Untrusted { owner }) => assert_eq!(owner, me),
        other => panic!("expected Untrusted, got {other:?}"),
    }
}

#[test]
fn the_service_descriptor_gives_a_trusted_owner() {
    let name = pipe_name("service-sddl");
    let source = Arc::new(Fixed { store: sample() });
    let server = match Server::start(&name, source, Limits::default(), test_log) {
        Ok(server) => server,
        // Only LocalSystem and elevated administrators may make SYSTEM the owner (ERROR_INVALID_OWNER, 1307).
        Err(e) if format!("{e:?}").contains("0x8007051B") => {
            eprintln!("skipped: setting a SYSTEM owner needs an elevated process");
            return;
        }
        Err(e) => panic!("{e:?}"),
    };
    // The service's own client maker answers: the token was taken and the checks ran. What they show of the
    // sample is meaningless (its file references are made up, so they name nothing or other folders on C:).
    Client::new(&name)
        .search(&search("readme"), crate::UNHURRIED)
        .unwrap();
    server.stop();
}

#[test]
fn the_client_deadline_fires_against_a_server_that_never_answers() {
    let (_server, name) = start("deadline", Limits::default());
    let start = Instant::now();
    let deadline = Duration::from_millis(300);
    let result = client(&name).search(&search(SLOW), deadline);
    let waited = start.elapsed();
    // A client that ignored its deadline would get the answer at SLOW_FOR, not a timeout.
    assert!(matches!(result, Err(ClientError::Timeout)), "{result:?}");
    assert!(
        waited >= deadline && waited < crate::UNHURRIED,
        "{waited:?}"
    );
}

#[test]
fn the_client_reconnects_once_after_the_server_restarts() {
    let (server, name) = start("restart", Limits::default());
    let mut client = client(&name);
    assert_eq!(
        client
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
    server.stop();
    let _server = start_fixed(&name, &test_sddl(), Limits::default(), hiding(&[])).unwrap();
    // The same client, which connects afresh for each call, doesn't notice the restart.
    assert_eq!(
        client
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
}

#[test]
fn more_clients_than_a_users_instances_all_get_answers_under_steady_load() {
    // Ten clients of one user against six instances for that user, asking without pause for longer than one
    // call's deadline: a client that kept its connection would hold its instance all along, and the other
    // four would time out on every call and answer none. So each client must be answered, and no call may fail
    // any other way; a lone call past the 500 ms deadline is the loaded machine (1 in about 1,800 calls in one
    // of seven runs at `--test-threads 64` on a laptop, 2026-11-27), not that bug.
    const CLIENTS: usize = PER_USER_INSTANCES + 4;
    const DEADLINE: Duration = Duration::from_millis(500);
    const RUN: Duration = Duration::from_millis(1500);
    let (_server, name) = start("steady", Limits::default());
    let threads: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let name = name.clone();
            std::thread::spawn(move || {
                let mut client = client(&name);
                let start = Instant::now();
                let (mut answered, mut timed_out, mut failed) = (0, 0, Vec::new());
                // clock: a fixed-length run that must outlast DEADLINE, not a wait.
                while start.elapsed() < RUN {
                    match client.search(&search("readme"), DEADLINE) {
                        Ok(_) => answered += 1,
                        Err(ClientError::Timeout) => timed_out += 1,
                        Err(e) => failed.push(format!("{e:?}")),
                    }
                }
                (answered, timed_out, failed)
            })
        })
        .collect();
    for t in threads {
        let (answered, timed_out, failed) = t.join().unwrap();
        assert!(
            answered > 0 && failed.is_empty(),
            "{answered} answered, {timed_out} timed out, {} failed: {failed:?}",
            failed.len()
        );
    }
}

#[test]
fn a_panicking_query_gets_internal_and_the_server_lives() {
    let (_server, name) = start("panic", Limits::default());
    let mut client = client(&name);
    match client.search(&search(PANIC), crate::UNHURRIED) {
        Err(ClientError::Refused(e)) => assert_eq!(e.code, ErrorCode::Internal),
        other => panic!("expected Internal, got {other:?}"),
    }
    // The same client keeps working (it opens a new connection per call).
    assert_eq!(
        client
            .search(&search("readme"), crate::UNHURRIED)
            .unwrap()
            .total,
        2
    );
}

#[test]
fn a_folder_the_client_may_not_list_hides_its_entries_from_rows_and_the_total() {
    let (_server, name) = start_hiding("hidden", Limits::default(), &["C:\\Users"]);
    let mut client = client(&name);
    let results = client.search(&search("readme"), crate::UNHURRIED).unwrap();
    assert_eq!(paths(&results), ["C:\\proj\\readme.MD"]);
    assert_eq!(results.total, 1);
    // The folder itself still shows by name (its parent, the root, may be listed); nothing below it does,
    // however deep.
    let users = client.search(&search("users"), crate::UNHURRIED).unwrap();
    assert_eq!(paths(&users), ["C:\\Users"]);
    let mut all = search("");
    all.terms.clear();
    let every = client.search(&all, crate::UNHURRIED).unwrap();
    assert!(
        every
            .rows
            .iter()
            .all(|r| !r.path.starts_with("C:\\Users\\")),
        "{:?}",
        paths(&every)
    );
    assert_eq!(every.total, every.rows.len() as u64);
}

#[test]
fn a_hidden_folder_never_takes_a_place_in_a_capped_reply() {
    let (_server, name) = start_hiding("hidden-cap", Limits::default(), &["C:\\proj"]);
    let mut client = client(&name);
    let mut one = search("readme");
    one.cap = 1;
    // `C:\proj\readme.MD` sorts first but is hidden, so the one row is the shown match.
    let results = client.search(&one, crate::UNHURRIED).unwrap();
    assert_eq!(paths(&results), ["C:\\Users\\README.md"]);
    assert_eq!(results.total, 1);
    assert!(!results.more);
}

#[test]
fn a_check_that_fails_hides_the_folder_and_is_logged_once() {
    let failing = format!("!{CHECK_FAILS}");
    let (_server, name) = start_hiding("check-fails", Limits::default(), &[&failing]);
    let mut client = client(&name);
    let before = LOGGED.lock().unwrap().len();
    let mut all = search("");
    all.terms.clear();
    for _ in 0..2 {
        let every = client.search(&all, crate::UNHURRIED).unwrap();
        let below = format!("{CHECK_FAILS}\\");
        assert!(every.rows.iter().all(|r| !r.path.starts_with(&below)));
        assert!(every.rows.iter().any(|r| r.path == CHECK_FAILS));
    }
    let logged: Vec<String> = LOGGED.lock().unwrap()[before..]
        .iter()
        .filter(|l| l.contains("its access check failed"))
        .cloned()
        .collect();
    // Only this test fails checks, and its client's decisions log the first failure alone.
    assert_eq!(logged.len(), 1, "{logged:?}");
}

#[test]
fn a_connection_whose_client_cant_be_identified_gets_no_results() {
    let name = pipe_name("no-token");
    let refuse: ClientMaker = Arc::new(|_: &Pipe| Err("no token for this test".into()));
    let _server = start_fixed(&name, &test_sddl(), Limits::default(), refuse).unwrap();
    let mut client = client(&name);
    match client.search(&search("readme"), crate::UNHURRIED) {
        Err(ClientError::Refused(e)) => assert_eq!(e.code, ErrorCode::Unavailable),
        other => panic!("expected Unavailable, got {other:?}"),
    }
    // Status names no files, so it still answers, without the counts.
    assert_eq!(
        client.status(crate::UNHURRIED).unwrap(),
        r#"{"full":false}"#
    );
}

#[test]
fn pages_show_only_what_the_client_may_list() {
    let (_server, name) = start_hiding("hidden-pages", Limits::default(), &["C:\\Users"]);
    let mut client = client(&name);
    let mut all = search("");
    all.terms.clear();
    let whole = client.search(&all, crate::UNHURRIED).unwrap();
    let mut joined = Vec::new();
    loop {
        let page = PagedSearch {
            search: Search {
                cap: 2,
                ..all.clone()
            },
            skip: joined.len() as u64,
        };
        let results = client.search_from(&page, crate::UNHURRIED).unwrap();
        assert_eq!(results.total, whole.total);
        joined.extend(results.rows.into_iter().map(|r| r.path));
        if !results.more {
            break;
        }
    }
    assert_eq!(joined, paths(&whole));
}
