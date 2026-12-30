//! The uiAccess hand-off. Stash, Glimpse, Peep, and Scout install two copies of one build in
//! `C:\Program Files\<App>`: `<app>.exe`, the front copy (byte-identical to the build, `uiAccess="false"` in its
//! manifest), and `<app>-uia.exe`, the resident copy, whose manifest says `uiAccess="true"` and which the install
//! signs with a machine-local certificate (`scripts/uiaccess-install.psm1`). Windows gives the resident's token
//! UIAccess, so its keys, windows, and pastes reach elevated windows without an admin token.
//!
//! Windows refuses to start a uiAccess exe through `CreateProcess` (error 740, `ERROR_ELEVATION_REQUIRED`), so
//! every terminal command, script, Run-key start, and shortcut runs the front copy, and the front copy hands
//! off here when it would become the resident. Dev and test builds in `target/` have no `-uia` sibling and stay as
//! they are.

use std::{
    env,
    ffi::{OsStr, OsString},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, HWND},
        Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenUIAccess,
        },
        System::{
            Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
            },
            Threading::{
                GetCurrentProcess, OpenMutexW, OpenProcessToken, SYNCHRONIZATION_SYNCHRONIZE,
            },
        },
        UI::{
            Shell::{
                SEE_MASK_FLAG_NO_UI, SEE_MASK_NO_CONSOLE, SEE_MASK_NOASYNC,
                SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
            },
            WindowsAndMessaging::{ChangeWindowMessageFilterEx, MSGFLT_ALLOW, SW_SHOWNORMAL},
        },
    },
    core::{Error, PCWSTR, w},
};

/// Added to the front copy's file stem to name the resident copy (`stash.exe` and `stash-uia.exe`).
pub const COPY_SUFFIX: &str = "-uia";
/// Added to the resident's command line by the hand-off: the loop guard. A resident that still isn't one with it
/// present says why and exits instead of handing off again.
pub const HANDED_OFF_FLAG: &str = "--handed-off";

/// What `enter_resident` decided.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    /// Carry on as the resident.
    Stay,
    /// The resident copy was started with this command line; exit 0.
    HandedOff,
    /// The hand-off couldn't happen and the user was told; exit `supervise::NO_RESTART_EXIT_CODE`.
    Failed,
}

impl Entry {
    /// The code to exit with now, or `None` to carry on. Lets a caller write one `if let`.
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Stay => None,
            Self::HandedOff => Some(0),
            Self::Failed => Some(crate::supervise::NO_RESTART_EXIT_CODE),
        }
    }
}

/// Whether this process's token has UIAccess (`TokenUIAccess`, a DWORD flag).
pub fn active() -> bool {
    token_u32(TokenUIAccess).is_some_and(|flag| flag != 0)
}

/// True, after logging why, when this process holds UIAccess: a one-shot command that opens a file it is handed
/// (Peep's `view` and `open`, Glimpse's `markup`) belongs to the normal-rights front copy, and refusing it in the
/// resident copy keeps other programs from handing a file straight to a parser that can drive elevated windows.
pub fn refuse_one_shot(command: &str, log: fn(&str)) -> bool {
    let refuse = active();
    if refuse {
        log(&format!(
            "{command}: refused in the uiAccess copy; start it from the front copy"
        ));
    }
    refuse
}

/// Whether this process runs with the full admin token (`TokenElevation`'s `TokenIsElevated`).
pub fn elevated() -> bool {
    token_u32(TokenElevation).is_some_and(|flag| flag != 0)
}

/// Reads a token information class whose value is one DWORD (`TokenUIAccess`, and `TOKEN_ELEVATION`, a struct
/// holding one DWORD).
fn token_u32(class: windows::Win32::Security::TOKEN_INFORMATION_CLASS) -> Option<u32> {
    const _: () = assert!(size_of::<TOKEN_ELEVATION>() == size_of::<u32>());
    // SAFETY: the token handle is closed below; the buffer is a u32 the call fills.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut value = 0u32;
        let mut needed = 0;
        let read = GetTokenInformation(
            token,
            class,
            Some((&raw mut value).cast()),
            size_of::<u32>() as u32,
            &mut needed,
        );
        let _ = CloseHandle(token);
        read.ok().map(|()| value)
    }
}

/// The front copy's path: the running exe with `COPY_SUFFIX` taken off its stem. What every user-facing start
/// (the Run value, the markup editor, a script) names, since the resident copy can't be started by CreateProcess.
pub fn front_exe() -> std::io::Result<PathBuf> {
    Ok(front_of(&env::current_exe()?))
}

/// The resident copy's path: the front copy's stem with `COPY_SUFFIX`, in the same folder.
pub fn resident_exe() -> std::io::Result<PathBuf> {
    Ok(resident_of(&env::current_exe()?))
}

fn is_copy(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.to_ascii_lowercase().ends_with(COPY_SUFFIX))
}

pub(crate) fn front_of(exe: &Path) -> PathBuf {
    if !is_copy(exe) {
        return exe.to_path_buf();
    }
    let stem = exe.file_stem().and_then(OsStr::to_str).unwrap_or_default();
    let front = &stem[..stem.len() - COPY_SUFFIX.len()];
    with_stem(exe, front)
}

pub(crate) fn resident_of(exe: &Path) -> PathBuf {
    let front = front_of(exe);
    let stem = front
        .file_stem()
        .map(OsStr::to_string_lossy)
        .unwrap_or_default();
    with_stem(&front, &format!("{stem}{COPY_SUFFIX}"))
}

fn with_stem(exe: &Path, stem: &str) -> PathBuf {
    let mut name = OsString::from(stem);
    if let Some(extension) = exe.extension() {
        name.push(".");
        name.push(extension);
    }
    exe.with_file_name(name)
}

/// Whether another process holds the named mutex: the probe for a running resident before deciding to become one.
/// A mutex the resident made is still visible from a lower-integrity process; access denied means it exists.
pub fn mutex_exists(name: PCWSTR) -> bool {
    // SAFETY: the handle, when there is one, is closed at once.
    unsafe {
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, name) {
            Ok(handle) => {
                let _ = CloseHandle(handle);
                true
            }
            Err(error) => error.code() == ERROR_ACCESS_DENIED.to_hresult(),
        }
    }
}

/// The facts the hand-off decides from, gathered once so `plan` stays a pure function.
#[derive(Clone, Copy, Debug)]
struct Situation {
    /// A `-uia` copy sits beside the running exe (false for a build in `target/`).
    installed: bool,
    /// The running exe is the `-uia` copy.
    is_copy: bool,
    /// `active()`.
    ui_access: bool,
    /// `elevated()`.
    elevated: bool,
    /// `HANDED_OFF_FLAG` is on the command line.
    handed_off: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Stay,
    /// Start the resident copy directly (`ShellExecuteEx`); its token keeps this process's limited rights.
    Start,
    /// Start the resident copy through the desktop's Explorer: a uiAccess exe started from an elevated process
    /// gets the full admin token as well as UIAccess, and one started by Explorer gets the limited token.
    StartThroughExplorer,
    Fail(&'static str),
}

fn plan(s: Situation) -> Plan {
    if !s.installed {
        return Plan::Stay;
    }
    if s.is_copy && s.ui_access && !s.elevated {
        return Plan::Stay;
    }
    if s.handed_off {
        return Plan::Fail(if s.elevated {
            "it was handed off and still runs with administrator rights"
        } else {
            "Windows blocked part of the installed app. Reinstall it"
        });
    }
    if s.elevated {
        return Plan::StartThroughExplorer;
    }
    if s.is_copy {
        // Started some other way than the hand-off and without UIAccess; there is no non-UIAccess resident.
        return Plan::Fail("Windows blocked part of the installed app. Reinstall it");
    }
    Plan::Start
}

/// Call at the point an app has decided to become the resident: after command parsing, after `mutex_exists`
/// found no resident, and before `supervise::run` and `CreateMutexW`. `app` titles the failure message, which also
/// goes to `log`. The resident gets this process's arguments plus `HANDED_OFF_FLAG`.
pub fn enter_resident(app: &str, log: fn(&str)) -> Entry {
    let Ok(exe) = env::current_exe() else {
        return Entry::Stay;
    };
    let resident = resident_of(&exe);
    let mut arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let situation = Situation {
        installed: resident.is_file(),
        is_copy: is_copy(&exe),
        ui_access: active(),
        elevated: elevated(),
        handed_off: arguments.iter().any(|a| a == HANDED_OFF_FLAG),
    };
    arguments.push(HANDED_OFF_FLAG.into());
    let started = match plan(situation) {
        Plan::Stay => return Entry::Stay,
        Plan::Fail(reason) => Err(reason.to_owned()),
        Plan::Start => start(&resident, &arguments).map(|process| {
            // SAFETY: the handle `start` returned is this function's to close.
            unsafe {
                let _ = CloseHandle(process);
            }
        }),
        Plan::StartThroughExplorer => {
            crate::launch::run(&resident.to_string_lossy(), &join_arguments(&arguments)).map_err(
                |e| {
                    format!(
                        "Explorer couldn't start {}: {}",
                        resident.display(),
                        e.message()
                    )
                },
            )
        }
    };
    match started {
        Ok(()) => {
            log(&format!("handed off to {}", resident.display()));
            Entry::HandedOff
        }
        Err(reason) => {
            let text = format!("{app} couldn't start: {reason}.");
            log(&text);
            crate::message::show(app, &text, crate::message::Icon::Error);
            Entry::Failed
        }
    }
}

/// Starts `path` with `arguments` through `ShellExecuteExW` and returns its process handle, which the caller
/// closes. Unlike `CreateProcess` this can start a uiAccess exe; the handle works for a job object, a wait,
/// `GetExitCodeProcess`, and `TerminateProcess`. A console child shares this process's console
/// (`SEE_MASK_NO_CONSOLE`) instead of opening a new window, as `Command` did for debug builds.
pub fn start(path: &Path, arguments: &[OsString]) -> std::result::Result<HANDLE, String> {
    let file = wide(path.as_os_str());
    let parameters = wide(OsStr::new(&join_arguments(arguments)));
    // ShellExecuteEx may hand the request to shell extensions, which need COM on this thread; balance only a
    // successful initialization (S_FALSE included), never one another mode already owns.
    // SAFETY: the init is matched by the uninit below on the same thread.
    let com =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS
            | SEE_MASK_FLAG_NO_UI
            | SEE_MASK_NOASYNC
            | SEE_MASK_NO_CONSOLE,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call.
    let result = unsafe { ShellExecuteExW(&mut info) };
    if com {
        unsafe { CoUninitialize() };
    }
    result.map_err(|e: Error| format!("couldn't start {}: {}", path.display(), e.message()))?;
    if info.hProcess.is_invalid() {
        return Err(format!("starting {} returned no process", path.display()));
    }
    Ok(info.hProcess)
}

/// Lets these messages from lower-integrity processes reach `hwnd` (`ChangeWindowMessageFilterEx`, this window
/// only). A uiAccess resident is High integrity for an admin account, so without this the front copy's `quit`,
/// `open`, and the like fail with access denied. Failures go to `log`.
pub fn allow_messages(hwnd: HWND, messages: &[u32], log: fn(&str)) {
    for &message in messages {
        // SAFETY: a plain call on the caller's own window.
        if let Err(error) =
            unsafe { ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, None) }
        {
            log(&format!(
                "couldn't let message {message:#06x} through from normal-rights processes: {error}"
            ));
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// Joins arguments into one command line that `CommandLineToArgvW` (and Rust's `args_os`) splits back into the
/// same list.
pub fn join_arguments(arguments: &[OsString]) -> String {
    arguments
        .iter()
        .map(|a| quote_argument(&a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quotes one argument by `CommandLineToArgvW`'s rules: an argument with no space, tab, or quote (and not empty)
/// goes as is; otherwise it is wrapped in quotes, each quote inside is escaped with a backslash, and the
/// backslashes before a quote (or before the closing quote) are doubled. Rules: Microsoft's "Parsing C++
/// command-line arguments" and Daniel Colascione's "Everyone quotes command line arguments the wrong way".
pub fn quote_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in argument.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW},
        core::HSTRING,
    };

    /// Splits `line` the way a started process would (`CommandLineToArgvW`), dropping the program name.
    fn split(line: &str) -> Vec<String> {
        let text = HSTRING::from(format!("prog.exe {line}"));
        let mut count = 0;
        // SAFETY: the array CommandLineToArgvW returns is read, then freed with LocalFree as documented.
        unsafe {
            let argv = CommandLineToArgvW(&text, &mut count);
            assert!(!argv.is_null());
            let words = (1..count as usize)
                .map(|i| (*argv.add(i)).to_string().unwrap())
                .collect();
            LocalFree(Some(windows::Win32::Foundation::HLOCAL(argv.cast())));
            words
        }
    }

    #[test]
    fn quoted_arguments_round_trip_through_command_line_to_argv() {
        let cases = [
            "plain",
            "",
            "with space",
            r"C:\Program Files\Stash\",
            r#"say "hi""#,
            r#"back\"slash"#,
            r"trailing\\",
            "tab\there",
            r"\\server\share\a b",
            "--handed-off",
        ];
        let arguments: Vec<OsString> = cases.iter().map(OsString::from).collect();
        assert_eq!(split(&join_arguments(&arguments)), cases);
        for case in cases {
            assert_eq!(split(&quote_argument(case)), [case], "{case:?}");
        }
    }

    #[test]
    fn front_and_resident_names_map_both_ways() {
        let front = Path::new(r"C:\Program Files\Stash\stash.exe");
        let resident = Path::new(r"C:\Program Files\Stash\stash-uia.exe");
        assert_eq!(front_of(front), front);
        assert_eq!(front_of(resident), front);
        assert_eq!(resident_of(front), resident);
        assert_eq!(resident_of(resident), resident);
        assert!(is_copy(resident) && !is_copy(front));
        assert_eq!(
            resident_of(Path::new(r"D:\t\scout-cli.exe")),
            Path::new(r"D:\t\scout-cli-uia.exe")
        );
    }

    fn situation() -> Situation {
        Situation {
            installed: true,
            is_copy: false,
            ui_access: false,
            elevated: false,
            handed_off: false,
        }
    }

    #[test]
    fn the_hand_off_table() {
        let dev = Situation {
            installed: false,
            elevated: true,
            ..situation()
        };
        assert_eq!(plan(dev), Plan::Stay);
        let resident = Situation {
            is_copy: true,
            ui_access: true,
            handed_off: true,
            ..situation()
        };
        assert_eq!(plan(resident), Plan::Stay);
        assert_eq!(plan(situation()), Plan::Start);
        assert_eq!(
            plan(Situation {
                elevated: true,
                ..situation()
            }),
            Plan::StartThroughExplorer
        );
        let elevated_copy = Situation {
            is_copy: true,
            ui_access: true,
            elevated: true,
            ..situation()
        };
        assert_eq!(plan(elevated_copy), Plan::StartThroughExplorer);
        assert!(matches!(
            plan(Situation {
                handed_off: true,
                ..elevated_copy
            }),
            Plan::Fail(_)
        ));
        assert!(matches!(
            plan(Situation {
                handed_off: true,
                ..situation()
            }),
            Plan::Fail(_)
        ));
        assert!(matches!(
            plan(Situation {
                is_copy: true,
                ..situation()
            }),
            Plan::Fail(_)
        ));
    }
}
