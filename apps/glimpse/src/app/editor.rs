//! The corner card's click to the editor: hand the shot to this capture's standby editor (`edit/standby.rs`), or
//! start one and hand it over at once, then keep the card up until the editor's first frame. The standby is prepared
//! as soon as the private copy is written, on the copy while the WebP still saves, and told where the save landed
//! (`save_landed`), before or after the click.

use super::*;
use crate::edit::standby::{Landing, Opened};

/// How long the card waits for the editor's card to show before calling markup failed to open. The editor normally
/// shows in well under a second; this only bounds a hung child.
const EDITOR_READY_TIMEOUT_MS: u32 = 5000;

/// A standby editor for the current capture (`App::standby`), started on a thread so the card's first frames don't
/// wait for CreateProcess.
pub(super) enum Slot {
    Starting(std::thread::JoinHandle<std::io::Result<Standby>>),
    Ready(Standby),
}

/// Starts a standby editor on a thread of its own.
pub(super) fn start_standby() -> Slot {
    Slot::Starting(std::thread::spawn(|| Standby::start(&crate::editor_exe()?)))
}

impl App {
    /// Opens the editor on the current shot; the card stays until its first frame (`EditorReady`).
    pub(super) fn open_editor(&mut self) {
        let (saved, private) = (self.last_saved.as_deref(), self.last_temp.as_deref());
        let Some(arguments) = crate::edit_arguments(saved, private, self.last_target.as_deref()) else {
            if let Some(card) = &mut self.card {
                card.dismiss();
            }
            return;
        };
        let editor = match self.take_ready(Wait::ForStart).map(|standby| open(standby, &arguments)) {
            Some(Ok(editor)) => Ok(editor),
            gone => {
                if let Some(Err(e)) = gone {
                    log(&format!("markup: the standby editor is gone ({e}); starting one"));
                }
                crate::editor_exe().and_then(|exe| Standby::start(&exe)).and_then(|standby| open(standby, &arguments))
            }
        };
        let (editor, landing) = match editor {
            Ok(opened) => opened,
            Err(e) => {
                log(&format!("markup failed: {e}"));
                if let Some(card) = &mut self.card {
                    card.show_failure("Couldn't open markup");
                }
                return;
            }
        };
        // The editor is on the private copy until the save lands (`save_landed`); otherwise its stdin closes here.
        if self.saving {
            self.landing = Some((self.capture_id, landing));
        }
        self.opening = Some(self.capture_id);
        if let Some(card) = &mut self.card {
            card.set_opening(true);
        }
        let id = self.capture_id;
        let host = self.host.0 as isize;
        std::thread::spawn(move || {
            let opened = editor.wait_shown(EDITOR_READY_TIMEOUT_MS);
            if opened != Opened::Shown {
                log(&format!("markup: the editor didn't show its card ({opened:?})"));
            }
            // Posting fails only once the host window is gone, when Glimpse is quitting.
            // SAFETY: a plain post to the host window by value.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(host as *mut _)),
                    WM_EDITOR_READY,
                    WPARAM(id as usize),
                    LPARAM((opened == Opened::Shown) as isize),
                )
            };
        });
    }

    /// Takes the current capture's standby out of its slot, once its process has started; None when there is none,
    /// it failed to start (logged), or, with `Wait::No`, it is still starting (it stays in the slot).
    fn take_ready(&mut self, wait: Wait) -> Option<Standby> {
        let (id, slot) = self.standby.take()?;
        if id != self.capture_id {
            return None;
        }
        let starting = match slot {
            Slot::Ready(standby) => return Some(standby),
            Slot::Starting(starting) if wait == Wait::No && !starting.is_finished() => {
                self.standby = Some((id, Slot::Starting(starting)));
                return None;
            }
            Slot::Starting(starting) => starting,
        };
        match starting.join() {
            Ok(Ok(standby)) => Some(standby),
            Ok(Err(e)) => {
                log(&format!("markup: the standby editor didn't start ({e})"));
                None
            }
            Err(_) => {
                log("markup: the standby editor's thread panicked");
                None
            }
        }
    }

    /// The private copy is written, or the shot is saved: the standby opens its card unshown and decodes the picture,
    /// so the click only shows it. A standby still starting isn't waited for (the UI thread would block on
    /// CreateProcess); the save landing or the click hands it the shot instead.
    pub(super) fn prepare_standby(&mut self) {
        let (saved, private) = (self.last_saved.as_deref(), self.last_temp.as_deref());
        let Some(arguments) = crate::edit_arguments(saved, private, self.last_target.as_deref()) else {
            return;
        };
        let Some(mut standby) = self.take_ready(Wait::No) else { return };
        match standby.prepare(&arguments) {
            Ok(()) => self.standby = Some((self.capture_id, Slot::Ready(standby))),
            Err(e) => log(&format!("markup: couldn't hand the standby editor its shot ({e})")),
        }
    }

    /// Capture `id`'s save ended, at `saved` or failed (None). An editor the click opened on the private copy, or the
    /// standby prepared on it, takes the saved file over (`Standby::land`); a standby not prepared yet is prepared on
    /// the saved file. A failed save sends nothing, so the editor stays on the private copy, and its Save goes to a
    /// new file (`edit/stand_in.rs`).
    pub(super) fn save_landed(&mut self, id: u64, saved: Option<&std::path::Path>) {
        let landing = self.landing.take_if(|(of, _)| *of == id);
        let Some(saved) = saved else { return };
        if let Some((_, landing)) = landing {
            match landing.send(saved) {
                // The editor closed before the save landed, as after a quick look and Esc.
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => log(&format!("markup: couldn't tell the editor where the shot was saved ({e})")),
                Ok(()) => {}
            }
            return;
        }
        if id != self.capture_id {
            return;
        }
        match &mut self.standby {
            Some((of, Slot::Ready(standby))) if *of == id && standby.is_prepared() => {
                if let Err(e) = standby.land(saved) {
                    log(&format!("markup: couldn't tell the standby editor where the shot was saved ({e})"));
                }
            }
            _ => self.prepare_standby(),
        }
    }
}

/// Whether `App::take_ready` waits for a standby whose process is still being created.
#[derive(PartialEq)]
enum Wait {
    /// The click: waiting out CreateProcess costs no more than starting a fresh one.
    ForStart,
    /// The save landing, on the UI thread.
    No,
}

/// The click: lets the editor come to the front, then shows its prepared card, or hands it `arguments` and shows.
/// The permission comes first, since a prepared editor shows (`SetForegroundWindow`) as soon as it reads the show.
fn open(standby: Standby, arguments: &[std::ffi::OsString]) -> std::io::Result<(Editor, Landing)> {
    // The card never takes focus, so the editor needs permission to come to the front.
    // SAFETY: a plain call with the child's process ID.
    unsafe {
        // Without it the editor opens behind the foreground app; it still opens.
        let _ = AllowSetForegroundWindow(standby.pid());
    }
    if standby.is_prepared() { standby.show() } else { standby.hand_over(arguments) }
}
