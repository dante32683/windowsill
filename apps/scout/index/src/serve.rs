//! The pipe server: answers `scout-index-protocol` requests from a `Source` (plan.md stage 3, "The protocol"
//! and "Cancellation"). One thread per pipe instance loops connect, serve, disconnect; there is no async runtime.
//! A connection must earn its instance quickly and keep earning it (the deadlines in `Limits`), at most
//! `QUERY_SLOTS` queries run at once whatever the instance count, and one user SID may hold at most
//! `PER_USER_INSTANCES` instances, so another local account can't shut Scout out; a connection whose user can't
//! be read is refused (`admit`).
//!
//! The server never opens anything a client names: requests are search and status only. Each connection's
//! searches show only what its client's user may list (`visible.rs`): on the first search the server
//! impersonates the client just long enough to copy its identification token (`pipe::client`), and a
//! connection whose token can't be had gets an error instead of results. The service wraps `follow::Live` in a
//! `Source`; tests serve a fixed `Store`.
use crate::{
    query::{self, Query},
    store::{NONE, Store},
};
use anyhow::{Context, Result};
use pages::{PageCache, Paging};
use scout_index_protocol::{
    self as protocol, ErrorCode, ErrorReply, HEADER_BYTES, Header, MAX_REQUEST_BYTES,
    MAX_STATUS_BYTES, PagedSearch, ResultsWriter, Role, Search, State, kind,
    os::{Event, IoError, Pipe},
};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub mod live;
pub mod pages;
pub mod pipe;
#[cfg(test)]
mod tests;
pub mod visible;

pub use pipe::PIPE_SDDL;
pub use visible::{Access, Client, Folder, View, Visibility};

/// Pipe instances, so a few clients can be served while others wait in `WaitNamedPipeW`. Scout, `ff`, and
/// agents send one request at a time each; eight covers them with room for `status` calls.
pub const MAX_INSTANCES: usize = 8;
/// A new connection must deliver its whole first request within this, or lose its instance (plan.md,
/// admission): a real client sends it at once.
pub const FIRST_REQUEST_DEADLINE: Duration = Duration::from_secs(1);
/// The next request on a kept connection must start within this of the last reply. Not longer: a local
/// reconnect costs tens of microseconds, so holding an instance idle buys a client nothing.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// A header must be followed by its whole payload within this.
pub const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// A reply must be taken by the client within this, or it is disconnected.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Queries running at once, so eight connections can't multiply query memory or CPU: one query already uses
/// every core (`query.rs`). Status requests take no slot.
pub const QUERY_SLOTS: usize = 2;
/// Instances one user SID may hold at once, leaving two for anyone else.
pub const PER_USER_INSTANCES: usize = 6;
/// After an error that closes the connection, how long to wait for the client to read it and hang up before
/// disconnecting: `DisconnectNamedPipe` drops whatever the client hasn't read yet.
const CLOSING_LINGER: Duration = Duration::from_millis(250);
/// Reply buffers are kept between requests, but not past this. Narrow searches reuse their buffer; a broad
/// 10,000-row reply (about 1 MiB) is over it and gives its memory back.
const KEEP_REPLY_BYTES: usize = 256 << 10;
/// How long an instance thread rests after an unexpected connect failure, so a persistent one can't spin.
const CONNECT_RETRY: Duration = Duration::from_millis(50);

/// What the server answers from.
pub trait Source: Send + Sync {
    /// Answer a search by writing a whole results frame into `frame` (`write_results` does it for a store,
    /// showing only what `viewer`'s client may see), or say why there is no answer (`Unavailable` while the
    /// first build runs). `paging` is None for a plain search and says where a paged search's page starts
    /// (`pages.rs`).
    fn search(
        &self,
        search: &Search,
        viewer: &Viewer<'_>,
        paging: Option<Paging<'_>>,
        frame: &mut Vec<u8>,
    ) -> Result<(), ErrorReply>;
    /// The status reply's JSON, at most `MAX_STATUS_BYTES`, with what the server itself holds (`server`). With
    /// `full` false (a client that isn't an administrator, or one that can't be identified) it carries only
    /// each volume's state and lag: counts and change statistics would show activity in folders the client
    /// can't list.
    fn status(&self, server: &ServerMemory, full: bool) -> String;
}

/// The heap bytes the pipe server holds between requests, for the status reply's memory parts.
#[derive(Clone, Copy, Debug, Default)]
pub struct ServerMemory {
    /// The paged searches' kept id lists (`pages.rs`).
    pub page_lists: usize,
    /// The reply buffers the instances keep for their next request (at most `KEEP_REPLY_BYTES` each).
    pub reply_buffers: usize,
    /// The kept clients' folder decisions (`visible.rs`).
    pub visibility: usize,
}

/// Who is asking: the connection's client and the decisions kept for it.
pub struct Viewer<'a> {
    pub visibility: &'a Visibility,
    pub client: &'a Client,
}

impl<'a> Viewer<'a> {
    /// What the client may see of `store`; `ids_current` as in `Visibility::view`.
    pub fn view(&self, store: &'a Store, ids_current: bool) -> View<'a> {
        self.visibility.view(self.client, store, ids_current)
    }
}

/// Makes the `Client` for a connection on its first search; the service's takes the pipe client's token
/// (`pipe::client`), and tests inject their own access checks.
pub type ClientMaker = Arc<dyn Fn(&Pipe) -> Result<Client, String> + Send + Sync>;

/// A line for the service's log.
pub type Log = fn(&str);

/// Where the server's few log lines go when its host gives none.
pub fn no_log(_line: &str) {}

/// Scout's terms, one for one: a name term (matching across the path when it holds `\`), a path term, an
/// excluded path term.
pub fn to_query(search: &Search) -> Query {
    let kind = match &search.kind {
        protocol::Kind::Any => query::Kind::Any,
        protocol::Kind::Folders => query::Kind::Folders,
        protocol::Kind::Files => query::Kind::Files,
        protocol::Kind::Extensions(list) => query::Kind::Extensions(list.clone()),
    };
    let terms = search
        .terms
        .iter()
        .map(|term| match term.role {
            Role::Name => query::Term::name(&term.text),
            Role::Path => query::Term::path(&term.text),
            Role::Excluded => query::Term::not_path(&term.text),
        })
        .collect();
    let size = search.size.map(|s| query::SizeRange {
        min: s.min,
        max: s.max,
    });
    Query { kind, terms, size }
}

/// Run `search` on `store` and write its results frame, rows straight from the name bytes: its first
/// `search.cap` matches that `view` shows, or with `paging` the page it asks for (`pages.rs`). The total
/// counts only shown matches, so a hidden folder's contents don't show through it. A reply whose view ran out
/// of checks says `CatchingUp` (`View::complete`).
pub fn write_results(
    store: &Store,
    search: &Search,
    view: &View<'_>,
    paging: Option<Paging<'_>>,
    state: State,
    lag_ms: u32,
    frame: &mut Vec<u8>,
) -> Result<(), ErrorReply> {
    if let Some(paging) = paging {
        return pages::write_page(store, search, view, paging, state, lag_ms, frame);
    }
    let (ids, total) = search_shown(store, search, view, search.cap as usize)?;
    let state = visible_state(state, view);
    let mut writer = ResultsWriter::new(frame, state, lag_ms);
    for id in ids {
        if !write_row(&mut writer, store, id) {
            break;
        }
    }
    writer.finish(total, 0);
    Ok(())
}

/// The reply's state given the view: a ready index whose client's folders aren't all decided yet is catching
/// up (its warm-up, `visible.rs`), since entries the client may see can be missing.
fn visible_state(state: State, view: &View<'_>) -> State {
    if state == State::Ready && !view.complete() {
        State::CatchingUp
    } else {
        state
    }
}

/// The first `cap` matches of `search` that `view` shows, in its order, and how many it shows in all.
fn search_shown(
    store: &Store,
    search: &Search,
    view: &View<'_>,
    cap: usize,
) -> Result<(Vec<u32>, u64), ErrorReply> {
    let order = match search.order {
        protocol::Order::Name => query::Order::Name,
        protocol::Order::RecentFirst => query::Order::RecentFirst,
    };
    store
        .search_ids_where(&to_query(search), cap, order, &|slot| view.shows(slot))
        .map_err(|e| ErrorReply::new(ErrorCode::BadRequest, e.to_string()))
}

/// Write `id`'s row; false when it doesn't fit in the reply.
fn write_row(writer: &mut ResultsWriter<'_>, store: &Store, id: u32) -> bool {
    let entry = store.entry(id);
    let modified = entry.unix_seconds().map(|s| s as i64);
    // A root's path is `C:\`, which doesn't end in its name `C:`, so its name is the whole path: `row`
    // clamps the length to the path's.
    let name_len = if entry.parent == NONE {
        usize::MAX
    } else {
        store.name_bytes(&entry).len()
    };
    writer.row(modified, entry.is_directory(), name_len, |out| {
        store.write_path(id, out)
    })
}

/// The server's deadlines and caps; `Limits::default()` is the service's, and tests shorten them.
#[derive(Clone, Debug)]
pub struct Limits {
    pub instances: usize,
    pub first_request: Duration,
    pub idle: Duration,
    pub read: Duration,
    pub write: Duration,
    pub query_slots: usize,
    pub per_user: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            instances: MAX_INSTANCES,
            first_request: FIRST_REQUEST_DEADLINE,
            idle: IDLE_TIMEOUT,
            read: READ_TIMEOUT,
            write: WRITE_TIMEOUT,
            query_slots: QUERY_SLOTS,
            per_user: PER_USER_INSTANCES,
        }
    }
}

/// A running server; dropping it stops it.
pub struct Server {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

struct Shared {
    source: Arc<dyn Source>,
    limits: Limits,
    stop: Event,
    slots: Slots,
    seats: Seats,
    pages: PageCache,
    clients: ClientMaker,
    visibility: Visibility,
    /// Each instance's kept reply buffer capacity, updated after every request.
    reply_bytes: Vec<AtomicUsize>,
}

impl Shared {
    fn memory(&self) -> ServerMemory {
        ServerMemory {
            page_lists: self.pages.bytes(),
            visibility: self.visibility.bytes(),
            reply_buffers: self
                .reply_bytes
                .iter()
                .map(|b| b.load(AtomicOrdering::Relaxed))
                .sum(),
        }
    }
}

impl Server {
    /// Serve `source` on the pipe `name` with the service's security descriptor, each client seeing what its
    /// token may list (`pipe::client`), with the server's log lines going to `log`. Fails when the pipe
    /// already exists (another server, or something squatting the name).
    pub fn start(name: &str, source: Arc<dyn Source>, limits: Limits, log: Log) -> Result<Self> {
        Self::start_with(name, PIPE_SDDL, source, limits, pipe::client_maker(), log)
    }

    /// As `start`, with another security descriptor (tests make a pipe a client must refuse) and another way
    /// to make each connection's `Client` (tests inject access checks).
    pub fn start_with(
        name: &str,
        sddl: &str,
        source: Arc<dyn Source>,
        limits: Limits,
        clients: ClientMaker,
        log: Log,
    ) -> Result<Self> {
        // Every instance is made here, so a clash or an ACL failure is an error now, not in a thread later.
        let mut pipes = Vec::with_capacity(limits.instances);
        for i in 0..limits.instances {
            pipes.push(pipe::create(name, sddl, limits.instances, i == 0)?);
        }
        let shared = Arc::new(Shared {
            source,
            stop: Event::new().context("making the stop event")?,
            slots: Slots::new(limits.query_slots),
            seats: Seats::new(limits.per_user),
            pages: PageCache::default(),
            clients,
            visibility: Visibility::new(log),
            reply_bytes: (0..limits.instances).map(|_| AtomicUsize::new(0)).collect(),
            limits,
        });
        let mut threads = Vec::with_capacity(pipes.len());
        for (i, pipe) in pipes.into_iter().enumerate() {
            let shared = shared.clone();
            let thread = std::thread::Builder::new()
                .name(format!("scout-index pipe {i}"))
                .spawn(move || serve_instance(pipe, &shared, i))
                .context("starting a pipe thread")?;
            threads.push(thread);
        }
        Ok(Self { shared, threads })
    }

    /// Stop listening, cancel every connection's I/O, and wait for the threads. A query already running
    /// finishes first (at most tens of milliseconds).
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.shared.stop.set();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// One instance's loop: wait for a client, serve it until it leaves or misbehaves, disconnect, repeat.
fn serve_instance(mut pipe: Pipe, shared: &Shared, instance: usize) {
    let mut reply = Vec::new();
    let kept = &shared.reply_bytes[instance];
    loop {
        match pipe::connect(&mut pipe, &shared.stop) {
            Ok(()) => {}
            Err(IoError::Stopped) => return,
            Err(IoError::Closed) => {
                // The client connected and left before the connect call; free the instance.
                pipe::disconnect(&pipe);
                continue;
            }
            Err(_) => {
                pipe::disconnect(&pipe);
                std::thread::sleep(CONNECT_RETRY);
                continue;
            }
        }
        serve_connection(&mut pipe, shared, &mut reply, kept);
        pipe::disconnect(&pipe);
        if reply.capacity() > KEEP_REPLY_BYTES {
            reply = Vec::new();
        }
        kept.store(reply.capacity(), AtomicOrdering::Relaxed);
    }
}

/// What to do with the connection after a reply.
enum After {
    Continue,
    Close,
}

fn serve_connection(pipe: &mut Pipe, shared: &Shared, reply: &mut Vec<u8>, kept: &AtomicUsize) {
    let stop = Some(&shared.stop);
    let limits = &shared.limits;
    let user = pipe::client_user(pipe);
    let _seat = match admit(&shared.seats, user.as_deref()) {
        Ok(seat) => seat,
        Err(refusal) => {
            error_frame(reply, &refusal);
            if pipe
                .write_all(reply, Some(Instant::now() + limits.write), stop)
                .is_ok()
            {
                linger(pipe, stop);
            }
            return;
        }
    };
    // Made on the first search (impersonating needs a message read first), then kept for the connection.
    let mut client: Option<Result<Client, String>> = None;
    // The first request, header and payload, must arrive within `first_request` of connecting; each later
    // header within `idle` of the last reply, and its payload within `read` of the header.
    let mut header_deadline = Instant::now() + limits.first_request;
    let mut first = true;
    loop {
        let mut head = [0u8; HEADER_BYTES];
        if pipe
            .read_exact(&mut head, Some(header_deadline), stop)
            .is_err()
        {
            return;
        }
        // Not this protocol: close without a word.
        let Ok(header) = Header::from_bytes(&head) else {
            return;
        };
        let payload_deadline = if first {
            header_deadline
        } else {
            Instant::now() + limits.read
        };
        let after = match header.check(MAX_REQUEST_BYTES) {
            Err(protocol::FrameError::Version(_)) => {
                let message = format!("this service speaks protocol {}", protocol::VERSION);
                error_frame(
                    reply,
                    &ErrorReply::new(ErrorCode::UnsupportedVersion, message),
                );
                After::Close
            }
            Err(_) => {
                let message = format!("requests are at most {MAX_REQUEST_BYTES} bytes");
                error_frame(reply, &ErrorReply::new(ErrorCode::TooLarge, message));
                After::Close
            }
            Ok(header) => {
                let mut payload = vec![0u8; header.length as usize];
                if pipe
                    .read_exact(&mut payload, Some(payload_deadline), stop)
                    .is_err()
                {
                    return;
                }
                answer(shared, pipe, &mut client, header, &payload, reply);
                After::Continue
            }
        };
        if pipe
            .write_all(reply, Some(Instant::now() + limits.write), stop)
            .is_err()
        {
            return;
        }
        if let After::Close = after {
            linger(pipe, stop);
            return;
        }
        if reply.capacity() > KEEP_REPLY_BYTES {
            *reply = Vec::new();
        }
        kept.store(reply.capacity(), AtomicOrdering::Relaxed);
        first = false;
        header_deadline = Instant::now() + limits.idle;
    }
}

/// A seat for a connection from `user` (None when its user couldn't be read), or the reply refusing it. A
/// connection whose user can't be read is refused, not seated under a shared stand-in: anyone who can hide
/// their process from the service (exit after handing the pipe handle on, or deny SYSTEM in their process's
/// DACL) would otherwise get a second `per_user` share and could hold every instance (review, index
/// stage 3). Real clients' processes are readable: they are the signed-in user's own programs.
fn admit<'a>(seats: &'a Seats, user: Option<&str>) -> Result<Seat<'a>, ErrorReply> {
    let Some(user) = user else {
        return Err(ErrorReply::new(
            ErrorCode::Unavailable,
            "the service couldn't tell which user this connection belongs to",
        ));
    };
    seats.take(user).ok_or_else(|| {
        ErrorReply::new(
            ErrorCode::Busy,
            "this user holds every pipe instance it may",
        )
    })
}

/// The connection's client, made on its first search; an error reply when it can't be, so a client whose
/// token the server can't read sees nothing rather than everything.
fn client_of<'a>(
    shared: &Shared,
    pipe: &Pipe,
    client: &'a mut Option<Result<Client, String>>,
) -> Result<&'a Client, ErrorReply> {
    let made = client.get_or_insert_with(|| {
        (shared.clients)(pipe).inspect_err(|why| {
            (shared.visibility.log())(&format!(
                "visibility: refusing a connection's searches, its client couldn't be identified: {why}"
            ))
        })
    });
    made.as_ref().map_err(|_| {
        ErrorReply::new(
            ErrorCode::Unavailable,
            "the service couldn't check what this connection's user may see",
        )
    })
}

/// Build the reply frame to one request whose header passed its checks.
fn answer(
    shared: &Shared,
    pipe: &Pipe,
    client: &mut Option<Result<Client, String>>,
    header: Header,
    payload: &[u8],
    reply: &mut Vec<u8>,
) {
    let refused = match header.kind {
        kind::SEARCH => match Search::decode(header.flags, payload) {
            Err(message) => Err(ErrorReply::new(ErrorCode::BadRequest, message)),
            Ok(search) => client_of(shared, pipe, client).and_then(|client| {
                let viewer = Viewer {
                    visibility: &shared.visibility,
                    client,
                };
                let _slot = shared.slots.take();
                caught(|| shared.source.search(&search, &viewer, None, reply))
            }),
        },
        kind::SEARCH_FROM => match PagedSearch::decode(header.flags, payload) {
            Err(message) => Err(ErrorReply::new(ErrorCode::BadRequest, message)),
            Ok(page) => client_of(shared, pipe, client).and_then(|client| {
                let viewer = Viewer {
                    visibility: &shared.visibility,
                    client,
                };
                let paging = Paging {
                    cache: &shared.pages,
                    client: &client.identity,
                    skip: page.skip,
                };
                let _slot = shared.slots.take();
                caught(|| {
                    shared
                        .source
                        .search(&page.search, &viewer, Some(paging), reply)
                })
            }),
        },
        kind::STATUS if header.flags != 0 || !payload.is_empty() => Err(ErrorReply::new(
            ErrorCode::BadRequest,
            "a status request has no flags and no payload",
        )),
        kind::STATUS => caught(|| {
            let full = client_of(shared, pipe, client).is_ok_and(|client| client.admin);
            let json = shared.source.status(&shared.memory(), full);
            if json.len() > MAX_STATUS_BYTES as usize {
                return Err(ErrorReply::new(
                    ErrorCode::Internal,
                    "the status is too long",
                ));
            }
            reply.clear();
            protocol::write_frame(reply, kind::STATUS_REPLY, 0, json.as_bytes())
                .map_err(|e| ErrorReply::new(ErrorCode::Internal, e.to_string()))
        }),
        other => Err(ErrorReply::new(
            ErrorCode::BadRequest,
            format!("unknown request kind {other}"),
        )),
    };
    if let Err(error) = refused {
        error_frame(reply, &error);
    }
}

/// Run a source call, turning a panic into `Internal` so one bad query can't take the server down.
fn caught(call: impl FnOnce() -> Result<(), ErrorReply>) -> Result<(), ErrorReply> {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|_| {
        Err(ErrorReply::new(
            ErrorCode::Internal,
            "the query failed inside the service",
        ))
    })
}

fn error_frame(reply: &mut Vec<u8>, error: &ErrorReply) {
    reply.clear();
    // Writing into a Vec can't fail.
    let _ = protocol::write_frame(reply, kind::ERROR, 0, &error.encode());
}

/// Give the client `CLOSING_LINGER` to read the error just written and hang up, discarding anything it sends.
fn linger(pipe: &mut Pipe, stop: Option<&Event>) {
    let deadline = Instant::now() + CLOSING_LINGER;
    let mut scratch = [0u8; 512];
    while pipe.read_some(&mut scratch, Some(deadline), stop).is_ok() {}
}

/// The query slots: a counting semaphore.
struct Slots {
    taken: Mutex<usize>,
    freed: Condvar,
    max: usize,
}

struct Slot<'a>(&'a Slots);

impl Slots {
    fn new(max: usize) -> Self {
        Self {
            taken: Mutex::new(0),
            freed: Condvar::new(),
            max: max.max(1),
        }
    }

    /// Wait for a free slot. Queries take tens of milliseconds, so the wait is short.
    fn take(&self) -> Slot<'_> {
        let mut taken = self.taken.lock().unwrap_or_else(|e| e.into_inner());
        while *taken >= self.max {
            taken = self.freed.wait(taken).unwrap_or_else(|e| e.into_inner());
        }
        *taken += 1;
        Slot(self)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut taken = self.0.taken.lock().unwrap_or_else(|e| e.into_inner());
        *taken -= 1;
        self.0.freed.notify_one();
    }
}

/// Instances held per user SID.
#[derive(Debug)]
pub(crate) struct Seats {
    held: Mutex<HashMap<String, usize>>,
    per_user: usize,
}

#[derive(Debug)]
pub(crate) struct Seat<'a> {
    seats: &'a Seats,
    user: String,
}

impl Seats {
    pub(crate) fn new(per_user: usize) -> Self {
        Self {
            held: Mutex::new(HashMap::new()),
            per_user,
        }
    }

    /// Take a seat for `user`, or None when it already holds `per_user`.
    pub(crate) fn take(&self, user: &str) -> Option<Seat<'_>> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let count = held.entry(user.to_owned()).or_default();
        if *count >= self.per_user {
            return None;
        }
        *count += 1;
        Some(Seat {
            seats: self,
            user: user.to_owned(),
        })
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        let mut held = self.seats.held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = held.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.user);
            }
        }
    }
}
