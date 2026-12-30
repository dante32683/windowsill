//! Watching the clipboard: who copied, the settle timer, the reader thread's turn, and adding what it read to the history.
use super::*;
use crate::reader::PendingCopy;

/// Give the clipboard owner 150 ms to finish its copy before the one background retry.
const COPY_RETRY_MS: u32 = 150;

/// What a retry needs to read the same copy again.
pub(super) struct RetryCopy {
    seq: u32,
    copy: PendingCopy,
}

/// A fresh update always reads the current copy; a timer only retries its unchanged copy once.
/// None rejects a stale timer; Some(bool) says whether a read failure may arm another retry.
fn copy_attempt(retry: bool, pending: Option<u32>, current: u32) -> Option<bool> {
    if retry { (pending == Some(current)).then_some(false) } else { Some(true) }
}

impl App {
    /// The clipboard changed. Record who copied (the foreground can change within the settle time) and restart the
    /// settle timer; the read happens when the writer has been quiet for `COPY_SETTLE_MS`.
    pub(super) fn on_copy_update(&mut self) {
        // Stash's own write for a paste is already in the history.
        if clip::owner() == Some(self.host) {
            self.copy_source.forget();
            return;
        }
        let time = now_ms();
        let Some(credit) = self.copy_source.credit(time) else { return };
        // Copies from the programs in "neverSave" are left alone, as a private copy is. An earlier app's read that hasn't
        // finished would find this copy, so it is dropped.
        let skip = !credit.unsure && self.never_saved(&credit.source);
        if skip || credit.closed {
            self.drop_reads();
        }
        if skip {
            return;
        }
        self.settle.update(PendingCopy { source: credit.source, time, private: credit.private });
        unsafe {
            SetTimer(Some(self.host), COPY_SETTLE_TIMER, reader::COPY_SETTLE_MS, None);
        }
    }

    fn never_saved(&self, source: &str) -> bool {
        self.config.never_save.contains(&clip::exe_file_name(source))
    }

    /// Cancels the settling copy, the read under way, and a waiting retry. Their timers find nothing to do.
    fn drop_reads(&mut self) {
        self.settle.take();
        self.retry = None;
        self.reader.discard();
    }

    /// Win+V doesn't wait for the settle timer, so a just-copied item is in the panel. A copy whose app isn't certain
    /// does wait: judged early, a closing app's private copy could pass for a new one.
    pub(super) fn read_pending_early(&mut self) {
        if !self.copy_source.unsure() {
            self.read_pending();
        }
    }

    /// Sends the settled copy to the reader.
    pub(super) fn read_pending(&mut self) {
        if !self.settle.is_armed() {
            return;
        }
        // The timer may already have fired; a cancelled timer needs no recovery.
        let _ = unsafe { KillTimer(Some(self.host), COPY_SETTLE_TIMER) };
        let Some(mut copy) = self.settle.take() else { return };
        if self.copy_source.unsure() {
            let Some(credit) = self.copy_source.settled(copy.time, copy.source) else { return };
            if self.never_saved(&credit.source) {
                return;
            }
            copy = PendingCopy { source: credit.source, private: credit.private, ..copy };
        }
        self.request_read(copy, false);
    }

    /// The retry timer: reads a failed copy once more, unless the clipboard changed since.
    pub(super) fn retry_read(&mut self) {
        if let Some(copy) = self.retry.as_ref().map(|r| r.copy.clone()) {
            self.request_read(copy, true);
        }
    }

    fn request_read(&mut self, copy: PendingCopy, retry: bool) {
        // The paste's own write may have landed since the update.
        if clip::owner() == Some(self.host) {
            return;
        }
        let seq = unsafe { GetClipboardSequenceNumber() };
        let pending = self.retry.take().map(|r| r.seq);
        let Some(may_retry) = copy_attempt(retry, pending, seq) else { return };
        self.reader.request(seq, copy, may_retry);
    }

    pub(super) fn on_copy_read(&mut self, done: reader::Done) {
        if !self.reader.is_current(&done) {
            return;
        }
        let reader::Done { seq, copy, may_retry, result, .. } = done;
        // A settling copy is newer than this one, and not read yet.
        if result.is_ok() && !self.settle.is_armed() {
            self.copy_source.read();
        }
        let PendingCopy { source: app, time, private } = copy;
        match result {
            Ok(Some(clip::Copied::Text { text, html, rtf, secret, local_only })) => {
                let secret = secret || keys::is_key(&text);
                let body = if secret {
                    Body::Text { text, html: None, rtf: None }
                } else {
                    Body::Text { text, html: html.map(Rich::Held), rtf: rtf.map(Rich::Held) }
                };
                let added = self.history.add(body, app, time, secret);
                let id = self.note_added(added);
                self.panel.forget(id);
                if secret {
                    self.schedule_expiry();
                } else {
                    self.schedule_save();
                    if !local_only
                        && let Some(extension) = self.extension.as_mut()
                        && let Some(text) = self.history.get(id).and_then(|e| e.text())
                    {
                        extension.shared(Shared::Text { text, time });
                    }
                }
                self.changed();
            }
            Ok(Some(clip::Copied::Files(paths))) => {
                self.history.add(Body::Files { paths }, app, time, false);
                self.schedule_save();
                self.changed();
            }
            Ok(Some(clip::Copied::Png { bytes, local_only })) => {
                self.store_image_later(ImageSource::Png(bytes), local_only, time, app, seq)
            }
            Ok(Some(clip::Copied::Dib { bytes, local_only })) => {
                self.store_image_later(ImageSource::Dib(bytes), local_only, time, app, seq)
            }
            Ok(None) => {}
            Err(e) => {
                // Another app held the clipboard; try once more shortly.
                if may_retry {
                    log(&format!("clipboard read failed, retrying: {e}"));
                    self.retry = Some(RetryCopy { seq, copy: PendingCopy { source: app, time, private } });
                    unsafe {
                        SetTimer(Some(self.host), RETRY_TIMER, COPY_RETRY_MS, None);
                    }
                } else {
                    log(&format!("clipboard read failed again, giving up on this copy: {e}"));
                    self.remember_failure("Couldn't read the clipboard. Copy the item again.");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::copy_attempt;

    #[test]
    fn newer_copies_replace_retry_state_and_stale_timers_do_nothing() {
        // A failed read scheduled a retry, but a fresh B must be read immediately.
        assert_eq!(copy_attempt(false, Some(10), 11), Some(true));
        // Once B consumed A's state, A's queued timer cannot read or re-arm.
        assert_eq!(copy_attempt(true, None, 11), None);
        assert_eq!(copy_attempt(true, Some(10), 11), None);
        // An unchanged A retries once; failure cannot schedule a second retry.
        assert_eq!(copy_attempt(true, Some(10), 10), Some(false));
        assert_eq!(copy_attempt(true, None, 10), None);
        assert_eq!(copy_attempt(false, None, 10), Some(true));
        assert_eq!(copy_attempt(true, Some(u32::MAX), 0), None);
    }
}
