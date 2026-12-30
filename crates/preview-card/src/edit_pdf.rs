//! Markup on a PDF (`docs/canvas.md`, section 13): the edit mode of `edit.rs` over a column of pages instead of one
//! picture. Each page the pointer presses becomes the layer's page (`Layer::focus_page`), in that page's points
//! (`peep_viewer::Placement` gives one per measured page near the view); the marks of every page draw under their own
//! page's placement; Save writes them into the file as annotations on a job's worker (`markup_save::save_pdf`).
//!
//! A preflight reads the file on a worker as the edit begins (`markup::pdf::inspect`): a file it refuses (protected,
//! an XFA form, damaged) ends the edit with the reason, a signed one saves only as a copy, and a form has no Black
//! out. Save waits for it if it hasn't landed yet, at most `CHECK_WAIT`, then says to try again.

use crate::{card::Card, jobs::Job};
use markup::{
    Busy, Layer,
    pdf::{Inspection, MAX_BYTES, reason},
    tool_row::Preferences,
};
use peep_viewer::Placement;
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::Duration,
};
use windows::core::Result;

/// The longest Save waits for a preflight still running, on the card's UI thread: it reads the whole file (at most
/// `MAX_BYTES`), which takes tens of milliseconds on an ordinary PDF (13.8's measurements), so a longer wait is a slow
/// disk or a large file. A quarter second is a pause a press can stand; past it Save says to try again rather than
/// freeze the card.
const CHECK_WAIT: Duration = Duration::from_millis(250);
/// What Save says when the preflight hasn't answered within `CHECK_WAIT`; the marks stay, and Save works once it has.
const CHECK_SLOW: &str = "still checking the PDF, try again in a moment";
/// The tooltip of Black out on a PDF: its page is saved as a picture (`docs/canvas.md`, section 13.4).
const BLACK_OUT_TIP: &str = "Black out · the page is saved as a picture, so what's under the box is gone";
/// The tooltip of Black out on a PDF form, where it's dimmed.
const BLACK_OUT_FORMS_TIP: &str = "Black out isn't available on PDF forms";
/// Save's tooltip on a signed PDF, which saves only as a copy.
pub(crate) const SIGNED_SAVE_TIP: &str = "Save as copy · signed PDFs keep their original";

/// What preflight answered: the file can be marked up (and how), or the reason it can't.
type Checked = std::result::Result<Inspection, &'static str>;

/// The PDF side of an edit.
pub(crate) struct PdfEdit {
    /// The preflight's answer, while it is still on its way.
    check: Option<Receiver<Checked>>,
    /// What the preflight found, once it landed.
    inspection: Option<Inspection>,
}

impl PdfEdit {
    /// The file is signed, so Save makes a copy (known once the preflight landed).
    pub(crate) fn signed(&self) -> bool {
        self.inspection.is_some_and(|i| i.signed)
    }

    /// The file is a form, so Black out is dimmed (known once the preflight landed).
    pub(crate) fn form_fields(&self) -> bool {
        self.inspection.is_some_and(|i| i.form_fields)
    }

    pub(crate) fn black_out_tip(&self) -> &'static str {
        if self.form_fields() { BLACK_OUT_FORMS_TIP } else { BLACK_OUT_TIP }
    }
}

impl<T> Card<T> {
    /// Whether the edit under way is on a PDF.
    pub(crate) fn editing_pdf(&self) -> bool {
        self.editing.as_ref().is_some_and(|e| e.pdf.is_some())
    }

    /// The layer and PDF state for an edit of the PDF `file`, starting on the page most in view, with its preflight
    /// started; or the reason the file can't be marked up (too large, or no page measured yet).
    pub(crate) fn pdf_layer(&self, file: &Path) -> std::result::Result<(Layer, PdfEdit), &'static str> {
        let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        if size > MAX_BYTES {
            return Err(reason::TOO_LARGE);
        }
        let area = self.content_size();
        let placements = self.content.placements(area);
        let shown = |p: &&Placement| (p.rect[3].min(area.h) - p.rect[1].max(0.0)).max(0.0);
        let first = placements.iter().max_by(|a, b| shown(a).total_cmp(&shown(b))).ok_or("no page is ready yet")?;
        let layer = Layer::for_pages(first.part, first.pixels.0, first.pixels.1, Preferences::load());
        Ok((layer, PdfEdit { check: Some(self.start_pdf_check(file.to_path_buf())), inspection: None }))
    }

    /// Reads the file on a worker and wakes the card with the answer.
    fn start_pdf_check(&self, file: PathBuf) -> Receiver<Checked> {
        let (send, answer) = mpsc::channel();
        let window = self.hwnd.0 as isize;
        let log = self.log;
        let spawned = std::thread::Builder::new().name("card-pdf-check".into()).spawn(move || {
            let checked = read_bounded(&file).map_err(|_| reason::DAMAGED).and_then(|bytes| markup::pdf::inspect(&bytes));
            // A card that ended the edit dropped the receiver; nobody needs the answer.
            if send.send(checked).is_ok() {
                crate::jobs::wake(window);
            }
        });
        if let Err(error) = spawned {
            log(&format!("markup: the PDF check couldn't start: {error}"));
        }
        answer
    }

    /// Takes the preflight's answer if it arrived: a refusal ends the edit and says why.
    pub(crate) fn pdf_check_tick(&mut self) -> Result<()> {
        let Some(pdf) = self.editing.as_mut().and_then(|e| e.pdf.as_mut()) else { return Ok(()) };
        let Some(answer) = pdf.check.as_ref().and_then(|check| check.try_recv().ok()) else { return Ok(()) };
        self.take_pdf_check(answer)
    }

    fn take_pdf_check(&mut self, answer: Checked) -> Result<()> {
        let Some(pdf) = self.editing.as_mut().and_then(|e| e.pdf.as_mut()) else { return Ok(()) };
        pdf.check = None;
        match answer {
            Ok(inspection) => {
                pdf.inspection = Some(inspection);
                (self.log)(&format!("card {}: markup on a PDF, {inspection:?}", self.title.name()));
                if inspection.form_fields
                    && let Some(editing) = self.editing.as_mut()
                {
                    let _ = editing.layer.refuse_black_out();
                }
                self.redraw()
            }
            Err(why) => {
                (self.log)(&format!("card {}: markup refused: {why}", self.title.name()));
                self.end_edit()?;
                self.set_notice(&markup::outcome::failure("mark up", why))
            }
        }
    }

    /// The preflight's answer, waiting for it if it's still on its way (`CHECK_WAIT`). Err is the reason Save can't
    /// go ahead; a refusal has already ended the edit.
    fn pdf_inspection(&mut self) -> std::result::Result<Inspection, &'static str> {
        let Some(pdf) = self.editing.as_mut().and_then(|e| e.pdf.as_mut()) else { return Err(reason::DAMAGED) };
        if let Some(inspection) = pdf.inspection {
            return Ok(inspection);
        }
        let answer = match pdf.check.as_ref().map(|check| check.recv_timeout(CHECK_WAIT)) {
            Some(Ok(answer)) => answer,
            Some(Err(RecvTimeoutError::Timeout)) => return Err(CHECK_SLOW),
            Some(Err(RecvTimeoutError::Disconnected)) | None => Err(reason::DAMAGED),
        };
        let refused = answer.err();
        if let Err(error) = self.take_pdf_check(answer) {
            (self.log)(&format!("markup: {error}"));
        }
        match refused {
            Some(why) => Err(why),
            None => self.editing.as_ref().and_then(|e| e.pdf.as_ref()).and_then(|p| p.inspection).ok_or(reason::DAMAGED),
        }
    }

    /// The page placement under content point (`cx`, `cy`), if a page (not the gap between pages) is there.
    pub(crate) fn pdf_page_at(&self, cx: f32, cy: f32) -> Option<Placement> {
        let placements = self.content.placements(self.content_size());
        placements.into_iter().find(|p| cx >= p.rect[0] && cx < p.rect[2] && cy >= p.rect[1] && cy < p.rect[3])
    }

    /// A press at content point (`cx`, `cy`) on a PDF: the page there becomes the layer's page. False when the press
    /// is on no page (the gap between pages, or a page not measured yet), which pans instead of drawing.
    pub(crate) fn pdf_focus_at(&mut self, cx: f32, cy: f32) -> bool {
        let Some(page) = self.pdf_page_at(cx, cy) else { return false };
        let Some(editing) = self.editing.as_mut() else { return false };
        let _ = editing.layer.focus_page(page.part, page.pixels.0, page.pixels.1);
        true
    }

    /// Save on a PDF: every page's marks go into the file on a worker (`markup_save::save_pdf`), as annotations, or
    /// a Black out's page as a picture; a signed file, or `copy`, writes `<stem> (markup).pdf` beside it instead
    /// (`save_copy_pdf`).
    pub(crate) fn save_pdf_edit(&mut self, copy: bool) -> Result<()> {
        let inspection = match self.pdf_inspection() {
            Ok(inspection) => inspection,
            Err(why) => {
                let notice = markup::outcome::failure("save", why);
                if let Some(editing) = self.editing.as_mut() {
                    editing.layer.done();
                }
                return if self.editing.is_some() { self.set_notice(&notice) } else { Ok(()) };
            }
        };
        let Some(editing) = self.editing.as_mut() else { return Ok(()) };
        let pages = page_models(&editing.layer);
        let stamp = editing.stamp.clone();
        editing.layer.start(Busy::Saving);
        if copy || inspection.signed {
            return self.start_with(Job::MarkupCopy, move |file, _, _, _| {
                crate::markup_save::save_copy_pdf(file, &pages, &flip::Engine::default())
            });
        }
        self.start_with(Job::MarkupSave, move |file, _, _, _| {
            crate::markup_save::save_pdf(file, &pages, &stamp, &flip::Engine::default())
        })
    }
}

/// Every page's marks, owned, for a worker.
pub(crate) fn page_models(layer: &Layer) -> Vec<(u32, markup::model::Model)> {
    layer.page_models().into_iter().map(|(part, model)| (part, model.clone())).collect()
}

/// At most one byte past `MAX_BYTES` of `file`: the size was checked before the edit began, and a file that grew
/// since is refused as too large by `inspect` rather than read whole.
fn read_bounded(file: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(file)?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}
