//! The server's own Win32 calls: creating the pipe's instances with the service's security descriptor,
//! connecting and disconnecting a client, reading the client's user SID for admission, and taking its token
//! for the access checks (`client_maker`).
use super::{Access, Client, ClientMaker, visible::Folder};
use crate::os::{ClientToken, Descriptor, FolderSecurity, Owned, VolumeSecurity};
use anyhow::{Context, Result};
use scout_index_protocol::os::{self as pipe_os, Event, IoError, Pipe};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};
use windows::{
    Win32::{
        Foundation::{ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE},
        Security::{SECURITY_ATTRIBUTES, TOKEN_QUERY},
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    },
    core::PCWSTR,
};

/// The pipe's security (plan.md, "The pipe's security"): owned by SYSTEM, a protected DACL with full control for
/// SYSTEM and Administrators, and for authenticated users `FILE_GENERIC_READ | FILE_WRITE_DATA` (0x12008b) only.
/// Not `GENERIC_WRITE`: it includes `FILE_CREATE_PIPE_INSTANCE`, which would let any user add instances of this
/// pipe and answer clients from them. Setting the owner to SYSTEM works for LocalSystem and for an elevated
/// administrator (`console` mode); a standard user gets `ERROR_INVALID_OWNER` (checked on a desktop PC, 2026-11-13).
pub const PIPE_SDDL: &str = "O:SYG:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12008b;;;AU)";

/// Bytes the pipe buffers each way. Requests are at most 4 KiB plus a header; replies are written in one call
/// and pend until the client reads them, which `WRITE_TIMEOUT` bounds, so a larger outbound buffer only adds
/// kernel memory per instance.
const OUT_BUFFER: u32 = 64 << 10;
const IN_BUFFER: u32 = 8 << 10;

/// Create one instance of the pipe `name`. The first must be the first instance of that name anywhere, so a
/// second server (or a squatter) fails to start instead of sharing clients.
pub fn create(name: &str, sddl: &str, instances: usize, first: bool) -> Result<Pipe> {
    let descriptor = Descriptor::from_sddl(sddl)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.raw().0,
        bInheritHandle: false.into(),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated; `attributes` and its descriptor outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            instances as u32,
            OUT_BUFFER,
            IN_BUFFER,
            0,
            Some(&attributes),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(windows::core::Error::from_thread())
            .with_context(|| format!("creating the pipe {name}"));
    }
    Pipe::from_raw(handle).context("making the pipe's event")
}

/// Wait for a client to connect, until `stop` is set.
pub fn connect(pipe: &mut Pipe, stop: &Event) -> Result<(), IoError> {
    let mut already = false;
    let connected = pipe.overlapped(None, Some(stop), |handle, overlapped| {
        // SAFETY: `overlapped` outlives the operation (`Pipe::overlapped` waits for it).
        let started = unsafe { ConnectNamedPipe(handle, Some(overlapped)) };
        // A client that connected between the instance's creation (or last disconnect) and this call: it
        // starts no I/O and signals nothing, so it must not be waited for. It comes back as an error, which
        // `overlapped` returns at once.
        already = started
            .as_ref()
            .is_err_and(|e| e.code() == ERROR_PIPE_CONNECTED.to_hresult());
        started
    });
    if already {
        return Ok(());
    }
    connected.map(|_| ())
}

/// End the connection, dropping anything unread, so the instance can take the next client.
pub fn disconnect(pipe: &Pipe) {
    // SAFETY: the handle is a live server end. It fails only when nobody was connected.
    let _ = unsafe { DisconnectNamedPipe(pipe.raw()) };
}

/// The service's way to make a connection's `Client`: the pipe client's token (`ClientToken`), checked against
/// each folder's descriptor read through one shared `VolumeChecks`.
pub fn client_maker() -> ClientMaker {
    let volume: Arc<VolumeChecks> = Arc::default();
    Arc::new(move |pipe: &Pipe| {
        let token = ClientToken::of_pipe_client(pipe.raw()).map_err(|e| format!("{e:#}"))?;
        token_client(token, volume.clone())
    })
}

/// The `Client` whose checks use `token` on `volume`. The service makes one per connection;
/// `examples/visibility.rs` makes them from its own token to measure the checks.
pub fn token_client(token: ClientToken, volume: Arc<VolumeChecks>) -> Result<Client, String> {
    let identity = token.identity().map_err(|e| format!("{e:#}"))?;
    Ok(Client {
        identity: identity.into(),
        admin: token.is_admin_account(),
        unshared: !token.shares_answers(),
        access: Arc::new(TokenAccess {
            token,
            volume,
            by_id: Mutex::new(HashMap::new()),
        }),
    })
}

/// The volume the checks read, opened on the first check: the server serves one volume and learns which from
/// the first folder it checks. A folder on another letter fails its check (hidden, never shown).
#[derive(Default)]
pub struct VolumeChecks(OnceLock<(char, Result<VolumeSecurity, String>)>);

impl VolumeChecks {
    fn on(&self, letter: char) -> Result<&VolumeSecurity, String> {
        let (opened, volume) = self.0.get_or_init(|| {
            let volume = VolumeSecurity::open(letter).map_err(|e| format!("{e:#}"));
            (letter, volume)
        });
        if *opened != letter {
            return Err(format!("the checks serve {opened}:, not {letter}:"));
        }
        volume.as_ref().map_err(Clone::clone)
    }
}

/// Security IDs one client's answers are kept for. A volume has a few thousand distinct descriptors (the
/// sharing is what makes this cache pay); past this many the cache starts over rather than grow.
const MAX_SECURITY_IDS: usize = 100_000;
/// Times a check is made again when the folder's record changed while its descriptor was read; past these the
/// folder is hidden (the check fails) rather than answered from a descriptor that may not be its ID's.
const CHANGED_DURING_CHECK_TRIES: usize = 3;

/// A client's token, the volume to check folders on, and its answers by security ID: every folder with the
/// same ID has the same descriptor, so one `AccessCheck` answers them all (ZTHING keys its cache the same way,
/// by "access group").
struct TokenAccess {
    token: ClientToken,
    volume: Arc<VolumeChecks>,
    by_id: Mutex<HashMap<u32, bool>>,
}

impl TokenAccess {
    fn by_id(&self) -> MutexGuard<'_, HashMap<u32, bool>> {
        self.by_id.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Access for TokenAccess {
    fn may_list(&self, folder: Folder) -> Result<bool, String> {
        // The store's ID for the folder answers without reading its record when the ID was checked before.
        // It is current up to the journal's lag: the follower replaces it when it reads a descriptor change.
        if folder.security != 0
            && let Some(&known) = self.by_id().get(&folder.security)
        {
            return Ok(known);
        }
        let volume = self.volume.on(folder.volume)?;
        let error = |e: anyhow::Error| format!("{e:#}");
        for _ in 0..CHANGED_DURING_CHECK_TRIES {
            let before = volume.security(folder.reference).map_err(error)?;
            let id = match &before {
                FolderSecurity::Gone => return Ok(false),
                FolderSecurity::Own => {
                    // Nothing is kept, so the answer only has to be right as of now.
                    return self
                        .token
                        .may_list(volume.files(), folder.reference)
                        .map_err(error);
                }
                FolderSecurity::Shared { id, .. } => *id,
            };
            if let Some(&known) = self.by_id().get(&id) {
                return Ok(known);
            }
            let allowed = self
                .token
                .may_list(volume.files(), folder.reference)
                .map_err(error)?;
            // The descriptor is read through the folder, not by ID, so it is the ID's only if the record didn't
            // change meanwhile: an unchanged log sequence number and `$STANDARD_INFORMATION` rule out a change
            // and back (A to B to A), which comparing IDs alone would miss.
            if volume.security(folder.reference).map_err(error)? == before {
                let mut by_id = self.by_id();
                if by_id.len() >= MAX_SECURITY_IDS {
                    by_id.clear();
                }
                by_id.insert(id, allowed);
                return Ok(allowed);
            }
        }
        Err(format!(
            "its descriptor changed during each of {CHANGED_DURING_CHECK_TRIES} checks"
        ))
    }

    fn renew(&self) {
        self.by_id().clear();
    }
}

/// The connected client's user SID, read from its process token without impersonating it. None when the
/// client has already exited or its token can't be read; `serve::admit` then refuses the connection.
pub fn client_user(pipe: &Pipe) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: the handle is a connected server end; `pid` is a live u32.
    unsafe { GetNamedPipeClientProcessId(pipe.raw(), &mut pid) }.ok()?;
    // SAFETY: an ordinary open; the handle is closed by `Owned`.
    let process =
        Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut token = HANDLE::default();
    // SAFETY: `process` is live; the token is closed by `Owned`.
    unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) }.ok()?;
    let token = Owned(token);
    pipe_os::token_user(token.0).ok()
}
