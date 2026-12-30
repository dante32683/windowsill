//! History paste preparation and completion. Image decoding and file-existence checks stay off the window thread.
use super::*;
use std::{borrow::Cow, io::Read};

/// The largest stored PNG read for a paste. Copying accepts any image up to the shared pixel limit, whose PNG is never
/// much larger than its pixels, so whatever Stash saved can be pasted (a 20 Mpx photo's PNG is 30 to 60 MB).
pub(super) const MAX_PASTE_IMAGE_BYTES: u64 = image::MAX_DECODED_BYTES;

/// Private host message; +15 follows WM_PANEL_KEY (+14) in app.rs.
pub(super) const WM_HISTORY_PASTE_DONE: u32 = WM_APP + 15;

enum PasteSource {
    Image(PathBuf),
    Files(Vec<PathBuf>),
}

enum PreparedPaste {
    Image(clip::Payload<'static>),
    Files(Vec<PathBuf>),
}

struct PasteJob {
    serial: u64,
    id: u64,
    secret: bool,
    started: Instant,
    source: PasteSource,
}

pub struct HistoryPasteDone {
    job: PasteJob,
    result: std::result::Result<PreparedPaste, PayloadFailure>,
}

/// One decoder plus the newest waiting request bounds memory during repeated Enter presses.
/// A newer paste or a closing panel invalidates the old result before any clipboard write or key injection.
#[derive(Default)]
pub(super) struct HistoryPastes {
    serial: u64,
    pending: Option<u64>,
    running: bool,
    queued: Option<PasteJob>,
}

impl HistoryPastes {
    fn request(&mut self, id: u64, secret: bool, started: Instant, source: PasteSource) -> Option<PasteJob> {
        self.serial += 1;
        self.pending = Some(self.serial);
        let job = PasteJob { serial: self.serial, id, secret, started, source };
        if self.running {
            self.queued = Some(job);
            None
        } else {
            self.running = true;
            Some(job)
        }
    }

    /// No paste is asked for, running, or waiting its turn.
    pub(super) fn idle(&self) -> bool {
        self.pending.is_none() && !self.running && self.queued.is_none()
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
        self.queued = None;
    }

    fn complete(&mut self, serial: u64) -> (bool, Option<PasteJob>) {
        let current = self.pending == Some(serial);
        if current {
            self.pending = None;
        }
        let next = self.queued.take();
        self.running = next.is_some();
        (current, next)
    }
}

fn image_payload(path: &Path) -> std::result::Result<clip::Payload<'static>, PayloadFailure> {
    let metadata = fs::metadata(path).map_err(|_| PayloadFailure::MissingImage)?;
    if metadata.len() > MAX_PASTE_IMAGE_BYTES {
        return Err(PayloadFailure::LargeImage);
    }
    let file = fs::File::open(path).map_err(|_| PayloadFailure::UnreadableImage)?;
    let mut bytes = Vec::new();
    // Read at most the cap plus one detection byte, even if the file grows after metadata was read.
    file.take(MAX_PASTE_IMAGE_BYTES + 1).read_to_end(&mut bytes).map_err(|_| PayloadFailure::UnreadableImage)?;
    if bytes.len() as u64 > MAX_PASTE_IMAGE_BYTES {
        return Err(PayloadFailure::LargeImage);
    }
    // Decode straight into the DIB's rows so decoded RGBA and DIB buffers never coexist.
    let dib = image::png_to_dib(&bytes).ok_or(PayloadFailure::DamagedImage)?;
    Ok(clip::Payload::Image { dib, png: bytes })
}

/// An entry's HTML or RTF for a paste, read from its blob when it is stored in one (a local file of at most 16 MiB,
/// read on the window thread). A blob that can't be read pastes the text without that format, and the log says so.
fn formatting<'a>(dir: &Path, id: u64, label: &str, rich: Option<&'a Rich>) -> Option<Cow<'a, str>> {
    match rich?.read(dir) {
        Ok(text) => Some(text),
        Err(error) => {
            log(&format!("paste: entry {id}'s {label} couldn't be read ({error}); pasting without it"));
            None
        }
    }
}

fn prepare_paste(source: &PasteSource) -> std::result::Result<PreparedPaste, PayloadFailure> {
    match source {
        PasteSource::Image(path) => image_payload(path).map(PreparedPaste::Image),
        PasteSource::Files(paths) => {
            let missing = filecheck::count_missing_within(paths, filecheck::PASTE_CHECK_TIMEOUT).unwrap_or_else(|| {
                log("paste: the file check didn't answer in time, so the paste goes ahead");
                0
            });
            if missing != 0 {
                return Err(PayloadFailure::MissingFiles { missing, total: paths.len() });
            }
            Ok(PreparedPaste::Files(paths.clone()))
        }
    }
}

fn start_history_paste(host: HWND, job: PasteJob) {
    let host = host.0 as isize;
    std::thread::spawn(move || {
        let result = prepare_paste(&job.source);
        let done = Box::into_raw(Box::new(HistoryPasteDone { job, result }));
        // SAFETY: this private message transfers the Box exactly once. On failure, the worker retains ownership.
        unsafe {
            if PostMessageW(Some(HWND(host as *mut _)), WM_HISTORY_PASTE_DONE, WPARAM(0), LPARAM(done as isize)).is_err() {
                drop(Box::from_raw(done));
            }
        }
    });
}

impl App {
    pub(super) fn on_history_paste_done(&mut self, done: HistoryPasteDone) {
        // is_open becomes false as soon as closing starts, before its fade finishes.
        if !self.panel.is_open() {
            self.history_pastes.cancel();
        }
        let (current, next) = self.history_pastes.complete(done.job.serial);
        if let Some(job) = next {
            start_history_paste(self.host, job);
        }
        if !current || self.history.get(done.job.id).is_none() {
            return;
        }
        match done.result {
            Ok(prepared) => {
                let payload = match &prepared {
                    PreparedPaste::Image(payload) => payload,
                    PreparedPaste::Files(paths) => &clip::Payload::Files(paths),
                };
                let written = clip::write(self.host, payload);
                self.finish_paste(done.job.id, done.job.secret, done.job.started, written);
            }
            Err(failure) => self.fail(failure.notice()),
        }
    }

    /// Pastes an entry as it is, or as plain text (a rich entry without its HTML and RTF, or a file entry's paths).
    pub(super) fn paste(&mut self, id: u64, plain: bool) {
        self.history_pastes.cancel();
        let Some(entry) = self.history.get(id).cloned() else { return };
        let started = Instant::now();
        let source = match &entry.body {
            Body::Image { hash, .. } => Some(PasteSource::Image(store::image_path(&self.dir, *hash))),
            Body::Files { paths } if !plain => Some(PasteSource::Files(paths.clone())),
            _ => None,
        };
        if let Some(source) = source {
            let job = self.history_pastes.request(id, entry.secret, started, source);
            if let Some(job) = job {
                start_history_paste(self.host, job);
            }
            return;
        }
        let written = match &entry.body {
            Body::Files { paths } => {
                let joined = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\r\n");
                clip::write(self.host, &clip::Payload::Text { text: &joined, html: None, rtf: None, secret: false })
            }
            Body::Text { text, html, rtf } => {
                let (html, rtf) = if plain {
                    (None, None)
                } else {
                    (formatting(&self.dir, id, "HTML", html.as_ref()), formatting(&self.dir, id, "RTF", rtf.as_ref()))
                };
                let payload = clip::Payload::Text { text, html: html.as_deref(), rtf: rtf.as_deref(), secret: entry.secret };
                clip::write(self.host, &payload)
            }
            // Image pastes and file pastes with their formats took the worker route above.
            Body::Image { .. } => unreachable!("image paste must decode on its worker"),
        };
        self.finish_paste(id, entry.secret, started, written);
    }

    /// The end of every paste: once the clipboard holds what to paste, mark the entry used, hide the panel, and send
    /// the keys to the window Win+V came from. A failed write fails visibly and pastes nothing.
    pub(super) fn finish_paste(&mut self, id: u64, secret: bool, started: Instant, written: Result<()>) {
        if let Err(e) = written {
            log(&format!("clipboard write failed: {e}"));
            return self.fail("Couldn't write the clipboard. Try again.".into());
        }
        self.history.touch(id, now_ms());
        if !secret {
            self.schedule_save();
        }
        self.close_preview();
        self.panel.hide_now();
        // Before the keys go out: the target's focus changes then are ours, and must not close a failure notice the
        // paste may open next.
        self.dismiss = None;
        let exe = clip::exe_of_window(self.target);
        let file = clip::exe_file_name(&exe);
        let keys = self.config.paste_keys.get(&file).copied().unwrap_or(PasteKeys::CtrlV);
        let outcome = if self.target.is_invalid() { Err(Failure::NoTarget) } else { paste::paste_into(self.target, keys) };
        match outcome {
            Ok(focus_wait) => {
                log(&format!(
                    "pasted into {file} in {} ms (waited {} ms for focus)",
                    started.elapsed().as_millis(),
                    focus_wait.as_millis()
                ));
                // The use ended with the paste. After the keys, though the card ignores injected ones anyway.
                sill::shortcuts::used();
            }
            Err(failure) => {
                let app = friendly_name(&exe);
                let shortcut = if keys == PasteKeys::CtrlV { "Ctrl+V" } else { "Shift+Insert" };
                let notice = paste_failure_notice(&failure, &app, shortcut);
                // "Copied" with no window to paste into is how a paste there is meant to end, not a failure.
                self.show_notice(notice, failure == Failure::NoTarget);
            }
        }
    }
}

/// A paste notice is one ellipsized line, and a long app name can cut its end, so what to do comes first and the
/// reason second.
fn paste_failure_notice(failure: &Failure, app: &str, shortcut: &str) -> String {
    match failure {
        Failure::Gone => format!("The item is on the clipboard. Couldn't paste: {app} closed."),
        Failure::NotFront => format!("Press {shortcut} to paste. Couldn't return to {app}."),
        Failure::Hidden => "The item is on the clipboard. Couldn't return to that window.".into(),
        Failure::Elevated => "The item is on the clipboard. Couldn't paste into an admin window.".into(),
        Failure::NoTarget => format!("Copied. Press {shortcut} to paste."),
        Failure::Keys => format!("Press {shortcut} to paste. Stash couldn't do it for you."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_notice_leads_with_what_to_do_and_ends_with_the_reason() {
        let app = "A Very Long Application Name Indeed";
        assert_eq!(
            paste_failure_notice(&Failure::NotFront, app, "Ctrl+V"),
            "Press Ctrl+V to paste. Couldn't return to A Very Long Application Name Indeed."
        );
        assert_eq!(
            paste_failure_notice(&Failure::Keys, app, "Shift+Insert"),
            "Press Shift+Insert to paste. Stash couldn't do it for you."
        );
        assert_eq!(
            paste_failure_notice(&Failure::Gone, "Notepad", "Ctrl+V"),
            "The item is on the clipboard. Couldn't paste: Notepad closed."
        );
        assert!(paste_failure_notice(&Failure::Hidden, app, "Ctrl+V").starts_with("The item is on the clipboard."));
        assert!(paste_failure_notice(&Failure::Elevated, app, "Ctrl+V").starts_with("The item is on the clipboard."));
        assert_eq!(paste_failure_notice(&Failure::NoTarget, app, "Ctrl+V"), "Copied. Press Ctrl+V to paste.");
    }

    #[test]
    fn only_the_latest_waiting_paste_can_complete() {
        let mut pastes = HistoryPastes::default();
        let first = pastes.request(1, false, Instant::now(), PasteSource::Image(PathBuf::new())).unwrap();
        assert!(pastes.request(2, false, Instant::now(), PasteSource::Files(Vec::new())).is_none());
        assert!(pastes.request(3, false, Instant::now(), PasteSource::Files(Vec::new())).is_none());
        let (current, next) = pastes.complete(first.serial);
        assert!(!current, "the first decode must never write the clipboard");
        let latest = next.unwrap();
        assert_eq!(latest.id, 3);
        let (current, next) = pastes.complete(latest.serial);
        assert!(current);
        assert!(next.is_none());
        assert!(!pastes.running);
    }

    #[test]
    fn closing_or_a_non_image_paste_cancels_running_and_waiting_requests() {
        let mut pastes = HistoryPastes::default();
        let first = pastes.request(1, false, Instant::now(), PasteSource::Image(PathBuf::new())).unwrap();
        assert!(pastes.request(2, false, Instant::now(), PasteSource::Files(Vec::new())).is_none());
        pastes.cancel();
        let (current, next) = pastes.complete(first.serial);
        assert!(!current);
        assert!(next.is_none());
        let reopened = pastes.request(3, false, Instant::now(), PasteSource::Files(Vec::new())).unwrap();
        assert_ne!(reopened.serial, first.serial);
        assert!(pastes.complete(reopened.serial).0);
    }

    #[test]
    fn reopening_while_a_canceled_decode_runs_waits_for_its_own_result() {
        let mut pastes = HistoryPastes::default();
        let first = pastes.request(1, false, Instant::now(), PasteSource::Image(PathBuf::new())).unwrap();
        pastes.cancel();
        assert!(pastes.request(2, false, Instant::now(), PasteSource::Files(Vec::new())).is_none());
        let (current, next) = pastes.complete(first.serial);
        assert!(!current);
        let next = next.unwrap();
        assert_eq!(next.id, 2);
        assert!(pastes.complete(next.serial).0);
    }

    #[test]
    fn worker_preparation_preserves_pixels_failures_and_the_file_cap() {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("stash-paste-{}-{stamp}.png", std::process::id()));
        assert!(matches!(image_payload(&path), Err(PayloadFailure::MissingImage)));
        fs::write(&path, b"damaged PNG").unwrap();
        assert!(matches!(image_payload(&path), Err(PayloadFailure::DamagedImage)));
        let pixels = image::Pixels { width: 2, height: 1, rgba: vec![10, 20, 30, 255, 40, 50, 60, 255] };
        let png = image::encode_png(&pixels).unwrap();
        fs::write(&path, &png).unwrap();
        let clip::Payload::Image { dib, png: read } = image_payload(&path).unwrap() else { panic!("expected image") };
        assert_eq!(read, png);
        let decoded = image::decode_dib(&dib).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgba, pixels.rgba);
        // A photo's PNG barely compresses: noise stands in for one, here past 16 MiB.
        let (width, height) = (2600u32, 2400u32);
        let mut state = 1u32;
        let noise = (0..width * height).flat_map(|_| {
            // Marsaglia's xorshift32.
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let [r, g, b, _] = state.to_le_bytes();
            [r, g, b, 255]
        });
        let photo = image::Pixels { width, height, rgba: noise.collect() };
        let png = image::encode_png(&photo).unwrap();
        assert!(png.len() > 16 * 1024 * 1024);
        fs::write(&path, png).unwrap();
        assert!(image_payload(&path).is_ok());
        fs::File::create(&path).unwrap().set_len(MAX_PASTE_IMAGE_BYTES + 1).unwrap();
        assert!(matches!(image_payload(&path), Err(PayloadFailure::LargeImage)));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_paste_reads_stored_formatting_and_a_missing_blob_pastes_plain_text() {
        let dir = std::env::temp_dir().join(format!("stash-paste-rich-{}", crate::config::random_id()));
        let html = "<p>copied page</p>".repeat(1024);
        let mut history = History::new(500, 1000);
        let body = Body::Text { text: "copied page".into(), html: Some(Rich::Held(html.clone())), rtf: None };
        history.add(body, String::new(), 1, false);
        store::save(&dir, &mut history, false).unwrap();
        let loaded = store::load(&dir, 500, 1000).unwrap();
        let Body::Text { html: stored, rtf, .. } = &loaded.get(1).unwrap().body else { panic!("not text") };
        assert!(matches!(stored, Some(Rich::Stored { .. })), "the HTML is only named in memory");
        assert_eq!(formatting(&dir, 1, "HTML", stored.as_ref()).as_deref(), Some(html.as_str()));
        assert_eq!(formatting(&dir, 1, "RTF", rtf.as_ref()), None);
        fs::remove_dir_all(dir.join("blobs")).unwrap();
        assert_eq!(formatting(&dir, 1, "HTML", stored.as_ref()), None, "the paste goes ahead as plain text");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn file_paste_preparation_preserves_present_and_missing_checks() {
        let here = std::env::current_exe().unwrap();
        let missing = here.with_file_name(format!("stash-missing-{}", crate::config::random_id()));
        let present = vec![here];
        assert!(
            matches!(prepare_paste(&PasteSource::Files(present.clone())), Ok(PreparedPaste::Files(paths)) if paths == present)
        );
        assert!(matches!(
            prepare_paste(&PasteSource::Files(vec![missing])),
            Err(PayloadFailure::MissingFiles { missing: 1, total: 1 })
        ));
    }
}
