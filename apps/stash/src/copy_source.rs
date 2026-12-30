//! Which app a clipboard update came from, also when that app closes.
//!
//! When the window that owns the clipboard goes away, Windows announces the clipboard once more: same content, no owner.
//! Taken as a new copy, it would be credited to whatever is in front, and `"neverSave"` would save what it had skipped. A
//! closing app can also render its text but not its private marker (`clip::marked_private`), so a private copy would come
//! back as an ordinary one.
//!
//! The old window usually still exists at that moment: in 19 of 20 closes it went 0.1 to 36 ms after the announcement
//! arrived (a plain Win32 owner, immediate and delayed data, in a 4-core VM, 2026-12-19; Notepad does the same). So an
//! update without an owner is judged again once the copy has settled, when a closing window is gone.

use crate::{clip, paste_as};
use windows::{
    Win32::{
        Foundation::{FILETIME, HANDLE, HWND, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow},
    },
    core::Owned,
};

/// An update without an owner this soon after the last owner went is that owner's closing announcement. Windows posts
/// it as the window goes; the rest is room for the settle time and a busy app thread. A program that copies without
/// an owner in this time is taken for the closed app, which errs toward not saving.
const CLOSE_ANNOUNCEMENT_MS: u64 = 2_000;

/// What is known about the last owner when an update without an owner arrives. Times are Unix milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LastOwner {
    window_open: bool,
    /// When its process ended, or None while it runs or when Windows won't say.
    exited_at: Option<u64>,
    /// When its closing announcement was first seen.
    announced_at: Option<u64>,
    /// Its copy is dealt with: in the history, or on the clipboard since before Stash started.
    read: bool,
}

#[derive(Debug, PartialEq)]
enum Update {
    /// Someone copied: the owner, or the app in front when there's no owner.
    Copy,
    /// No owner, and the last owner's window is open: it may be closing right now. Judged again once settled.
    Unsure,
    /// The last owner closed, and its copy was already read: nothing to do.
    ClosedAfterRead,
    /// The last owner closed before its copy was read, or the copy was skipped: it still belongs to that app.
    ClosedBeforeRead,
}

/// `settled` says the clipboard has been quiet for the settle time since the update (`reader::COPY_SETTLE_MS`).
fn judge(has_owner: bool, last: Option<LastOwner>, now: u64, settled: bool) -> Update {
    let Some(last) = last.filter(|_| !has_owner) else { return Update::Copy };
    if last.window_open {
        return if settled { Update::Copy } else { Update::Unsure };
    }
    // A running process whose window is gone, not announced before: this update is the announcement.
    let closed_at = last.announced_at.or(last.exited_at).unwrap_or(now);
    if now.saturating_sub(closed_at) > CLOSE_ANNOUNCEMENT_MS {
        Update::Copy
    } else if last.read {
        Update::ClosedAfterRead
    } else {
        Update::ClosedBeforeRead
    }
}

/// The app whose window owned the clipboard at the last update.
struct Owner {
    window: HWND,
    process_id: u32,
    /// Kept open so the exit time can still be read after the process ends. None when Windows refuses it.
    process: Option<Owned<HANDLE>>,
    source: String,
    /// The copy had a private marker when it was announced.
    private: bool,
    announced_at: Option<u64>,
    /// An update without an owner came while the window was open, and waits for `CopySource::settled`.
    unsure: bool,
    read: bool,
}

impl Owner {
    fn of(window: HWND, read: bool) -> Self {
        let process_id = process_of(window);
        // SAFETY: the new handle is owned here and closed once, on drop.
        let process = (process_id != 0)
            .then(|| unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).map(|h| Owned::new(h)).ok() })
            .flatten();
        Self {
            window,
            process_id,
            source: process.as_ref().map(|process| clip::exe_of_process(**process)).unwrap_or_default(),
            process,
            private: clip::may_be_private(),
            announced_at: None,
            unsure: false,
            read,
        }
    }

    fn state(&self) -> LastOwner {
        // The process check catches a window handle that Windows gave to another app.
        let window_open = unsafe { IsWindow(Some(self.window)).as_bool() } && process_of(self.window) == self.process_id;
        let exited_at = self.process.as_ref().and_then(|process| exit_time(**process));
        LastOwner { window_open, exited_at, announced_at: self.announced_at, read: self.read }
    }
}

fn process_of(window: HWND) -> u32 {
    let mut process_id = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    process_id
}

/// When the process ended, in Unix milliseconds. The exit code is asked first, since the exit time means nothing while
/// the process runs (GetProcessTimes, Microsoft Learn).
fn exit_time(process: HANDLE) -> Option<u64> {
    let mut code = 0;
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    unsafe {
        GetExitCodeProcess(process, &mut code).ok()?;
        if code == STILL_ACTIVE.0 as u32 {
            return None;
        }
        GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
    }
    paste_as::unix_ms(exited)
}

/// An update worth reading, and who made it.
#[derive(Debug, PartialEq)]
pub struct Credit {
    pub source: String,
    /// The app closed, and its copy was private before that.
    pub private: bool,
    /// The app closed, or may have, so a read under way may see the copy without its private marker.
    pub closed: bool,
    /// `source` is the app in front, and only right if the last owner isn't closing: ask `settled` before reading.
    pub unsure: bool,
}

/// Remembers the clipboard's owner between updates, skipped ones included.
#[derive(Default)]
pub struct CopySource(Option<Owner>);

impl CopySource {
    /// At start the clipboard may hold a copy whose app is still open. Stash doesn't read it, so its closing
    /// announcement isn't read either.
    pub fn at_start() -> Self {
        Self(clip::owner().map(|window| Owner::of(window, true)))
    }

    /// Who made the update that just arrived, or None when it only repeats a copy already read.
    pub fn credit(&mut self, now: u64) -> Option<Credit> {
        self.decide(now, false, None)
    }

    /// Who made an unsure update, now that the copy has settled. It arrived at `time`, with `front` in front.
    pub fn settled(&mut self, time: u64, front: String) -> Option<Credit> {
        if let Some(owner) = &mut self.0 {
            owner.unsure = false;
        }
        self.decide(time, true, Some(front))
    }

    /// Whether the settling copy's app is still to be decided, by `settled`.
    pub fn unsure(&self) -> bool {
        self.0.as_ref().is_some_and(|owner| owner.unsure)
    }

    fn decide(&mut self, now: u64, settled: bool, front: Option<String>) -> Option<Credit> {
        let window = clip::owner();
        let front = || front.unwrap_or_else(clip::front_app);
        match judge(window.is_some(), self.0.as_ref().map(Owner::state), now, settled) {
            Update::Copy => {
                self.0 = window.map(|window| Owner::of(window, false));
                let source = self.0.as_ref().map_or_else(front, |owner| owner.source.clone());
                Some(Credit { source, private: false, closed: false, unsure: false })
            }
            Update::Unsure => {
                let owner = self.0.as_mut()?;
                owner.announced_at = Some(now);
                owner.unsure = true;
                Some(Credit { source: front(), private: false, closed: true, unsure: true })
            }
            closed => {
                let owner = self.0.as_mut()?;
                owner.announced_at.get_or_insert(now);
                (closed == Update::ClosedBeforeRead).then(|| Credit {
                    source: owner.source.clone(),
                    private: owner.private,
                    closed: true,
                    unsure: false,
                })
            }
        }
    }

    /// The newest copy was read.
    pub fn read(&mut self) {
        if let Some(owner) = &mut self.0 {
            owner.read = true;
        }
    }

    /// Stash wrote the clipboard itself, so the last owner's close is no longer announced.
    pub fn forget(&mut self) {
        self.0 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000_000;
    const AN_HOUR_AGO: u64 = NOW - 3_600_000;
    const CLOSED: LastOwner = LastOwner { window_open: false, exited_at: None, announced_at: None, read: false };
    const SETTLE: u64 = crate::reader::COPY_SETTLE_MS as u64;

    /// As an update arrives.
    fn judge(has_owner: bool, last: Option<LastOwner>, now: u64) -> Update {
        super::judge(has_owner, last, now, false)
    }

    #[test]
    fn an_update_with_an_owner_is_a_copy_whatever_came_before() {
        assert_eq!(judge(true, None, NOW), Update::Copy);
        assert_eq!(judge(true, Some(CLOSED), NOW), Update::Copy);
    }

    #[test]
    fn without_an_owner_the_app_in_front_copied_when_the_last_owner_is_unknown_or_stays_open() {
        assert_eq!(judge(false, None, NOW), Update::Copy);
        for read in [false, true] {
            let open = Some(LastOwner { window_open: true, announced_at: Some(NOW - SETTLE), read, ..CLOSED });
            assert_eq!(super::judge(false, open, NOW, true), Update::Copy);
        }
    }

    #[test]
    fn a_window_still_open_when_its_closing_is_announced_is_judged_once_settled() {
        // Windows posts the announcement up to 36 ms before the window is gone.
        for (read, then) in [(false, Update::ClosedBeforeRead), (true, Update::ClosedAfterRead)] {
            assert_eq!(judge(false, Some(LastOwner { window_open: true, read, ..CLOSED }), NOW - SETTLE), Update::Unsure);
            let gone = LastOwner { announced_at: Some(NOW - SETTLE), read, ..CLOSED };
            assert_eq!(super::judge(false, Some(gone), NOW, true), then);
        }
    }

    #[test]
    fn a_window_that_just_went_still_owns_its_copy() {
        // The process usually still runs when the announcement arrives; a fast one has ended.
        assert_eq!(judge(false, Some(CLOSED), NOW), Update::ClosedBeforeRead);
        assert_eq!(judge(false, Some(LastOwner { exited_at: Some(NOW - 20), ..CLOSED }), NOW), Update::ClosedBeforeRead);
        // A clock set back between the two can't turn it into a new copy.
        assert_eq!(judge(false, Some(LastOwner { exited_at: Some(NOW + 500), ..CLOSED }), NOW), Update::ClosedBeforeRead);
    }

    #[test]
    fn a_copy_already_read_is_not_read_again_when_its_app_closes() {
        assert_eq!(judge(false, Some(LastOwner { read: true, ..CLOSED }), NOW), Update::ClosedAfterRead);
    }

    #[test]
    fn a_repeated_announcement_is_the_same_one() {
        let announced = LastOwner { announced_at: Some(NOW - 5), ..CLOSED };
        assert_eq!(judge(false, Some(announced), NOW), Update::ClosedBeforeRead);
        assert_eq!(judge(false, Some(LastOwner { read: true, ..announced }), NOW), Update::ClosedAfterRead);
    }

    #[test]
    fn an_app_closed_a_while_ago_does_not_claim_a_new_copy() {
        // Ended without an announcement, which a process that just exits does.
        assert_eq!(judge(false, Some(LastOwner { exited_at: Some(AN_HOUR_AGO), ..CLOSED }), NOW), Update::Copy);
        // Announced long ago, with its process still running, or ended since.
        let announced = LastOwner { announced_at: Some(AN_HOUR_AGO), ..CLOSED };
        assert_eq!(judge(false, Some(announced), NOW), Update::Copy);
        assert_eq!(judge(false, Some(LastOwner { exited_at: Some(NOW), ..announced }), NOW), Update::Copy);
    }

    #[test]
    fn the_announcement_window_ends_after_its_limit() {
        let at = |ms| Some(LastOwner { exited_at: Some(NOW - ms), ..CLOSED });
        assert_eq!(judge(false, at(CLOSE_ANNOUNCEMENT_MS), NOW), Update::ClosedBeforeRead);
        assert_eq!(judge(false, at(CLOSE_ANNOUNCEMENT_MS + 1), NOW), Update::Copy);
    }

    #[test]
    fn a_running_process_has_no_exit_time_and_an_ended_one_does() {
        // SAFETY: the pseudo handle needs no closing.
        assert_eq!(exit_time(unsafe { windows::Win32::System::Threading::GetCurrentProcess() }), None);
        use std::os::windows::io::AsRawHandle;
        let mut child = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        child.wait().unwrap();
        let exited = exit_time(HANDLE(child.as_raw_handle())).unwrap();
        assert!(crate::app::now_ms().abs_diff(exited) < 60_000, "{exited}");
    }
}
