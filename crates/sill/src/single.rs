//! One resident per app, decided by who owns the host window, not by a name alone.
//!
//! Peep, Glimpse, Stash, Scout, and Banners keep a named mutex so a second start can tell a copy is running, then
//! send it commands through its host window. Any program in the session can create that mutex first, so the name
//! alone proves nothing: an app would quit at sign-in believing it was running, and `open` or `quit` would go to an
//! impostor window of the same class. Here a copy counts as running only when a window of the host class belongs to
//! a process whose image is this app's exe (the running exe, its front copy, or its `-uia` resident sibling).
//!
//! A copy that has the name but no window yet (its supervisor is starting or restarting the app) must not be taken
//! for a squatter, or the next start runs a second copy. Windows has no documented way to ask who holds a mutex, so
//! `Claim::take` also makes a marker, a second mutex named for the mutex and the holder's process id
//! (`marker_name`). A start looks for a marker whose process runs this app's exe.
//!
//! A same-user program can still kill the app or fake an image path by running a copy of the exe from elsewhere;
//! that is outside this module's goal, which is only that squatting a name doesn't silently stop the app. A private
//! namespace would not help: a same-user squatter can create the namespace too (`docs/decisions.md`).

use crate::uiaccess::{front_of, resident_of};
use std::{
    env,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND},
        System::{
            ProcessStatus::EnumProcesses,
            Threading::{
                CreateMutexW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE},
    },
    core::{HSTRING, PCWSTR, PWSTR, Result},
};

/// How long a start waits for a held mutex to show a verified host window. It covers the app's own startup, the
/// span between `CreateMutexW` and the host window; past it, a mutex this app's own copy doesn't hold is taken to be
/// someone else's.
pub const RESIDENT_START_GRACE: Duration = Duration::from_secs(2);
/// How long a start waits in all when this app's own copy holds the mutex: long enough to pass a command on once a
/// slow start or a restart shows its window, short enough that a click isn't answered long after it.
pub const OWN_COPY_START_GRACE: Duration = Duration::from_secs(10);
/// How often the grace wait looks again.
pub const RESIDENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// UTF-16 units in the longest path Windows returns (the NTFS limit), the buffer `QueryFullProcessImageNameW`
/// fills.
const IMAGE_PATH_CAPACITY: usize = 32_768;
/// Room for this many process ids at first; `process_ids` doubles it until the list fits.
const PROCESS_IDS_CAPACITY: usize = 1_024;

/// This process's claim, held until it exits or calls `release`.
static CLAIM: Mutex<Option<Held>> = Mutex::new(None);

/// What a start found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// This app's own resident owns the host window `HWND` in process `pid`: send it the command and exit.
    Running(HWND, u32),
    /// This app's own copy holds the mutex but showed no host window in `OWN_COPY_START_GRACE`: exit without
    /// starting another, and say so if the person asked for something. Already logged.
    Starting,
    /// No resident: carry on as one, even when the mutex name is already taken.
    Become,
}

impl Claim {
    /// Decides whether a resident is running. No `mutex` at all means `Become` at once. A held mutex with a
    /// verified host window of `class` means `Running`. A held mutex without one gets `RESIDENT_START_GRACE` for the
    /// owner's window to appear. After that, `Become` (logging that another program holds the name) unless this
    /// app's own copy holds it, which gets until `OWN_COPY_START_GRACE` and then means `Starting`.
    pub fn decide(mutex: PCWSTR, class: PCWSTR, log: fn(&str)) -> Self {
        let outcome = settle(
            || Look {
                mutex_held: crate::uiaccess::mutex_exists(mutex),
                resident: resident(class),
            },
            || own_holder(mutex).is_some(),
            || thread::sleep(RESIDENT_POLL_INTERVAL),
        );
        match outcome {
            Settled::Running((hwnd, pid)) => Self::Running(hwnd, pid),
            Settled::Starting => {
                log(&format!(
                    "another copy is starting but showed no window in {} s; not starting a second one",
                    OWN_COPY_START_GRACE.as_secs()
                ));
                Self::Starting
            }
            Settled::Become { squatted } => {
                if squatted {
                    log("single-instance mutex held by another program; starting anyway");
                }
                Self::Become
            }
        }
    }

    /// Claims `mutex` for this process, the guard against two starts that both got past `decide`. `Become` means
    /// this process has it until it exits or calls `release`; with the other answers it holds nothing. A name
    /// already taken is another start or a squatter, and `decide` tells which.
    pub fn take(mutex: PCWSTR, class: PCWSTR, log: fn(&str)) -> Result<Self> {
        let (handle, name_taken) = Handle::create(mutex)?;
        if name_taken {
            let claim = Self::decide(mutex, class, log);
            if claim != Self::Become {
                return Ok(claim);
            }
        }
        let held = Held::mark(handle, mutex);
        if held.marker.is_none() {
            log("couldn't mark the single-instance mutex; a slow restart may get a second copy");
        }
        *CLAIM.lock().unwrap_or_else(PoisonError::into_inner) = Some(held);
        Ok(Self::Become)
    }
}

/// Gives up this process's claim, if it has one, while the process goes on: the supervisor's, when it stops
/// restarting the app and only its message is left, so the person can start the app again.
pub fn release() {
    *CLAIM.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// A mutex handle, closed on drop. The mutexes here are never locked; they only exist.
struct Handle(HANDLE);

// SAFETY: a kernel handle can be used and closed from any thread.
unsafe impl Send for Handle {}

impl Handle {
    /// Creates or opens the named mutex; true when it already existed.
    fn create(name: PCWSTR) -> Result<(Self, bool)> {
        // SAFETY: a plain call; the last error is read before anything else can set it.
        unsafe {
            let handle = CreateMutexW(None, false, name)?;
            Ok((Self(handle), GetLastError() == ERROR_ALREADY_EXISTS))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned here and closed once; there is nothing to do if that fails.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The app's mutex and the marker that says which process has it.
struct Held {
    _mutex: Handle,
    /// None when Windows refused it; the claim then works as it would against any other program's mutex.
    marker: Option<Handle>,
}

impl Held {
    /// Adds this process's marker to its handle on `name`.
    fn mark(mutex: Handle, name: PCWSTR) -> Self {
        let marker = marker_name(name, std::process::id());
        Self {
            _mutex: mutex,
            marker: Handle::create(PCWSTR(marker.as_ptr()))
                .ok()
                .map(|(handle, _)| handle),
        }
    }
}

/// The marker process `pid` holds beside `mutex`: `Local\StashSingleInstance.1234`.
fn marker_name(mutex: PCWSTR, pid: u32) -> HSTRING {
    // SAFETY: every caller passes a null-terminated name that outlives the call.
    let mutex = unsafe { mutex.to_hstring() };
    HSTRING::from(format!("{mutex}.{pid}"))
}

/// The process of this app's own copy that holds `mutex`, by its marker and its exe.
fn own_holder(mutex: PCWSTR) -> Option<u32> {
    let own = env::current_exe().ok()?;
    process_ids().into_iter().find(|&pid| {
        crate::uiaccess::mutex_exists(PCWSTR(marker_name(mutex, pid).as_ptr()))
            && image_path(pid).is_some_and(|image| same_app(&image, &own))
    })
}

/// Every process id in the system, or none when Windows won't say.
fn process_ids() -> Vec<u32> {
    let mut ids = vec![0u32; PROCESS_IDS_CAPACITY];
    loop {
        let capacity = size_of_val(ids.as_slice()) as u32;
        let mut filled = 0;
        // SAFETY: the buffer is `capacity` bytes long and outlives the call.
        if unsafe { EnumProcesses(ids.as_mut_ptr(), capacity, &mut filled) }.is_err() {
            return Vec::new();
        }
        // A full buffer may have left some out; the call doesn't say (Microsoft Learn, `EnumProcesses`).
        if filled < capacity {
            ids.truncate(filled as usize / size_of::<u32>());
            return ids;
        }
        ids.resize(ids.len() * 2, 0);
    }
}

/// The first window of `class`, top-level or message-only, owned by a process running this app's exe, with its
/// process id.
pub fn resident(class: PCWSTR) -> Option<(HWND, u32)> {
    let own = env::current_exe().ok()?;
    [None, Some(HWND_MESSAGE)]
        .into_iter()
        .flat_map(|parent| windows_of(parent, class))
        .find(|&(_, pid)| image_path(pid).is_some_and(|image| same_app(&image, &own)))
}

/// Every window of `class` under `parent` (`None` is the top level), with its process id.
fn windows_of(parent: Option<HWND>, class: PCWSTR) -> impl Iterator<Item = (HWND, u32)> {
    let mut after = None;
    std::iter::from_fn(move || {
        // SAFETY: plain enumeration calls; `after` is a handle this loop got from the previous call.
        let window = unsafe { FindWindowExW(parent, after, class, PCWSTR::null()) }.ok()?;
        after = Some(window);
        let mut pid = 0;
        // SAFETY: `pid` outlives the call.
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        Some((window, pid))
    })
}

/// The exe path of process `pid`, or `None` when it can't be opened or has gone. `PROCESS_QUERY_LIMITED_INFORMATION`
/// is enough even for a UIAccess resident.
fn image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: the handle is closed below; the buffer outlives the call and `length` is its capacity in and size out.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = vec![0u16; IMAGE_PATH_CAPACITY];
        let mut length = buffer.len() as u32;
        let queried = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        queried.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buffer[..length as usize],
        )))
    }
}

/// Whether `image` is `own` or its front or `-uia` sibling, compared case-insensitively after canonicalizing.
fn same_app(image: &Path, own: &Path) -> bool {
    let image = comparable(image);
    [own.to_path_buf(), front_of(own), resident_of(own)]
        .iter()
        .any(|candidate| comparable(candidate) == image)
}

/// A path in a form two spellings of one file share: canonical when the file exists, lower case, without the
/// `\\?\` prefix canonicalizing adds.
fn comparable(path: &Path) -> String {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = path.to_string_lossy().to_lowercase();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
}

/// One look at the mutex and the window, the input of `settle`.
struct Look<R> {
    mutex_held: bool,
    resident: Option<R>,
}

#[derive(Debug, PartialEq, Eq)]
enum Settled<R> {
    Running(R),
    /// This app's own copy held the mutex for the whole of its grace with no verified window.
    Starting,
    /// `squatted`: the mutex stayed held for the whole grace with no verified window, and not by this app.
    Become {
        squatted: bool,
    },
}

/// How many `RESIDENT_POLL_INTERVAL` sleeps fit in `grace`.
const fn polls_in(grace: Duration) -> u32 {
    (grace.as_millis() / RESIDENT_POLL_INTERVAL.as_millis()) as u32
}

/// The decision, free of Win32: looks, and while the mutex is held with no resident window, `sleep`s and looks
/// again, for `RESIDENT_START_GRACE`, and on to `OWN_COPY_START_GRACE` while `held_by_own_copy`.
fn settle<R>(
    mut look: impl FnMut() -> Look<R>,
    mut held_by_own_copy: impl FnMut() -> bool,
    mut sleep: impl FnMut(),
) -> Settled<R> {
    let mut waits = 0;
    let mut own_copy_seen = false;
    loop {
        let seen = look();
        if let Some(resident) = seen.resident {
            return Settled::Running(resident);
        }
        if !seen.mutex_held {
            return Settled::Become { squatted: false };
        }
        if waits >= polls_in(RESIDENT_START_GRACE) {
            if !held_by_own_copy() {
                // An own copy that has ended leaves the mutex to exist through `take`'s own handle: no squatter.
                return Settled::Become {
                    squatted: !own_copy_seen,
                };
            }
            own_copy_seen = true;
        }
        if waits == polls_in(OWN_COPY_START_GRACE) {
            return Settled::Starting;
        }
        waits += 1;
        sleep();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn the_app_s_own_exe_and_its_siblings_match() {
        let own = Path::new(r"C:\Program Files\Stash\stash.exe");
        assert!(same_app(own, own));
        assert!(same_app(
            Path::new(r"C:\Program Files\Stash\stash-uia.exe"),
            own
        ));
        let resident = Path::new(r"C:\Program Files\Stash\stash-uia.exe");
        assert!(same_app(
            Path::new(r"C:\Program Files\Stash\stash.exe"),
            resident
        ));
    }

    #[test]
    fn the_case_of_the_path_does_not_matter() {
        let own = Path::new(r"C:\Program Files\Stash\stash.exe");
        assert!(same_app(
            Path::new(r"c:\program files\STASH\Stash-UIA.EXE"),
            own
        ));
    }

    #[test]
    fn another_folder_or_another_program_does_not_match() {
        let own = Path::new(r"C:\Program Files\Stash\stash.exe");
        assert!(!same_app(Path::new(r"C:\Users\x\Downloads\stash.exe"), own));
        assert!(!same_app(
            Path::new(r"C:\Program Files\Stash\stasher.exe"),
            own
        ));
        assert!(!same_app(
            Path::new(r"C:\Program Files\Stash\peep.exe"),
            own
        ));
    }

    #[test]
    fn a_real_file_matches_through_a_different_spelling() {
        let own = env::current_exe().unwrap();
        let upper = PathBuf::from(own.to_string_lossy().to_uppercase());
        assert!(same_app(&upper, &own));
        assert!(same_app(&own.canonicalize().unwrap(), &own));
    }

    /// The last wait a holder that isn't this app gets, and the last one this app's own copy gets.
    const GRACE: u32 = polls_in(RESIDENT_START_GRACE);
    const OWN_GRACE: u32 = polls_in(OWN_COPY_START_GRACE);

    /// Settles with the window there after `resident_after` waits and this app's own copy holding the mutex until
    /// `own_until` waits; returns the answer and the number of waits.
    fn run_settle(held: bool, resident_after: Option<u32>, own_until: u32) -> (Settled<u32>, u32) {
        let waits = Cell::new(0);
        let outcome = settle(
            || Look {
                mutex_held: held,
                resident: resident_after
                    .filter(|&after| waits.get() >= after)
                    .map(|_| 7),
            },
            || waits.get() < own_until,
            || waits.set(waits.get() + 1),
        );
        (outcome, waits.get())
    }

    #[test]
    fn no_mutex_means_become_without_waiting() {
        assert_eq!(
            run_settle(false, None, 0),
            (Settled::Become { squatted: false }, 0)
        );
    }

    #[test]
    fn a_held_mutex_with_a_verified_window_is_running_at_once() {
        assert_eq!(run_settle(true, Some(0), 0), (Settled::Running(7), 0));
    }

    #[test]
    fn a_window_that_appears_within_the_grace_is_running() {
        assert_eq!(run_settle(true, Some(5), 0), (Settled::Running(7), 5));
    }

    #[test]
    fn another_program_s_mutex_with_no_window_becomes_after_the_grace() {
        assert_eq!(
            run_settle(true, None, 0),
            (Settled::Become { squatted: true }, GRACE)
        );
        // The window arriving on the last look still counts.
        assert_eq!(
            run_settle(true, Some(GRACE), 0),
            (Settled::Running(7), GRACE)
        );
        assert_eq!(
            run_settle(true, Some(GRACE + 1), 0),
            (Settled::Become { squatted: true }, GRACE)
        );
    }

    #[test]
    fn an_own_copy_slower_than_the_grace_never_gets_a_second_copy() {
        // The race: its supervisor holds the mutex, and its window comes after the 2 s a squatter gets.
        assert_eq!(
            run_settle(true, Some(GRACE + 1), u32::MAX),
            (Settled::Running(7), GRACE + 1)
        );
        assert_eq!(
            run_settle(true, None, u32::MAX),
            (Settled::Starting, OWN_GRACE)
        );
    }

    #[test]
    fn an_own_copy_that_ends_during_the_wait_is_replaced_quietly() {
        assert_eq!(
            run_settle(true, None, GRACE + 3),
            (Settled::Become { squatted: false }, GRACE + 3)
        );
    }

    #[test]
    fn a_mutex_released_during_the_grace_becomes_quietly() {
        let looks = Cell::new(0);
        let outcome = settle(
            || {
                looks.set(looks.get() + 1);
                Look {
                    mutex_held: looks.get() < 3,
                    resident: None::<u32>,
                }
            },
            || false,
            || {},
        );
        assert_eq!(outcome, Settled::Become { squatted: false });
    }

    #[test]
    fn the_graces_in_polls() {
        assert_eq!((GRACE, OWN_GRACE), (40, 200));
    }

    /// A mutex name no other test or run uses.
    fn test_mutex(name: &str) -> HSTRING {
        HSTRING::from(format!(
            "Local\\SillSingleTest.{name}.{}",
            std::process::id()
        ))
    }

    #[test]
    fn only_a_marked_mutex_has_an_own_holder() {
        let name = test_mutex("marked");
        let name = PCWSTR(name.as_ptr());
        let (mutex, taken) = Handle::create(name).unwrap();
        assert!(!taken);
        assert_eq!(own_holder(name), None, "a squatter leaves no marker");
        let held = Held::mark(mutex, name);
        assert_eq!(own_holder(name), Some(std::process::id()));
        drop(held);
        assert_eq!(own_holder(name), None);
        assert!(!crate::uiaccess::mutex_exists(name));
    }

    #[test]
    fn a_marker_for_another_program_s_process_does_not_count() {
        let name = test_mutex("foreign");
        let name = PCWSTR(name.as_ptr());
        let own = env::current_exe().unwrap();
        // Any process this one may look at that runs another exe (the test's own parent, at least).
        let other = process_ids()
            .into_iter()
            .find(|&pid| image_path(pid).is_some_and(|image| !same_app(&image, &own)))
            .unwrap();
        let _marker = Handle::create(PCWSTR(marker_name(name, other).as_ptr())).unwrap();
        assert_eq!(own_holder(name), None);
    }

    #[test]
    fn a_free_name_is_taken_and_released() {
        let name = test_mutex("take");
        let name = PCWSTR(name.as_ptr());
        let class = windows::core::w!("SillSingleTestNoSuchClass");
        assert_eq!(Claim::take(name, class, |_| {}).unwrap(), Claim::Become);
        assert_eq!(own_holder(name), Some(std::process::id()));
        release();
        assert!(!crate::uiaccess::mutex_exists(name));
    }

    #[test]
    fn no_window_of_an_unused_class_is_found() {
        assert!(resident(windows::core::w!("SillSingleTestNoSuchClass")).is_none());
    }
}
