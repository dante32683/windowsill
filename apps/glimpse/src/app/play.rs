//! A click on a recording's corner card: Explorer opens the recording in its player, and the card leaves only once
//! that worked, so a recording that couldn't be opened keeps its card, with the reason on it.

use super::*;
use std::sync::mpsc;
use windows::Win32::Foundation::ERROR_TIMEOUT;

/// How long the card waits for Explorer to take the open before saying it hasn't (`NO_ANSWER`): the call has no
/// timeout of its own, and the card neither expires nor takes a click meanwhile. Longer than the editor's wait
/// (`EDITOR_READY_TIMEOUT_MS`), since Explorer also answers only once Windows' "How do you want to open this file?"
/// is closed, which takes a person a few seconds. Chosen, not measured.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Not "Couldn't open": the person may still be choosing a player in that window.
const NO_ANSWER: &str = "Windows hasn't opened this recording yet";

/// How an open ended: the capture whose card asked, and the line to show when it failed.
pub type Played = (u64, std::result::Result<(), String>);

impl App {
    pub(super) fn play_recording(&mut self) {
        let Some(path) = &self.last_temp else { return };
        self.opening = Some(self.capture_id);
        if let Some(card) = &mut self.card {
            card.set_opening(true);
        }
        let (id, host) = (self.capture_id, self.host.0 as isize);
        // Started by Explorer so the player doesn't inherit Glimpse's admin rights.
        let (send, answer) = mpsc::channel();
        // Nobody is left to hear an answer that comes after `OPEN_TIMEOUT`.
        sill::launch::open_and_report(path, move |result| drop(send.send(result)));
        std::thread::spawn(move || {
            let result = answer_within(&answer, OPEN_TIMEOUT).map_err(|e| {
                log(&format!("recording didn't open: {e}"));
                open_failure(&e)
            });
            let boxed: *mut Played = Box::into_raw(Box::new((id, result)));
            // SAFETY: the message hands the box to the host window; when it can't be posted, it is still ours.
            unsafe {
                if PostMessageW(Some(HWND(host as *mut _)), WM_PLAYED, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                    drop(Box::from_raw(boxed));
                }
            }
        });
    }

    /// The open has ended. A failure goes on the card that asked, or to the tray when that card has gone.
    pub(super) fn played(&mut self, (id, result): Played) {
        let current = outcome::open_is_current(self.opening, id, self.capture_id);
        if current {
            self.opening = None;
        }
        let card = self.card.as_mut().filter(|card| current && !card.leaving());
        match (card, result) {
            (Some(card), Ok(())) => {
                card.set_opening(false);
                card.dismiss();
            }
            (Some(card), Err(line)) => {
                card.set_opening(false);
                card.show_failure(&line);
            }
            (None, Err(line)) => tray::notify(self.host, &line),
            (None, Ok(())) => {}
        }
    }
}

/// Explorer's answer, or an error once `wait` is over. Asked for once, so an open reports once however late it ends.
fn answer_within(answer: &mpsc::Receiver<windows::core::Result<()>>, wait: Duration) -> windows::core::Result<()> {
    answer.recv_timeout(wait).unwrap_or_else(|_| Err(ERROR_TIMEOUT.to_hresult().into()))
}

fn open_failure(error: &windows::core::Error) -> String {
    if error.code() == ERROR_TIMEOUT.to_hresult() {
        return NO_ANSWER.into();
    }
    outcome::failure("open this recording", &outcome::windows_reason(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{E_FAIL, ERROR_FILE_NOT_FOUND};

    #[test]
    fn an_open_explorer_never_answers_ends_and_a_late_answer_goes_nowhere() {
        let (send, answer) = mpsc::channel();
        let error = answer_within(&answer, Duration::from_millis(1)).unwrap_err();
        assert_eq!(error.code(), ERROR_TIMEOUT.to_hresult());
        assert_eq!(open_failure(&error), NO_ANSWER);
        drop(answer);
        assert!(send.send(Ok(())).is_err());

        let (send, answer) = mpsc::channel();
        send.send(Ok(())).unwrap();
        assert!(answer_within(&answer, OPEN_TIMEOUT).is_ok());
    }

    #[test]
    fn a_failed_open_says_why_when_it_knows() {
        let line = |code: windows::core::HRESULT| open_failure(&code.into());
        assert_eq!(line(ERROR_FILE_NOT_FOUND.to_hresult()), "Couldn't open this recording: File missing");
        assert!(line(E_FAIL).starts_with("Couldn't open this recording"));
    }
}
