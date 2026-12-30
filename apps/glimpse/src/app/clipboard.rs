//! Clipboard retries share the ordered output worker, never the resident message thread.

use super::*;

pub(super) enum CopyJob {
    Color(u64, String),
    Text(u64, std::result::Result<String, String>),
    Recording { id: u64, path: PathBuf, save_error: Option<String>, stopped: Option<String>, audio_failure: Option<String> },
}

pub enum Copied {
    Color(u64, String, std::result::Result<(), String>),
    Text(u64, std::result::Result<(), String>),
    Recording(u64, Option<String>),
}

impl CopyJob {
    pub(super) fn run(self, host: HWND) -> Copied {
        match self {
            Self::Color(id, hex) => {
                let result = output::copy_text(host, &hex).map_err(|e| e.to_string());
                Copied::Color(id, hex, result)
            }
            Self::Text(id, text) => Copied::Text(id, outcome::copy_text_result(text, |t| output::copy_text(host, t))),
            Self::Recording { id, path, save_error, stopped, audio_failure } => {
                let error = output::copy_file(host, &path).err().map(|e| e.to_string());
                let output = outcome::failure_line(save_error.as_deref(), error.as_deref());
                Copied::Recording(id, outcome::recording_line(output, stopped, audio_failure))
            }
        }
    }
}

impl App {
    pub(super) fn queue_copy(&mut self, job: CopyJob) {
        let result = send_or_restart(&mut self.output, workers::OutputJob::Copy(job), || {
            log("output worker disconnected; restarting");
            start_output(self.host)
        });
        if let Err(error) = result {
            // No clipboard attempt ran. Report that honestly without falling back to a UI-thread write.
            if let workers::OutputJob::Copy(job) = error.0 {
                match job {
                    CopyJob::Color(id, hex) => self.copied(Copied::Color(id, hex, Err("Clipboard worker unavailable".into()))),
                    CopyJob::Text(id, _) => self.copied(Copied::Text(id, Err("Couldn't copy text".into()))),
                    CopyJob::Recording { id, .. } => self.copied(Copied::Recording(id, Some("Couldn't copy".into()))),
                }
            }
        }
    }

    /// Copies the picked color; success is displayed only when its clipboard operation finishes.
    pub(super) fn color_picked(&mut self, pixel: u32) -> Result<()> {
        if !self.color_copy {
            self.color_copy = true;
            overlay::show_copying();
            self.queue_copy(CopyJob::Color(self.picker_id, overlay::hex(pixel)));
        }
        Ok(())
    }

    pub(super) fn copied(&mut self, copied: Copied) {
        match copied {
            Copied::Color(id, hex, result) if id == self.picker_id && self.picking == Pick::Color && overlay::is_open() => {
                self.color_copy = false;
                match result {
                    Ok(()) => {
                        log(&format!("color {hex} copied"));
                        overlay::show_copied();
                    }
                    Err(e) => {
                        log(&format!("color {hex} not copied: {e}"));
                        self.end_overlay();
                        tray::notify(self.host, "Couldn't copy the color");
                    }
                }
            }
            Copied::Text(id, result) if id == self.capture_id => {
                if let Err(e) = &result {
                    log(&format!("copy text: {e}"));
                }
                if let Some(card) = &mut self.card {
                    card.show_result(result.as_ref().err().map(String::as_str));
                }
            }
            Copied::Recording(id, Some(failure)) if id == self.capture_id => {
                if let Some(card) = &mut self.card {
                    card.show_failure(&failure);
                } else {
                    tray::notify(self.host, &failure);
                }
            }
            _ => {}
        }
    }
}
