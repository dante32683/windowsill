//! One resident per app, decided by who owns the host window, not by a name alone.
//!
//! Peep, Glimpse, Stash, Scout, and Banners keep a named mutex so a second start can tell a copy is running, then
//! send it commands through its host window. Any program in the session can create that mutex first, so the name
//! alone proves nothing: an app would quit at sign-in believing it was running, and `open` or `quit` would go to an
//! impostor window of the same class. Here a copy counts as running only when a window of the host class belongs to
//! a process whose image is this app's exe (the running exe, its front copy, or its `-uia` resident sibling).
//!
//! A same-user program can still kill the app or fake an image path by running a copy of the exe from elsewhere;
//! that is outside this module's goal, which is only that squatting a name doesn't silently stop the app. A private
//! namespace would not help: a same-user squatter can create the namespace too (`docs/decisions.md`).

use crate::uiaccess::{front_of, resident_of};
use std::{
    env,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND},
        System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE},
    },
    core::{PCWSTR, PWSTR},
};

/// How long a start waits for a held mutex to show a verified host window. It covers the app's own startup, the
/// span between `CreateMutexW` and the host window (Glimpse's "starting, try again" case); past it the mutex is
/// taken to be someone else's.
pub const RESIDENT_START_GRACE: Duration = Duration::from_secs(2);
/// How often the grace wait looks again.
pub const RESIDENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// UTF-16 units in the longest path Windows returns (the NTFS limit), the buffer `QueryFullProcessImageNameW`
/// fills.
const IMAGE_PATH_CAPACITY: usize = 32_768;

/// What a start found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// This app's own resident owns the host window `HWND` in process `pid`: send it the command and exit.
    Running(HWND, u32),
    /// No resident: carry on as one, even when the mutex name is already taken.
    Become,
}

impl Claim {
    /// Decides whether a resident is running. No `mutex` at all means `Become` at once. A held mutex with a
    /// verified host window of `class` means `Running`. A held mutex without one gets `RESIDENT_START_GRACE` for the
    /// owner's window to appear, then `Become`, logging that another program holds the name.
    pub fn decide(mutex: PCWSTR, class: PCWSTR, log: fn(&str)) -> Self {
        let outcome = settle(
            || Look {
                mutex_held: crate::uiaccess::mutex_exists(mutex),
                resident: resident(class),
            },
            || thread::sleep(RESIDENT_POLL_INTERVAL),
            polls_in_grace(),
        );
        match outcome {
            Settled::Running((hwnd, pid)) => Self::Running(hwnd, pid),
            Settled::Become { squatted } => {
                if squatted {
                    log("single-instance mutex held by another program; starting anyway");
                }
                Self::Become
            }
        }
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
    /// `squatted`: the mutex stayed held for the whole grace with no verified window.
    Become {
        squatted: bool,
    },
}

fn polls_in_grace() -> u32 {
    (RESIDENT_START_GRACE.as_millis() / RESIDENT_POLL_INTERVAL.as_millis()) as u32
}

/// The decision, free of Win32: looks, and while the mutex is held with no resident window, `sleep`s and looks
/// again, up to `max_waits` times.
fn settle<R>(
    mut look: impl FnMut() -> Look<R>,
    mut sleep: impl FnMut(),
    max_waits: u32,
) -> Settled<R> {
    let mut waits = 0;
    loop {
        let seen = look();
        if let Some(resident) = seen.resident {
            return Settled::Running(resident);
        }
        if !seen.mutex_held {
            return Settled::Become { squatted: false };
        }
        if waits == max_waits {
            return Settled::Become { squatted: true };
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

    fn run_settle(held: bool, resident_after: Option<u32>, max_waits: u32) -> (Settled<u32>, u32) {
        let looks = Cell::new(0);
        let sleeps = Cell::new(0);
        let outcome = settle(
            || {
                looks.set(looks.get() + 1);
                Look {
                    mutex_held: held,
                    resident: resident_after
                        .filter(|&after| looks.get() > after)
                        .map(|_| 7),
                }
            },
            || sleeps.set(sleeps.get() + 1),
            max_waits,
        );
        (outcome, sleeps.get())
    }

    #[test]
    fn no_mutex_means_become_without_waiting() {
        assert_eq!(
            run_settle(false, None, 40),
            (Settled::Become { squatted: false }, 0)
        );
    }

    #[test]
    fn a_held_mutex_with_a_verified_window_is_running_at_once() {
        assert_eq!(run_settle(true, Some(0), 40), (Settled::Running(7), 0));
    }

    #[test]
    fn a_window_that_appears_within_the_grace_is_running() {
        assert_eq!(run_settle(true, Some(5), 40), (Settled::Running(7), 5));
    }

    #[test]
    fn a_held_mutex_with_no_window_becomes_after_the_grace() {
        assert_eq!(
            run_settle(true, None, 40),
            (Settled::Become { squatted: true }, 40)
        );
        // The window arriving on the last look still counts.
        assert_eq!(run_settle(true, Some(40), 40), (Settled::Running(7), 40));
        assert_eq!(
            run_settle(true, Some(41), 40),
            (Settled::Become { squatted: true }, 40)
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
            || {},
            40,
        );
        assert_eq!(outcome, Settled::Become { squatted: false });
    }

    #[test]
    fn the_grace_is_forty_polls() {
        assert_eq!(polls_in_grace(), 40);
    }

    #[test]
    fn no_window_of_an_unused_class_is_found() {
        assert!(resident(windows::core::w!("SillSingleTestNoSuchClass")).is_none());
    }
}
