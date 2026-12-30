//! Message-driven card deadlines; only moving cards and a capture timer's countdown wake for composition frames.

use super::*;

/// The resident-shaped host the glimpse-idle-memory script measures; it drives `run_loop`.
#[cfg(test)]
mod measure;

impl App {
    /// Nothing is open, under way, or waiting on a worker, and the hook holds no key: a quiet restart loses nothing
    /// (`sill::recycle`).
    fn idle_for_recycle(&self) -> bool {
        self.card.is_none()
            && self.standby.is_none()
            && self.landing.is_none()
            && self.recording.is_none()
            && self.prepared.is_none()
            && self.opening.is_none()
            && !(self.writing || self.saving || self.quitting)
            && self.deferred.is_empty()
            && self.test.is_none()
            && self.shot_budget.is_empty()
            && !overlay::is_open()
            && !crate::countdown::is_running()
            && !hook::key_claimed()
    }
}

pub(super) fn run_loop(app: &mut App) {
    let mut recycle = sill::recycle::Recycle::new();
    unsafe {
        let mut msg = MSG::default();
        'outer: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            while let Some(event) = next_event() {
                if !app.handle(event) {
                    break 'outer;
                }
            }
            let animating = match app.card.as_mut() {
                Some(card) => {
                    match card.tick() {
                        Ok(true) => {}
                        Ok(false) => {
                            // The card left by itself, and its graphics device went with it: Glimpse is idle again,
                            // so the heaps hand back what the capture and the card freed.
                            app.card = None;
                            log(&sill::memory::finish_idle_release());
                            // A shot or recording's use ends with its card, so the first-use card never lands
                            // in what was captured; one that left for the editor ends there instead.
                            if !std::mem::take(&mut app.to_editor) {
                                sill::shortcuts::used();
                            }
                        }
                        Err(e) => {
                            log(&format!("card error: {e}"));
                            app.card = None;
                            // The card carried the shot's failure line, so with it gone the tray must say something.
                            tray::notify(app.host, "Couldn't show the preview");
                        }
                    }
                    if let (Some(card), Some(t)) = (&app.card, app.released)
                        && card.is_shown()
                    {
                        log(&format!("card shown {} ms after release", t.elapsed().as_millis()));
                        app.released = None;
                    }
                    app.card.as_ref().map(Card::is_moving)
                }
                None => None,
            };
            if app.card.is_none() {
                // Without its card no click can come: closing the standby's stdin ends it (`edit/standby.rs`).
                app.standby = None;
            }
            let counting = crate::countdown::frame();
            let recycle_at = match recycle.poll(Instant::now(), animating.is_none() && app.idle_for_recycle()) {
                sill::recycle::Poll::Never => None,
                sill::recycle::Poll::At(at) => Some(at),
                sill::recycle::Poll::Due => {
                    sill::recycle::start(log);
                    push(Event::Quit);
                    continue;
                }
            };
            if counting && animating != Some(true) {
                // The countdown's tip follows the pointer once per display refresh (`countdown::frame`); a moving card
                // already waits for one below. Messages that arrive meanwhile wait at most that frame.
                sill::motion::wait_for_refresh();
                continue;
            }
            match (animating, recycle_at) {
                (None, Some(at)) => {
                    // Woken by a message or the time; the loop's top pumps and handles either.
                    let wait = at.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1)) as u32;
                    let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                }
                (None, None) => {
                    if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        break;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                (Some(moving), _) => {
                    if moving {
                        sill::motion::wait_for_refresh();
                    } else {
                        let wait = app
                            .card
                            .as_mut()
                            .and_then(Card::next_wake)
                            .map_or(u32::MAX, |after| after.as_millis().max(1).min(u128::from(u32::MAX - 1)) as u32);
                        let _ = MsgWaitForMultipleObjectsEx(None, wait, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                }
            }
        }
    }
}
