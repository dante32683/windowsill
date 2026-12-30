//! The pipe client Scout, `scout files`, and `scout-index status` use: one request per connection, every call
//! bounded by a deadline that covers connecting, writing, and reading, and the pipe's owner checked before
//! anything is sent (plan.md, "The pipe's security").
use crate::{
    ErrorCode, ErrorReply, HEADER_BYTES, Header, PagedSearch, Results, Search, VERSION, kind,
    message::reply_limit,
    os::{self, IoError, OpenError, Pipe},
};
use std::time::{Duration, Instant};

/// How long a call may take, connect to last reply byte: an index query takes at most about 35 ms
/// (`docs/performance.md`), so 2 s means something is wrong, and Scout says so instead of hanging.
pub const QUERY_DEADLINE: Duration = Duration::from_secs(2);
/// How long to wait before trying again after the server answered `Busy` (plan.md, admission).
pub const BUSY_RETRY: Duration = Duration::from_millis(20);

/// The SIDs a pipe may be owned by: LocalSystem, which the installed service runs as, and Administrators,
/// which owns a pipe made by an elevated administrator (`scout-index console`); an administrator needs no pipe
/// to fool the user. A pipe a standard user made is owned by that user, and refused.
const TRUSTED_OWNERS: [&str; 2] = ["S-1-5-18", "S-1-5-32-544"];

/// Whether a pipe owned by `sid` may be trusted to be the index service.
pub fn is_trusted_owner(sid: &str) -> bool {
    TRUSTED_OWNERS.contains(&sid)
}

/// Why a call got no answer.
#[derive(Debug)]
pub enum ClientError {
    /// No service is listening: not installed, stopped, or restarting.
    NotRunning,
    /// The pipe's owner isn't SYSTEM or Administrators, so it isn't the service. Report it as unavailable and
    /// log it as a security event.
    Untrusted { owner: String },
    /// The service speaks another protocol version (an update is half done).
    OtherVersion { server: u16 },
    /// The deadline passed.
    Timeout,
    /// The service answered with an error (`Unavailable` while the first build runs, `BadRequest`, `Internal`).
    Refused(ErrorReply),
    /// The connection broke or the reply was malformed.
    Broken(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => write!(f, "index service isn't running"),
            Self::Untrusted { owner } => {
                write!(f, "the index pipe is owned by {owner}, not the service")
            }
            Self::OtherVersion { server } => write!(
                f,
                "index service is a different version (protocol {server}, this build speaks {VERSION})"
            ),
            Self::Timeout => write!(f, "index service didn't answer in time"),
            Self::Refused(e) => write!(f, "index service: {}", e.message),
            Self::Broken(e) => write!(f, "index service connection failed: {e}"),
        }
    }
}

impl std::error::Error for ClientError {}

/// A failed exchange, and whether any reply byte had arrived (only then is a retry unsafe to assume harmless:
/// before it, a dead handle from a service restart looks the same as a server that never got the request).
struct Failure {
    error: ClientError,
    before_reply: bool,
}

/// A client of the index service. Each call opens its own connection and closes it after the reply, so pipe
/// instances cycle among clients: a kept connection holds one of its user's `PER_USER_INSTANCES` for as long as
/// its client keeps asking, and under steady load the user's other clients waited out their deadlines (eight
/// clients and a churn checker, 2% of queries timing out, in stage 3's load test). A local reconnect costs tens
/// of microseconds.
pub struct Client {
    name: String,
    /// A further owner to accept: this process's own user, for tests that run their own server unelevated.
    extra_owner: Option<String>,
}

impl Client {
    pub fn new(pipe_name: &str) -> Self {
        Self {
            name: pipe_name.to_owned(),
            extra_owner: None,
        }
    }

    /// A client that also accepts a pipe owned by this process's own user. Only for tests and `console` mode
    /// checks against a server this same user started; never for the installed service.
    pub fn trusting_own_user(pipe_name: &str) -> Self {
        let mut client = Self::new(pipe_name);
        client.extra_owner = os::current_user().ok();
        client
    }

    pub fn search(&mut self, search: &Search, timeout: Duration) -> Result<Results, ClientError> {
        let (flags, payload) = search
            .encode()
            .map_err(|e| ClientError::Refused(ErrorReply::new(ErrorCode::BadRequest, e)))?;
        let (header, reply) = self.call(kind::SEARCH, flags, &payload, timeout)?;
        match header.kind {
            kind::RESULTS => Results::decode(header.flags, &reply).map_err(ClientError::Broken),
            other => Err(unexpected(other)),
        }
    }

    /// One page of a search: its matches after the first `page.skip`. A service older than paging answers
    /// `Refused` with `BadRequest`.
    pub fn search_from(
        &mut self,
        page: &PagedSearch,
        timeout: Duration,
    ) -> Result<Results, ClientError> {
        let (flags, payload) = page
            .encode()
            .map_err(|e| ClientError::Refused(ErrorReply::new(ErrorCode::BadRequest, e)))?;
        let (header, reply) = self.call(kind::SEARCH_FROM, flags, &payload, timeout)?;
        match header.kind {
            kind::RESULTS => Results::decode(header.flags, &reply).map_err(ClientError::Broken),
            other => Err(unexpected(other)),
        }
    }

    /// The service's status JSON.
    pub fn status(&mut self, timeout: Duration) -> Result<String, ClientError> {
        let (header, reply) = self.call(kind::STATUS, 0, &[], timeout)?;
        match header.kind {
            kind::STATUS_REPLY => {
                crate::decode_status(header.flags, &reply).map_err(ClientError::Broken)
            }
            other => Err(unexpected(other)),
        }
    }

    /// Send one request and read its reply. An error reply comes back as `Refused`, after `Busy` has been
    /// retried until the deadline. A failure before any reply byte is retried once on a fresh connection.
    fn call(
        &mut self,
        kind: u8,
        flags: u8,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(Header, Vec<u8>), ClientError> {
        let deadline = Instant::now() + timeout;
        let mut frame = Vec::with_capacity(HEADER_BYTES + payload.len());
        let length = payload.len() as u32;
        frame.extend_from_slice(&Header::new(kind, flags, length).to_bytes());
        frame.extend_from_slice(payload);
        let mut retried = false;
        loop {
            let reply = self.exchange(&frame, deadline);
            let (header, reply) = match reply {
                Ok(reply) => reply,
                Err(failure) => {
                    // A pipe with the wrong owner won't have the right one a moment later.
                    let retry = failure.before_reply
                        && !retried
                        && !matches!(failure.error, ClientError::Untrusted { .. })
                        && !matches!(failure.error, ClientError::Timeout)
                        && Instant::now() < deadline;
                    if !retry {
                        return Err(failure.error);
                    }
                    retried = true;
                    continue;
                }
            };
            if header.kind != crate::kind::ERROR {
                return Ok((header, reply));
            }
            let error = ErrorReply::decode(header.flags, &reply).map_err(ClientError::Broken)?;
            if error.code != ErrorCode::Busy {
                return Err(ClientError::Refused(error));
            }
            if Instant::now() + BUSY_RETRY >= deadline {
                return Err(ClientError::Timeout);
            }
            std::thread::sleep(BUSY_RETRY);
        }
    }

    /// One request on a connection of its own, which closes when this returns.
    fn exchange(&self, frame: &[u8], deadline: Instant) -> Result<(Header, Vec<u8>), Failure> {
        let early = |error| Failure {
            error,
            before_reply: true,
        };
        let mut pipe = self.connect(deadline).map_err(early)?;
        pipe.write_all(frame, Some(deadline), None)
            .map_err(|e| early(io_error(e)))?;
        let mut head = [0u8; HEADER_BYTES];
        // The first byte decides whether a retry is still safe; the rest of the reply follows it.
        pipe.read_exact(&mut head[..1], Some(deadline), None)
            .map_err(|e| early(io_error(e)))?;
        let late = |error| Failure {
            error,
            before_reply: false,
        };
        pipe.read_exact(&mut head[1..], Some(deadline), None)
            .map_err(|e| late(io_error(e)))?;
        let header =
            Header::from_bytes(&head).map_err(|e| late(ClientError::Broken(e.to_string())))?;
        if header.version != VERSION {
            return Err(late(ClientError::OtherVersion {
                server: header.version,
            }));
        }
        let Some(limit) = reply_limit(header.kind) else {
            return Err(late(unexpected(header.kind)));
        };
        if header.length > limit {
            return Err(late(ClientError::Broken(format!(
                "a {}-byte reply is over the {limit}-byte limit",
                header.length
            ))));
        }
        let mut payload = vec![0u8; header.length as usize];
        pipe.read_exact(&mut payload, Some(deadline), None)
            .map_err(|e| late(io_error(e)))?;
        Ok((header, payload))
    }

    /// Open the pipe and check its owner before sending anything.
    fn connect(&self, deadline: Instant) -> Result<Pipe, ClientError> {
        let pipe = os::open(&self.name, deadline).map_err(|e| match e {
            OpenError::NotFound => ClientError::NotRunning,
            OpenError::Timeout => ClientError::Timeout,
            OpenError::Os(e) => ClientError::Broken(e.to_string()),
        })?;
        let owner = os::pipe_owner(&pipe).map_err(|e| ClientError::Broken(e.to_string()))?;
        let trusted =
            is_trusted_owner(&owner) || self.extra_owner.as_deref() == Some(owner.as_str());
        if !trusted {
            return Err(ClientError::Untrusted { owner });
        }
        Ok(pipe)
    }
}

fn io_error(e: IoError) -> ClientError {
    match e {
        IoError::Timeout => ClientError::Timeout,
        other => ClientError::Broken(other.to_string()),
    }
}

fn unexpected(kind: u8) -> ClientError {
    ClientError::Broken(format!("unexpected reply kind {kind}"))
}
