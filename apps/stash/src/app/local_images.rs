//! Copied images are decoded, hashed, and stored off the window thread: one decoder runs at a time, and only the
//! newest waiting copy is kept.

use super::{ImageDone, WM_IMAGE_DONE};
use crate::{image, store};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::WindowsAndMessaging::PostMessageW,
};

/// Match the row image slot at 2x for sharp thumbnails on high-DPI panels.
const THUMBNAIL_WIDTH: u32 = 720;
const THUMBNAIL_HEIGHT: u32 = 170;
/// Orderly quit gives the one active image and latest queued image time to commit, without hanging on stalled I/O.
/// Five seconds is a generous interactive quit grace; longer storage stalls use the existing visible error path.
const SHUTDOWN_IMAGE_WAIT: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn wait_for_completions(timeout: Duration, mut poll: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if poll() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
    }
}

pub(super) enum ImageSource {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

pub(super) struct LocalImageJob {
    pub(super) source: ImageSource,
    pub(super) clipboard_sequence: u32,
    /// From `clip::Copied`: kept in history, never shared with an extension.
    pub(super) local_only: bool,
    pub(super) history_generation: u64,
    pub(super) time: u64,
    pub(super) app: String,
}

/// One running decoder plus the latest waiting copy; intermediate copies never accumulate.
#[derive(Default)]
pub(super) struct LocalImages {
    pub(super) running: bool,
    pub(super) queued: Option<LocalImageJob>,
}

impl LocalImages {
    pub(super) fn submit(&mut self, job: LocalImageJob) -> Option<LocalImageJob> {
        if self.running {
            self.queued = Some(job);
            None
        } else {
            self.running = true;
            Some(job)
        }
    }

    pub(super) fn complete(&mut self) -> Option<LocalImageJob> {
        let next = self.queued.take();
        self.running = next.is_some();
        next
    }
}

/// Decodes, hashes, and stores an image off the main thread: the full PNG and a thumbnail for its row.
pub(super) fn store_image(dir: &Path, source: ImageSource) -> std::result::Result<(u64, u32, u32), String> {
    let (pixels, png) = match source {
        ImageSource::Png(bytes) => (image::decode_png(&bytes).ok_or("the PNG couldn't be read")?, Some(bytes)),
        ImageSource::Dib(bytes) => (image::decode_dib(&bytes).ok_or("the bitmap format isn't one Stash reads")?, None),
    };
    store_pixels(dir, &pixels, png)
}

pub(super) fn store_pixels(
    dir: &Path,
    pixels: &image::Pixels,
    png: Option<Vec<u8>>,
) -> std::result::Result<(u64, u32, u32), String> {
    let hash = pixels.hash();
    let full = store::image_path(dir, hash);
    if !full.exists() {
        let bytes = match png {
            Some(bytes) => bytes,
            None => image::encode_png(pixels).map_err(|error| format!("PNG encoding failed: {error}"))?,
        };
        sill::file::write_bytes_atomic(&full, &bytes).map_err(|e| e.to_string())?;
    }
    let thumb = store::thumb_path(dir, hash);
    if !thumb.exists() {
        let small = image::thumbnail(pixels, THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT);
        let encoded = image::encode_png(&small).map_err(|error| format!("thumbnail encoding failed: {error}"))?;
        sill::file::write_bytes_atomic(&thumb, &encoded).map_err(|e| e.to_string())?;
    }
    Ok((hash, pixels.width, pixels.height))
}

impl super::App {
    /// The host stays alive while completions are collected. Process only image results: shutdown must never
    /// handle another hotkey, clipboard update, paste, or menu action from the old event queue.
    pub(super) fn finish_local_images(&mut self) {
        let completed = wait_for_completions(SHUTDOWN_IMAGE_WAIT, || {
            while let Some(event) = super::next_event() {
                if let super::Event::ImageDone(done) = event {
                    self.on_local_image_done(*done);
                }
            }
            let mut msg = super::MSG::default();
            // SAFETY: only start_local_image posts this message, transferring exactly one ImageDone Box.
            unsafe {
                while super::PeekMessageW(&mut msg, Some(self.host), WM_IMAGE_DONE, WM_IMAGE_DONE, super::PM_REMOVE).as_bool() {
                    self.on_local_image_done(*Box::from_raw(msg.lParam.0 as *mut ImageDone));
                }
            }
            !self.local_images.running
        });
        if !completed {
            super::log("quit: image storage is still waiting after 5 seconds; pending copies may not survive this exit");
            super::show_message("Couldn't finish saving recent images. They may be missing next time Stash opens.");
        }
    }

    pub(super) fn store_image_later(
        &mut self,
        source: ImageSource,
        local_only: bool,
        time: u64,
        app: String,
        clipboard_sequence: u32,
    ) {
        let job =
            LocalImageJob { source, time, app, clipboard_sequence, local_only, history_generation: self.history.generation() };
        if let Some(job) = self.local_images.submit(job) {
            self.start_local_image(job);
        }
    }

    pub(super) fn start_local_image(&mut self, job: LocalImageJob) {
        self.pending_images += 1;
        let LocalImageJob { source, time, app, clipboard_sequence, local_only, history_generation } = job;
        let (dir, host) = (self.dir.clone(), self.host.0 as isize);
        std::thread::spawn(move || {
            let result = store_image(&dir, source);
            let done =
                Box::into_raw(Box::new(ImageDone { clipboard_sequence, local_only, history_generation, time, app, result }));
            // SAFETY: the window thread takes back exactly this Box from WM_IMAGE_DONE; if the post fails, it's freed here.
            unsafe {
                if PostMessageW(Some(HWND(host as *mut _)), WM_IMAGE_DONE, WPARAM(0), LPARAM(done as isize)).is_err() {
                    drop(Box::from_raw(done));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn orderly_shutdown_commits_a_delayed_completion_before_the_final_save() {
        let dir = std::env::temp_dir().join(format!("stash-image-quit-{}", crate::config::random_id()));
        let (ready, receiver) = mpsc::channel();
        let (release, barrier) = mpsc::channel();
        let job_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            barrier.recv().unwrap();
            let pixels = image::Pixels { width: 1, height: 1, rgba: vec![1, 2, 3, 255] };
            ready.send(store_pixels(&job_dir, &pixels, None).unwrap()).unwrap();
        });
        let mut history = store::History::new(500, 1000);
        let mut released = false;
        assert!(wait_for_completions(Duration::from_secs(2), || {
            if !released {
                release.send(()).unwrap();
                released = true;
            }
            let Ok((hash, width, height)) = receiver.try_recv() else { return false };
            history.add(store::Body::Image { hash, width, height }, String::new(), 1, false);
            true
        }));
        worker.join().unwrap();
        store::save(&dir, &mut history, false).unwrap();
        let loaded = store::load(&dir, 500, 1000).unwrap();
        assert!(matches!(loaded.entries()[0].body, store::Body::Image { width: 1, height: 1, .. }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shutdown_has_a_deadline_when_storage_never_answers() {
        assert!(!wait_for_completions(Duration::ZERO, || false));
        assert!(wait_for_completions(Duration::ZERO, || true));
    }

    #[test]
    fn local_image_queue_runs_one_decoder_and_keeps_only_the_latest_waiting_copy() {
        let job = |clipboard_sequence| LocalImageJob {
            source: ImageSource::Png(vec![]),
            clipboard_sequence,
            local_only: false,
            history_generation: 0,
            time: 1,
            app: String::new(),
        };
        let mut images = LocalImages::default();
        assert_eq!(images.submit(job(1)).unwrap().clipboard_sequence, 1);
        assert!(images.submit(job(2)).is_none());
        assert!(images.submit(job(3)).is_none());
        assert_eq!(images.complete().unwrap().clipboard_sequence, 3);
        assert!(images.complete().is_none());
        assert!(!images.running);
        assert_eq!(images.submit(job(4)).unwrap().clipboard_sequence, 4);
        images.submit(job(5));
        images.queued = None; // Clear cancels work that has not started.
        assert!(images.complete().is_none());
    }

    #[test]
    fn clear_rejects_an_image_that_finishes_afterward() {
        let mut history = store::History::new(500, 1000);
        let generation = history.generation();
        let (resume, blocked) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            blocked.recv().unwrap();
            ImageDone {
                history_generation: generation,
                clipboard_sequence: 1,
                local_only: false,
                time: 1,
                app: String::new(),
                result: Ok((7, 1, 1)),
            }
        });
        history.clear();
        resume.send(()).unwrap();
        let done = worker.join().unwrap();
        assert_ne!(done.history_generation, history.generation());
        assert!(history.entries().is_empty());
        let current_generation = history.generation();
        history.add(store::Body::Text { text: "new".into(), html: None, rtf: None }, String::new(), 2, false);
        assert_eq!(current_generation, history.generation());
    }
}
