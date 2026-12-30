//! What happened to a capture and its Copy text, as plain data and pure rules the card and app share.

#[cfg(test)]
use markup::outcome::MAX_REASON;
pub use markup::outcome::{failure, short_reason, win32_code};
use std::fmt::Display;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_FILE_NOT_FOUND, ERROR_FILENAME_EXCED_RANGE, ERROR_HANDLE_DISK_FULL,
    ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, ERROR_WRITE_PROTECT,
};

/// A Windows error whose system text is too long for the card ("There is not enough space on the disk." is 38
/// characters), or too vague to act on, as a short fixed reason. None for any other code.
pub fn os_reason(code: u32) -> Option<&'static str> {
    [
        (ERROR_DISK_FULL, "Disk full"),
        (ERROR_HANDLE_DISK_FULL, "Disk full"),
        (ERROR_ACCESS_DENIED, "Access denied"),
        (ERROR_WRITE_PROTECT, "Disk is write-protected"),
        (ERROR_FILE_NOT_FOUND, "File missing"),
        (ERROR_PATH_NOT_FOUND, "Folder missing"),
        (ERROR_SHARING_VIOLATION, "File in use"),
        (ERROR_FILENAME_EXCED_RANGE, "Path too long"),
    ]
    .into_iter()
    .find_map(|(error, reason)| (error.0 == code).then_some(reason))
}

/// Why a Windows call failed, in words that fit the card: a fixed short reason for the common codes, else the system text.
pub fn windows_reason(error: &windows::core::Error) -> String {
    win32_code(error.code().0).and_then(os_reason).map_or_else(|| error.message(), str::to_owned)
}

/// Why a file operation failed, as `windows_reason` does for a Windows error.
pub fn io_reason(error: &std::io::Error) -> String {
    error.raw_os_error().and_then(|code| os_reason(code as u32)).map_or_else(|| error.to_string(), str::to_owned)
}

/// The failure line for a card, or None when both the save and the copy worked.
pub fn failure_line(save_error: Option<&str>, copy_error: Option<&str>) -> Option<String> {
    let (what, reason) = match (save_error, copy_error) {
        (None, None) => return None,
        (Some(_), Some(_)) => return Some("Couldn't save or copy".to_owned()),
        (Some(e), None) => ("save", e),
        (None, Some(e)) => ("copy", e),
    };
    Some(match short_reason(reason) {
        Some(r) => format!("Couldn't {what}: {r}"),
        None => format!("Couldn't {what}"),
    })
}

/// The card's line when a recording couldn't be made at all.
pub fn record_failure(error: &str) -> String {
    match short_reason(error) {
        Some(r) => format!("Couldn't record: {r}"),
        None => "Couldn't record".to_owned(),
    }
}

/// The card's line when a recording ended before the user stopped it (an error, sleep, or shutdown) but its file
/// was finished and kept. `reason` is the cause, as `failure` trims it.
pub fn stopped_early(reason: &str) -> String {
    failure("keep recording", reason)
}

/// A finished recording's card line: a save or copy failure comes first, since it decides where the file is, then
/// an early stop; missing audio is only noted after them, to keep the line short.
pub fn recording_line(output: Option<String>, stopped: Option<String>, audio: Option<String>) -> Option<String> {
    let first = match (output, stopped) {
        (Some(output), Some(_)) => Some(format!("{output}. Recording stopped early")),
        (output, stopped) => output.or(stopped),
    };
    match (first, audio) {
        (Some(first), Some(_)) => Some(format!("{first}. Some audio is missing")),
        (first, audio) => first.or(audio),
    }
}

/// Preserve recognition failure separately from a successful recognition with no text.
pub fn copy_text_result<E: Display>(
    recognized: Result<String, String>,
    copy: impl FnOnce(&str) -> Result<(), E>,
) -> Result<(), String> {
    let text = recognized.map_err(|e| failure("read text", &e))?;
    copy_recognized(Some(&text), copy).map_err(|e| failure("copy text", &e))
}

/// A recognition result only counts for the capture it was started for.
pub fn is_current(done_id: u64, current_id: u64) -> bool {
    done_id == current_id
}

/// The end of an open (the editor, or a recording's player) can only dismiss the capture whose card asked for it.
pub fn open_is_current(opening: Option<u64>, done_id: u64, current_id: u64) -> bool {
    opening == Some(done_id) && is_current(done_id, current_id)
}

/// Puts recognized text on the clipboard through `copy`. Ok only when text was found and `copy` succeeded.
pub fn copy_recognized<E: Display>(text: Option<&str>, copy: impl FnOnce(&str) -> Result<(), E>) -> Result<(), String> {
    match text.filter(|t| !t.trim().is_empty()) {
        None => Err("No text found".to_owned()),
        Some(t) => copy(t).map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_lines_keep_output_first_and_note_audio() {
        assert_eq!(recording_line(None, None, None), None);
        assert_eq!(
            recording_line(None, None, Some("Couldn't start the microphone: device in use".into())).as_deref(),
            Some("Couldn't start the microphone: device in use")
        );
        assert_eq!(
            recording_line(Some("Couldn't copy".into()), None, Some("x".into())).as_deref(),
            Some("Couldn't copy. Some audio is missing")
        );
        let stopped = stopped_early("PC went to sleep");
        assert_eq!(stopped, "Couldn't keep recording: PC went to sleep");
        assert_eq!(recording_line(None, Some(stopped.clone()), None).as_deref(), Some(stopped.as_str()));
        assert_eq!(
            recording_line(None, Some(stopped.clone()), Some("x".into())).as_deref(),
            Some("Couldn't keep recording: PC went to sleep. Some audio is missing")
        );
        assert_eq!(
            recording_line(Some("Couldn't copy".into()), Some(stopped), None).as_deref(),
            Some("Couldn't copy. Recording stopped early")
        );
    }

    #[test]
    fn common_windows_errors_get_short_reasons_that_fit_the_card() {
        use windows::Win32::Foundation::E_FAIL;
        for (code, reason) in [
            (ERROR_DISK_FULL, "Disk full"),
            (ERROR_ACCESS_DENIED, "Access denied"),
            (ERROR_PATH_NOT_FOUND, "Folder missing"),
            (ERROR_FILENAME_EXCED_RANGE, "Path too long"),
        ] {
            assert_eq!(windows_reason(&code.to_hresult().into()), reason);
            assert_eq!(io_reason(&std::io::Error::from_raw_os_error(code.0 as i32)), reason);
            assert_eq!(failure_line(Some(reason), None).as_deref(), Some(format!("Couldn't save: {reason}").as_str()));
            assert!(reason.chars().count() <= MAX_REASON);
        }
        // Anything else keeps the system text, and a non-Win32 HRESULT is not mistaken for a Win32 code.
        assert_ne!(windows_reason(&E_FAIL.into()), "Disk full");
        assert_eq!(win32_code(E_FAIL.0), None);
    }

    #[test]
    fn recognition_and_copy_failures_stay_distinct() {
        assert_eq!(
            copy_text_result(Err("Engine unavailable".into()), |_| Ok::<(), String>(())),
            Err("Couldn't read text: Engine unavailable".into())
        );
        assert_eq!(
            copy_text_result(Ok(String::new()), |_| Ok::<(), String>(())),
            Err("Couldn't copy text: No text found".into())
        );
        assert_eq!(
            copy_text_result(Ok("text".into()), |_| Err("Clipboard is busy")),
            Err("Couldn't copy text: Clipboard is busy".into())
        );
        assert_eq!(failure("open markup", "HRESULT 0x80004005"), "Couldn't open markup");
    }

    #[test]
    fn reasons_are_trimmed_or_dropped() {
        assert_eq!(short_reason("Access is denied. (os error 5)").as_deref(), Some("Access is denied"));
        assert_eq!(short_reason(&"x".repeat(80)), None);
        assert_eq!(short_reason(""), None);
    }

    #[test]
    fn no_failure_line_when_everything_worked() {
        assert_eq!(failure_line(None, None), None);
    }

    #[test]
    fn each_failure_is_named() {
        assert_eq!(
            failure_line(Some("Access is denied. (os error 5)"), None).as_deref(),
            Some("Couldn't save: Access is denied")
        );
        assert_eq!(failure_line(None, Some(&"y".repeat(99))).as_deref(), Some("Couldn't copy"));
        assert_eq!(failure_line(Some("a"), Some("b")).as_deref(), Some("Couldn't save or copy"));
    }

    #[test]
    fn stale_completions_are_rejected() {
        assert!(is_current(4, 4));
        assert!(!is_current(3, 4));
    }

    #[test]
    fn editor_ready_cannot_dismiss_a_newer_card_or_repeat_a_completion() {
        assert!(open_is_current(Some(4), 4, 4));
        assert!(!open_is_current(Some(5), 4, 5));
        assert!(!open_is_current(Some(4), 4, 5));
        assert!(!open_is_current(None, 4, 4));
    }

    #[test]
    fn copy_text_reports_the_clipboard_result() {
        assert_eq!(copy_recognized(Some("hi"), |_| Ok::<(), String>(())), Ok(()));
        assert_eq!(copy_recognized(Some("hi"), |_| Err("Clipboard is busy")), Err("Clipboard is busy".to_owned()));
        assert!(copy_recognized(Some("  \n"), |_| Ok::<(), String>(())).is_err());
        assert!(copy_recognized(None, |_| Ok::<(), String>(())).is_err());
        let mut called = false;
        let _ = copy_recognized(None, |_| {
            called = true;
            Ok::<(), String>(())
        });
        assert!(!called);
    }
}
