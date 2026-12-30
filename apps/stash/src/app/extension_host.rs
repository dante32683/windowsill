//! Stash's side of the extension seam (`crate::extension`): what an extension may do on the window thread, and the
//! image preparation its worker threads may run.

use super::local_images::store_pixels;
use super::*;
use crate::extension::{Extension, Mail, MenuItem};

/// Ids of the extension's ⋯ menu items are offset by this, past Stash's own (`more_menu`).
const MENU_BASE: usize = 100;

/// The window thread's history and clipboard, lent to an extension for one call.
pub struct Stash<'a> {
    app: &'a mut App,
}

/// An image an extension's worker decoded and stored (`prepare_image`), ready for [`Stash::add_image`].
pub struct PreparedImage {
    body: Body,
    dib: Vec<u8>,
    png: Vec<u8>,
}

/// Off the window thread: checks that `png` is a PNG of `width` × `height`, and stores it and its thumbnail in the
/// data folder `dir`, as a copied image is. The clipboard and history are untouched until `Stash::add_image`.
pub fn prepare_image(dir: &Path, png: &[u8], width: u32, height: u32) -> std::result::Result<PreparedImage, String> {
    let pixels = image::decode_png(png).ok_or("The PNG couldn't be read.")?;
    if pixels.width != width || pixels.height != height {
        return Err("The PNG dimensions don't match.".into());
    }
    let (hash, width, height) =
        store_pixels(dir, &pixels, Some(png.to_vec())).map_err(|e| format!("Couldn't store the image: {e}"))?;
    Ok(PreparedImage { body: Body::Image { hash, width, height }, dib: image::dib_bytes(&pixels), png: png.to_vec() })
}

impl Stash<'_> {
    /// Puts `text` on the clipboard and at the top of history, from `source` (the label rows show) at `time`.
    /// A key stays in memory only, as a copied one does. Err says why Windows refused the clipboard.
    pub fn add_text(&mut self, text: &str, source: &str, time: u64) -> std::result::Result<(), String> {
        let secret = keys::is_key(text);
        let payload = clip::Payload::Text { text, html: None, rtf: None, secret };
        clip::write(self.app.host, &payload).map_err(|e| format!("Windows couldn't write the clipboard: {e}"))?;
        let body = Body::Text { text: text.to_owned(), html: None, rtf: None };
        let id = self.app.history.add(body, source.into(), time, secret).id();
        self.app.panel.forget(id);
        if secret {
            self.app.schedule_expiry();
        } else {
            self.app.schedule_save();
        }
        self.app.changed();
        Ok(())
    }

    /// Adds a prepared image to history, and to the clipboard too when `to_clipboard`.
    pub fn add_image(
        &mut self,
        image: PreparedImage,
        source: &str,
        time: u64,
        to_clipboard: bool,
    ) -> std::result::Result<(), String> {
        if to_clipboard {
            let payload = clip::Payload::Image { dib: image.dib, png: image.png };
            clip::write(self.app.host, &payload).map_err(|e| format!("Windows couldn't write the clipboard: {e}"))?;
        }
        let id = self.app.history.add(image.body, source.into(), time, false).id();
        self.app.panel.forget(id);
        self.app.changed();
        Ok(())
    }

    /// Windows' clipboard sequence number: a copy made after a reading changes it.
    pub fn clipboard_sequence(&self) -> u32 {
        // SAFETY: a plain read with no arguments.
        unsafe { GetClipboardSequenceNumber() }
    }

    /// Changes when history is cleared, so work started before it can be dropped.
    pub fn history_generation(&self) -> u64 {
        self.app.history.generation()
    }

    /// An image is being prepared for history: until `image_finished`, saving keeps unreferenced image files.
    pub fn image_started(&mut self) {
        self.app.pending_images += 1;
    }

    /// The image from `image_started` was added or dropped.
    pub fn image_finished(&mut self) {
        self.app.pending_images -= 1;
        self.app.schedule_save();
    }

    /// Shows `notice` as an alert in the panel only if it is already open.
    pub fn notice_if_open(&mut self, notice: &str) {
        if self.app.panel.is_open() {
            self.app.panel.set_notice(Some(notice.to_owned()));
        }
    }

    /// Shows a line of plain information in the panel (something went as designed).
    pub fn info(&mut self, text: &str) {
        self.app.panel.set_info(text.to_owned());
    }

    /// Shows a failure in the panel, opening it if needed.
    pub fn fail(&mut self, notice: &str) {
        self.app.fail(notice.to_owned());
    }

    /// Puts `text` on the clipboard marked as a secret (kept out of clipboard history and cloud clipboards).
    pub fn copy_secret(&mut self, text: &str) -> std::result::Result<(), String> {
        let payload = clip::Payload::Text { text, html: None, rtf: None, secret: true };
        clip::write(self.app.host, &payload).map_err(|e| format!("Windows couldn't write the clipboard: {e}"))
    }
}

impl ImageDone {
    /// The copy still belongs in history, but only the current clipboard may be shared (an extension may replace
    /// another device's clipboard with it), and never a copy its app marked as not for other devices.
    pub(super) fn can_share(&self, current_sequence: u32) -> bool {
        !self.local_only && self.clipboard_sequence == current_sequence
    }
}

impl App {
    /// Runs `call` with the extension and this app lent as a `Stash`; nothing when there is no extension.
    fn with_extension(&mut self, call: impl FnOnce(&mut dyn Extension, &mut Stash<'_>)) {
        if let Some(mut extension) = self.extension.take() {
            call(extension.as_mut(), &mut Stash { app: self });
            self.extension = Some(extension);
        }
    }

    pub(super) fn deliver(&mut self, mail: Mail) {
        self.with_extension(|extension, stash| extension.deliver(mail, stash));
    }

    pub(super) fn extension_notice(&self) -> Option<String> {
        self.extension.as_ref().and_then(|extension| extension.notice())
    }

    /// The extension's ⋯ menu lines as (command, label); a grayed line has command 0.
    pub(super) fn extension_menu(&self) -> Vec<(usize, String)> {
        let items = self.extension.as_ref().map(|extension| extension.menu()).unwrap_or_default();
        items.into_iter().map(|MenuItem { id, label }| (id.map_or(0, |id| MENU_BASE + usize::from(id)), label)).collect()
    }

    /// A ⋯ menu command that isn't Stash's own.
    pub(super) fn extension_menu_chosen(&mut self, chosen: usize) {
        if let Some(id) = chosen.checked_sub(MENU_BASE).and_then(|id| u16::try_from(id).ok()) {
            self.with_extension(|extension, stash| extension.menu_chosen(id, stash));
        }
    }

    /// Quit: the extension ends its threads, then mail they posted meanwhile is dropped.
    pub(super) fn stop_extension(&mut self) {
        let Some(extension) = self.extension.as_mut() else { return };
        extension.stop();
        let mut msg = MSG::default();
        // SAFETY: only `Mailbox::post` posts this message, transferring one `Box<Mail>` each.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.host), WM_EXTENSION, WM_EXTENSION, PM_REMOVE).as_bool() {
                drop(Box::from_raw(msg.lParam.0 as *mut Mail));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_preparation_validates_and_stores_without_the_clipboard() {
        let dir = std::env::temp_dir().join(format!("stash-prepared-{}", config::random_id()));
        let pixels = image::Pixels { width: 2, height: 1, rgba: vec![255; 8] };
        let png = image::encode_png(&pixels).unwrap();
        assert!(prepare_image(&dir, &png, 3, 1).is_err());
        assert!(!dir.exists());
        assert!(prepare_image(&dir, &png[..png.len() / 2], 2, 1).is_err());
        assert!(!dir.exists());
        let prepared = prepare_image(&dir, &png, 2, 1).unwrap();
        assert_eq!(prepared.body, Body::Image { hash: pixels.hash(), width: 2, height: 1 });
        assert_eq!(image::decode_dib(&prepared.dib).unwrap().rgba, pixels.rgba);
        assert_eq!(fs::read(store::image_path(&dir, pixels.hash())).unwrap(), png);
        assert!(store::thumb_path(&dir, pixels.hash()).exists());
        assert_eq!(prepared.png, png);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_delayed_image_is_not_shared_over_a_newer_copy() {
        let completed = |clipboard_sequence| ImageDone {
            history_generation: 0,
            clipboard_sequence,
            local_only: false,
            time: 1,
            app: String::new(),
            result: Ok((7, 1, 1)),
        };
        let image_a = completed(10);
        assert!(image_a.can_share(10));
        // Text B was already shared while A was decoding.
        assert!(!image_a.can_share(11));
        // Two images can also finish in reverse order; only the newest may be shared.
        let image_b = completed(11);
        assert!(image_b.can_share(11));
        assert!(!image_a.can_share(11));
        // Sequence numbers are identities, including when Windows wraps them.
        let wrapped = completed(u32::MAX);
        assert!(!wrapped.can_share(0));
        // A screenshot Glimpse marked as not for the cloud stays on this PC.
        let local = ImageDone { local_only: true, ..completed(12) };
        assert!(!local.can_share(12));
    }
}
