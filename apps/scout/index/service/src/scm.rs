//! The service control manager's calls, in small wrappers: running as a service (the dispatcher, the control
//! handler, status reports) and managing the `ScoutIndex` service (create or update, configure, start, stop,
//! delete).
use crate::stop::Stop;
use anyhow::{Context, Result, bail};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
            ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
        },
        System::Services::{
            ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
            CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
            RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE,
            SC_MANAGER_ALL_ACCESS, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
            SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
            SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, SERVICE_CONTROL_INTERROGATE,
            SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW,
            SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW,
            SERVICE_REQUIRED_PRIVILEGES_INFOW, SERVICE_RUNNING, SERVICE_START_PENDING,
            SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
            SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
            SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
        },
    },
    core::{PCWSTR, PWSTR},
};

pub const SERVICE_NAME: &str = "ScoutIndex";
pub const DISPLAY_NAME: &str = "Scout Index";
pub const DESCRIPTION: &str = "Indexes file names on C: for Scout and ff, and answers their searches over a \
                               local named pipe. Scout falls back to Everything without it.";
/// The privileges the service keeps; Windows strips the rest of LocalSystem's (debug, impersonate, TCB, load
/// driver). Backup opens folders by reference whatever their ACLs; change-notify is every process's
/// traverse right.
const REQUIRED_PRIVILEGES: [&str; 2] = ["SeBackupPrivilege", "SeChangeNotifyPrivilege"];
/// Restart after 5 s, 30 s, then 5 min, and forget the failures after a quiet day (plan.md, "Installing").
const RESTART_DELAYS_MS: [u32; 3] = [5_000, 30_000, 300_000];
const FAILURE_RESET_SECONDS: u32 = 24 * 60 * 60;
/// What the service tells the SCM to allow for a stop: a build in progress ends within one 8 MiB chunk,
/// and the tree and sort after it take at most about 2.2 s (plan.md, "Stopping during a build").
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(10);
/// How long `install` and `uninstall` wait for a running service to stop.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn is(e: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.code() == code.to_hresult()
}

// ----- Running as the service -----

/// What the service main runs, set once before the dispatcher starts: it gets the stop flag and reports.
type Body = fn(&Reporter, Arc<Stop>) -> Result<()>;

static BODY: OnceLock<Body> = OnceLock::new();
static REPORTER: OnceLock<Reporter> = OnceLock::new();

/// Reports the service's state to the SCM.
pub struct Reporter {
    handle: SERVICE_STATUS_HANDLE,
    stop: Arc<Stop>,
    checkpoint: Mutex<u32>,
}

// SAFETY: the status handle may be used from any thread (SetServiceStatus is thread-safe).
unsafe impl Send for Reporter {}
unsafe impl Sync for Reporter {}

impl Reporter {
    /// Report `state`, logging a refused report: the SCM then still shows the previous state, and a process that
    /// exits without `SERVICE_STOPPED` reported counts as a failure, so the restart policy applies.
    pub fn report(&self, state: SERVICE_STATUS_CURRENT_STATE, exit: Option<u32>) {
        if let Err(e) = self.set_status(state, exit) {
            crate::log!("telling the service manager state {} failed: {e}", state.0);
        }
    }

    /// `SetServiceStatus` with `state`, and its result.
    fn set_status(
        &self,
        state: SERVICE_STATUS_CURRENT_STATE,
        exit: Option<u32>,
    ) -> windows::core::Result<()> {
        let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
        let mut checkpoint = self.checkpoint.lock().unwrap_or_else(|e| e.into_inner());
        *checkpoint = if pending { *checkpoint + 1 } else { 0 };
        let accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            // A service-specific code tells the SCM the stop was a failure, so its restart policy applies.
            dwWin32ExitCode: if exit.is_some() {
                ERROR_SERVICE_SPECIFIC_ERROR.0
            } else {
                NO_ERROR.0
            },
            dwServiceSpecificExitCode: exit.unwrap_or(0),
            dwCheckPoint: *checkpoint,
            dwWaitHint: if pending {
                STOP_WAIT_HINT.as_millis() as u32
            } else {
                0
            },
        };
        // SAFETY: the handle came from RegisterServiceCtrlHandlerExW; `status` is a live struct.
        unsafe { SetServiceStatus(self.handle, &status) }
    }
}

/// Run as the service `SERVICE_NAME`: blocks until the service has stopped. Fails at once when the process
/// wasn't started by the SCM.
pub fn run_service(body: Body) -> Result<()> {
    let _ = BODY.set(body);
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with a null entry and outlives the call, which returns once the service stops.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context(
        "connecting to the service manager (`service` is what the SCM runs; use `console`)",
    )
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(SERVICE_NAME);
    let stop = Arc::new(Stop::default());
    // SAFETY: `name` is NUL-terminated; the handler is a static function that needs no context.
    let handle = match unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control), None)
    } {
        Ok(handle) => handle,
        Err(e) => {
            crate::log!("registering the control handler failed: {e}");
            return;
        }
    };
    let reporter = REPORTER.get_or_init(|| Reporter {
        handle,
        stop: stop.clone(),
        checkpoint: Mutex::new(0),
    });
    reporter.report(SERVICE_START_PENDING, None);
    let Some(body) = BODY.get() else {
        reporter.report(SERVICE_STOPPED, Some(1));
        return;
    };
    let result = body(reporter, stop);
    match result {
        Ok(()) => reporter.report(SERVICE_STOPPED, None),
        Err(e) => {
            crate::log!("stopped on an error: {e:#}");
            reporter.report(SERVICE_STOPPED, Some(1));
        }
    }
}

/// Tell the SCM the service has stopped cleanly, for a host about to exit at its stop deadline, and return
/// whether it took the report (the caller logs a refusal without waiting on the log). Nothing when not running
/// as the service.
pub fn report_stopped() -> windows::core::Result<()> {
    match REPORTER.get() {
        Some(reporter) => reporter.set_status(SERVICE_STOPPED, None),
        None => Ok(()),
    }
}

unsafe extern "system" fn control(
    code: u32,
    _event: u32,
    _data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(reporter) = REPORTER.get() {
                reporter.stop.set();
                reporter.report(SERVICE_STOP_PENDING, None);
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

// ----- Managing the service -----

/// An SCM or service handle, closed on drop.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by this module, closed once.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager() -> Result<Handle> {
    // SAFETY: local machine, the active database.
    let handle = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
        .context("opening the service manager (run this from an elevated shell)")?;
    Ok(Handle(handle))
}

fn open_service(manager: &Handle) -> Result<Option<Handle>> {
    let name = wide(SERVICE_NAME);
    // SAFETY: `name` is NUL-terminated.
    match unsafe { OpenServiceW(manager.0, PCWSTR(name.as_ptr()), SERVICE_ALL_ACCESS) } {
        Ok(handle) => Ok(Some(Handle(handle))),
        Err(e) if is(&e, ERROR_SERVICE_DOES_NOT_EXIST) => Ok(None),
        Err(e) => Err(e).context("opening the ScoutIndex service"),
    }
}

fn state(service: &Handle) -> Result<SERVICE_STATUS_CURRENT_STATE> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is live; `status` is a live struct.
    unsafe { QueryServiceStatus(service.0, &mut status) }.context("querying the service")?;
    Ok(status.dwCurrentState)
}

/// Stop the service if it runs, and wait for `SERVICE_STOPPED` (at most `STOP_TIMEOUT`). Returns how long the
/// stop took, or None when it wasn't running or isn't installed.
pub fn stop() -> Result<Option<Duration>> {
    let manager = manager()?;
    let Some(service) = open_service(&manager)? else {
        return Ok(None);
    };
    if state(&service)? == SERVICE_STOPPED {
        return Ok(None);
    }
    let started = Instant::now();
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is live; `status` is a live struct.
    match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } {
        Ok(()) => {}
        Err(e) if is(&e, ERROR_SERVICE_NOT_ACTIVE) => return Ok(None),
        // Already stopping: wait for it like any other stop.
        Err(_) if state(&service)? == SERVICE_STOP_PENDING => {}
        Err(e) => return Err(e).context("stopping the service"),
    }
    while state(&service)? != SERVICE_STOPPED {
        if started.elapsed() > STOP_TIMEOUT {
            bail!("the service didn't stop within {STOP_TIMEOUT:?}");
        }
        std::thread::sleep(POLL);
    }
    Ok(Some(started.elapsed()))
}

/// Create the service for `binary`, or point the existing one at it, and set its description, privileges,
/// and restart policy.
pub fn create_or_update(binary: &str) -> Result<()> {
    let manager = manager()?;
    // Quoted, so a path with spaces (`C:\Program Files`) can't be read as a shorter program plus arguments.
    let command = wide(&format!("\"{binary}\" service"));
    let name = wide(SERVICE_NAME);
    let display = wide(DISPLAY_NAME);
    // SAFETY: every string is NUL-terminated and outlives the call. A null account is LocalSystem.
    let created = unsafe {
        CreateServiceW(
            manager.0,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(command.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };
    let service = match created {
        Ok(handle) => Handle(handle),
        Err(e) if is(&e, ERROR_SERVICE_EXISTS) => {
            let service =
                open_service(&manager)?.context("the service exists but can't be opened")?;
            let account = wide("LocalSystem");
            // SAFETY: as above.
            unsafe {
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(command.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR(account.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR(display.as_ptr()),
                )
            }
            .context("updating the service")?;
            service
        }
        Err(e) => return Err(e).context("creating the service"),
    };
    configure(&service)
}

fn configure(service: &Handle) -> Result<()> {
    let mut description = wide(DESCRIPTION);
    let info = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(description.as_mut_ptr()),
    };
    // SAFETY: `info` and its string outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&info as *const SERVICE_DESCRIPTIONW).cast()),
        )
    }
    .context("setting the description")?;

    // A double-NUL-terminated list of names.
    let mut privileges: Vec<u16> = REQUIRED_PRIVILEGES
        .iter()
        .flat_map(|p| p.encode_utf16().chain(Some(0)))
        .chain(Some(0))
        .collect();
    let info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
        pmszRequiredPrivileges: PWSTR(privileges.as_mut_ptr()),
    };
    // SAFETY: `info` and its list outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
            Some((&info as *const SERVICE_REQUIRED_PRIVILEGES_INFOW).cast()),
        )
    }
    .context("setting the required privileges")?;

    let mut actions = RESTART_DELAYS_MS.map(|delay| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: delay,
    });
    let info = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: FAILURE_RESET_SECONDS,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `info` and its actions outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&info as *const SERVICE_FAILURE_ACTIONSW).cast()),
        )
    }
    .context("setting the restart policy")?;
    // Also restart when the service stops itself with an error, not only when it crashes.
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: true.into(),
    };
    // SAFETY: `flag` outlives the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            Some((&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast()),
        )
    }
    .context("setting the restart policy for non-crash failures")
}

/// Start the service and wait until it reports running (it does so once its pipe exists, before the index is
/// built).
pub fn start() -> Result<()> {
    let manager = manager()?;
    let service = open_service(&manager)?.context("the service isn't installed")?;
    // SAFETY: the handle is live; no arguments.
    unsafe { StartServiceW(service.0, None) }.context("starting the service")?;
    let started = Instant::now();
    loop {
        let now = state(&service)?;
        if now == SERVICE_RUNNING {
            return Ok(());
        }
        if now == SERVICE_STOPPED {
            bail!(
                "the service stopped right after starting; see %ProgramData%\\Scout\\service.log"
            );
        }
        if started.elapsed() > STOP_TIMEOUT {
            bail!("the service didn't report running within {STOP_TIMEOUT:?}");
        }
        std::thread::sleep(POLL);
    }
}

/// Stop the service and delete it. Returns false when it wasn't installed.
pub fn delete() -> Result<bool> {
    stop()?;
    let manager = manager()?;
    let Some(service) = open_service(&manager)? else {
        return Ok(false);
    };
    // SAFETY: the handle is live; the service goes once every handle to it is closed.
    unsafe { DeleteService(service.0) }.context("deleting the service")?;
    Ok(true)
}
