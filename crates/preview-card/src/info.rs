//! The file facts flyout: File info in the action strip (I in Peep) opens a panel under the title row listing what
//! Windows knows about the file, read from the shell's property store, so the values and their formatting are the
//! ones File Explorer's Details pane shows. The read runs on a worker thread, so a slow file can't stall the card;
//! the panel appears whole once they land (`docs/design.md`, cohesion 1): it shows nothing until then, and says
//! "Reading" only if they take longer than `READING_DELAY`. The Path row (the folder) is a button: it takes a list
//! row's hover and press fills (`sill::button::ROW`), copies the path on a release over it (a press dragged off it
//! copies nothing, as every button in the suite does), and on a card that takes the keyboard it is a Tab stop right
//! after the button the flyout dropped from (`strip.rs`), where Enter or Space copies. A photo's location is never
//! shown, only whether the file holds one.

use crate::{card::Card, fade::Fade};
use peep_viewer::{Gfx, brush, draw_text, rect, style};
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, PROPERTYKEY, WPARAM},
        Graphics::{
            Direct2D::{D2D1_ROUNDED_RECT, ID2D1DeviceContext},
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TRIMMING,
                DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
            },
        },
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, StructuredStorage::PropVariantClear},
            Variant::VT_EMPTY,
        },
        UI::{
            Shell::PropertiesSystem::{
                GPS_BESTEFFORT, IPropertyStore, PDFF_DEFAULT, PSFormatForDisplayAlloc, PSGetPropertyKeyFromName,
                SHGetPropertyStoreFromParsingName,
            },
            WindowsAndMessaging::{PostMessageW, WM_NULL},
        },
    },
    core::{HSTRING, Result},
};

/// The row the card's own facts go in (dimensions, length, or pages: whatever the title row shows after the name),
/// filled at draw time because a video's length can arrive after the panel opens. Its label names what it holds
/// (`details_label`).
const DETAILS: &str = "Details";
/// The row whose click copies the path. It shows the folder the file is in, as Explorer's Details pane shows "File
/// location": the name is already in the title row, and a long name took the whole row (hand check,
/// 2026-11-16: "the path in the info panel was useless").
const PATH: &str = "Folder";
/// The location row's value when the file holds GPS coordinates. The coordinates themselves are never read out.
const HAS_LOCATION: &str = "Saved in the file";

/// What the panel lists, in order: a label and the canonical property names (Microsoft Learn, "Windows
/// Properties") whose values join into that row with the separator. Missing values are left out, and a row with
/// none is dropped. `DETAILS` and `PATH` are filled by the card, not the property store.
const ROWS: &[(&str, &[&str], &str)] = &[
    ("Type", &["System.ItemTypeText"], ""),
    ("Size", &["System.Size"], ""),
    (DETAILS, &[], ""),
    ("Taken", &["System.Photo.DateTaken"], ""),
    ("Modified", &["System.DateModified"], ""),
    ("Created", &["System.DateCreated"], ""),
    ("Camera", &["System.Photo.CameraManufacturer", "System.Photo.CameraModel"], " "),
    ("Lens", &["System.Photo.LensModel"], ""),
    (
        "Exposure",
        &["System.Photo.FNumber", "System.Photo.ExposureTime", "System.Photo.ISOSpeed", "System.Photo.FocalLength"],
        " \u{00B7} ",
    ),
    ("Location", &["System.GPS.Latitude"], ""),
    (PATH, &[], ""),
];

/// The panel's size and spacing, in DIPs. Wide enough for a full date and a camera name on one line; the label
/// column fits the longest label ("Modified", "Exposure") at the small text size.
const PANEL_W: f32 = 320.0;
const PANEL_GAP: f32 = 6.0;
const PANEL_PAD: f32 = 10.0;
const LABEL_W: f32 = 72.0;
const ROW_H: f32 = 20.0;
/// How long the panel waits for the facts before it shows "Reading": cohesion rule 1's bound for work that shows no
/// indicator. Drawing the one-row "Reading" panel at once and growing it when the facts landed made the first opens
/// look drawn from the top down (hand check, 2026-11-16).
const READING_DELAY: Duration = Duration::from_millis(300);
/// The panel's fill: the title row's color, so it reads as dropping out of the row, over the card's own.
const PANEL_FILL: windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F = style::HEADER;
/// The Path row's hover and press fill reaches this far into the panel's padding on each side, so the fill frames
/// the row's text instead of touching it.
const PATH_FILL_OUTSET: f32 = PANEL_PAD / 2.0;
/// The Path row's hover and press fills: a list row's (`sill::button::ROW`).
const PATH_FILL: sill::button::Overlay = sill::button::ROW;

/// One row of the panel.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fact {
    pub label: &'static str,
    pub value: String,
}

/// The open flyout: the facts once read, and the formats it draws them with.
pub(crate) struct Info {
    file: PathBuf,
    /// When the button was pressed: the panel stays hidden until the facts land or `READING_DELAY` has passed.
    opened: Instant,
    /// The facts were late, so the panel shows "Reading" until they land.
    late: bool,
    facts: Option<Vec<Fact>>,
    reading: Option<Receiver<Vec<Fact>>>,
    label: IDWriteTextFormat,
    value: IDWriteTextFormat,
    /// The path's format, cut in the middle so the file name at its end stays (`path_line`).
    path: IDWriteTextFormat,
    /// The pointer is over the Path row.
    pub(crate) path_hover: bool,
    /// A press began on the Path row and hasn't been released: it copies on a release over the row.
    pub(crate) path_pressed: bool,
    /// The keyboard focus ring is on the Path row (Tab put it there, `strip_key`).
    pub(crate) path_focused: bool,
    /// Its fade in once it shows, or out once closed (`fade.rs`); None once whole.
    pub(crate) fade: Option<Fade>,
}

impl Info {
    /// Starts reading `file`'s facts on a worker, which wakes `window` when done.
    fn open(gfx: &Gfx, file: &Path, window: HWND) -> Result<Info> {
        let (tx, rx) = mpsc::channel();
        let (path, window) = (file.to_path_buf(), window.0 as isize);
        std::thread::spawn(move || {
            let _ = tx.send(read(&path));
            // SAFETY: a wake to a window that may be gone is harmless; the facts travel in the channel.
            let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_NULL, WPARAM(0), LPARAM(0)) };
        });
        Ok(Info {
            file: file.to_path_buf(),
            opened: Instant::now(),
            late: false,
            facts: None,
            reading: Some(rx),
            label: one_line(gfx)?,
            value: one_line(gfx)?,
            path: path_line(gfx)?,
            path_hover: false,
            path_pressed: false,
            path_focused: false,
            fade: None,
        })
    }

    /// Whether the panel shows a Path row now, so it is a Tab stop.
    pub(crate) fn has_path(&self) -> bool {
        self.visible() && self.facts.as_ref().is_some_and(|facts| facts.iter().any(|fact| fact.label == PATH))
    }

    /// Whether the panel shows: once its facts are in, or once they've taken longer than `READING_DELAY`.
    fn visible(&self) -> bool {
        self.facts.is_some() || self.late
    }

    /// When a hidden panel next needs a turn to show "Reading", while its facts are still on the way.
    pub(crate) fn due(&self) -> Option<Instant> {
        (!self.visible()).then_some(self.opened + READING_DELAY)
    }

    /// The rows to draw: the facts, with `details` (the title row's facts) in their row, or "Reading" until they
    /// arrive.
    fn rows(&self, details: Option<&str>) -> Vec<Fact> {
        let Some(facts) = &self.facts else {
            return vec![Fact { label: "", value: "Reading".to_owned() }];
        };
        facts
            .iter()
            .filter_map(|fact| match fact.label {
                DETAILS => details.filter(|d| !d.is_empty()).map(|d| Fact { label: details_label(d), value: d.to_owned() }),
                PATH => Some(Fact { label: PATH, value: self.file.parent().unwrap_or(&self.file).display().to_string() }),
                _ => Some(fact.clone()),
            })
            .collect()
    }

    /// The panel's rectangle on a card `card_w` DIPs wide, as (left, top, right, bottom), for `rows` rows.
    fn bounds(card_w: f32, rows: usize) -> (f32, f32, f32, f32) {
        let right = card_w - style::HEADER_INSET;
        let left = (right - PANEL_W).max(style::HEADER_INSET);
        let top = style::HEADER_H + PANEL_GAP;
        (left, top, right, top + 2.0 * PANEL_PAD + rows as f32 * ROW_H)
    }

    /// Draws the panel over the content, under the title row's right end, at its fade's opacity: a panel that was
    /// closed (`Card::close_info`) draws only until its fade out ends.
    pub(crate) fn draw(&self, dc: &ID2D1DeviceContext, card_w: f32, details: Option<&str>) -> Result<()> {
        if !self.visible() {
            return Ok(());
        }
        let open = self.fade.is_none_or(Fade::opening);
        let Some(opacity) = crate::fade::opacity(open, self.fade, Instant::now()) else { return Ok(()) };
        crate::fade::draw_at(dc, opacity, || self.draw_panel(dc, card_w, details))
    }

    fn draw_panel(&self, dc: &ID2D1DeviceContext, card_w: f32, details: Option<&str>) -> Result<()> {
        let rows = self.rows(details);
        let (left, top, right, bottom) = Info::bounds(card_w, rows.len());
        // A flyout's corners (`docs/design.md`, Corners).
        let radius = sill::shape::WINDOW_RADIUS;
        let panel = D2D1_ROUNDED_RECT { rect: rect(left, top, right, bottom), radiusX: radius, radiusY: radius };
        // SAFETY: drawing calls on the device context of the card's open drawing session.
        unsafe {
            dc.FillRoundedRectangle(&panel, &brush(dc, PANEL_FILL)?);
            dc.DrawRoundedRectangle(&panel, &brush(dc, style::RIM)?, 1.0, None);
        }
        for (i, fact) in rows.iter().enumerate() {
            let y = top + PANEL_PAD + i as f32 * ROW_H;
            let value_x = left + PANEL_PAD + LABEL_W;
            if fact.label == PATH {
                let row = rect(left + PATH_FILL_OUTSET, y, right - PATH_FILL_OUTSET, y + ROW_H);
                self.draw_path_button(dc, peep_viewer::snapped(dc, row))?;
            }
            draw_text(dc, fact.label, &self.label, rect(left + PANEL_PAD, y, value_x, y + ROW_H), style::TEXT_DIM)?;
            let format = if fact.label == PATH { &self.path } else { &self.value };
            draw_text(dc, &fact.value, format, rect(value_x, y, right - PANEL_PAD, y + ROW_H), style::TEXT)?;
        }
        Ok(())
    }

    /// The Path row's button look under its text: the row's fill while hovered or pressed, and the keyboard focus
    /// ring inside it (`RingPlace::Inside`), since the row touches the rows above and below it.
    fn draw_path_button(
        &self,
        dc: &ID2D1DeviceContext,
        row: windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
    ) -> Result<()> {
        let radius = sill::shape::CONTROL_RADIUS;
        let state = sill::button::State::of(self.path_hover, self.path_pressed, true);
        let alpha = PATH_FILL.alpha(state) as f32;
        // SAFETY: drawing calls on the device context of the card's open drawing session.
        unsafe {
            if alpha > 0.0 {
                let tile = D2D1_ROUNDED_RECT { rect: row, radiusX: radius, radiusY: radius };
                dc.FillRoundedRectangle(&tile, &brush(dc, style::rgba(0xFFFFFF, alpha))?);
            }
        }
        if self.path_focused {
            crate::actions::draw_focus_ring(dc, row, sill::shape::RingPlace::Inside)?;
        }
        Ok(())
    }

    /// What a press at (x, y), in DIPs from the card's top-left corner, lands on: the Path row, elsewhere on the
    /// panel, or outside it.
    fn hit(&self, card_w: f32, details: Option<&str>, x: f32, y: f32) -> Hit {
        if !self.visible() {
            return Hit::Outside;
        }
        let rows = self.rows(details);
        let (left, top, right, bottom) = Info::bounds(card_w, rows.len());
        if x < left || x >= right || y < top || y >= bottom {
            return Hit::Outside;
        }
        let row = ((y - top - PANEL_PAD) / ROW_H).floor();
        match rows.get(row.max(0.0) as usize) {
            Some(fact) if row >= 0.0 && fact.label == PATH => Hit::Path,
            _ => Hit::Panel,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Hit {
    Path,
    Panel,
    Outside,
}

/// A small one-line text format, trimmed with an ellipsis, centered in its row.
fn one_line(gfx: &Gfx) -> Result<IDWriteTextFormat> {
    let format = gfx.format(style::UI_FONT, style::SMALL_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
    let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
    // SAFETY: plain setters on a format this function owns.
    unsafe {
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&format)?;
        format.SetTrimming(&trimming, &ellipsis)?;
    }
    Ok(format)
}

/// The label for the title row's facts `details`, as File Explorer's Details pane names them: "Dimensions" for a
/// picture's "4,000 × 3,000", "Pages", "Lines", "Length" for a running time, and "Details" for anything else.
fn details_label(details: &str) -> &'static str {
    if details.contains('×') {
        "Dimensions"
    } else if details.contains("page") {
        "Pages"
    } else if details.contains("line") {
        "Lines"
    } else if details.contains(':') {
        "Length"
    } else {
        DETAILS
    }
}

/// The folder's one-line format: trimmed at its last backslash, so a long path loses its middle folders and keeps the
/// innermost one ("D:\…\Screenshots"), as File Explorer cuts a long path (DirectWrite's trimming delimiter).
fn path_line(gfx: &Gfx) -> Result<IDWriteTextFormat> {
    let format = one_line(gfx)?;
    let trimming =
        DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: u32::from('\\'), delimiterCount: 1 };
    // SAFETY: plain setters on a format this function owns.
    unsafe {
        let ellipsis = gfx.dwrite.CreateEllipsisTrimmingSign(&format)?;
        format.SetTrimming(&trimming, &ellipsis)?;
    }
    Ok(format)
}

/// Reads `file`'s facts on the calling (worker) thread. Missing properties and a file the property system can't
/// open give fewer rows, never an error: the panel then shows what the card knows itself.
fn read(file: &Path) -> Vec<Fact> {
    // SAFETY: this worker's own apartment, closed before it returns.
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    // Best effort: a property handler that fails still gives the file system's own values. Without
    // GPS_OPENSLOWITEM, a cloud file that isn't on disk isn't downloaded to be read.
    let store: Option<IPropertyStore> =
        unsafe { SHGetPropertyStoreFromParsingName(&HSTRING::from(file.as_os_str()), None, GPS_BESTEFFORT) }.ok();
    let facts = ROWS
        .iter()
        .filter_map(|&(label, names, separator)| {
            if names.is_empty() {
                return Some(Fact { label, value: String::new() });
            }
            let values: Vec<String> = names.iter().filter_map(|name| store.as_ref().and_then(|s| format(s, name))).collect();
            let value = if label == "Location" {
                (!values.is_empty()).then(|| HAS_LOCATION.to_owned())?
            } else {
                join(&values, separator)
            };
            (!value.is_empty()).then_some(Fact { label, value })
        })
        .collect();
    drop(store);
    if initialized {
        // SAFETY: balances the CoInitializeEx above, after the last COM object on this thread is gone.
        unsafe { CoUninitialize() };
    }
    facts
}

/// Joins a row's values, leaving out one that a later value already contains (a camera model usually repeats its
/// maker: "Google" and "Pixel 9 Pro" stay, "Google" and "Google Pixel 9" become one).
fn join(values: &[String], separator: &str) -> String {
    let kept: Vec<&str> = values
        .iter()
        .enumerate()
        .filter(|(i, value)| !values[i + 1..].iter().any(|later| later.contains(value.as_str())))
        .map(|(_, value)| value.as_str())
        .collect();
    kept.join(separator)
}

/// One property, formatted for display the way Explorer shows it; None when the file doesn't have it.
fn format(store: &IPropertyStore, name: &str) -> Option<String> {
    let mut key = PROPERTYKEY::default();
    // SAFETY: COM calls on this thread's store; the value is cleared and the string freed before returning.
    unsafe {
        PSGetPropertyKeyFromName(&HSTRING::from(name), &mut key).ok()?;
        let mut value = store.GetValue(&key).ok()?;
        let shown = if value.Anonymous.Anonymous.vt == VT_EMPTY {
            None
        } else {
            PSFormatForDisplayAlloc(&key, &value, PDFF_DEFAULT).ok().map(|text| {
                let owned = text.to_string().unwrap_or_default();
                CoTaskMemFree(Some(text.0.cast()));
                owned
            })
        };
        let _ = PropVariantClear(&mut value);
        shown.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
    }
}

impl<T> Card<T> {
    /// Opens the facts flyout, or closes it when open. Nothing for a card without a file (a text clip).
    pub fn toggle_info(&mut self) -> Result<()> {
        if self.info.is_some() {
            return self.close_info();
        }
        let Some(file) = self.subject.file.clone() else { return Ok(()) };
        // A panel still fading out from the last close gives way to the new one.
        self.info_closing = None;
        self.info = Some(Info::open(&self.gfx, &file, self.hwnd)?);
        self.redraw()
    }

    /// Closes the open flyout, fading it out on the user tier (`fade.rs`) when it showed; its leftover takes no
    /// input and draws no hover, press, or focus ring.
    pub(crate) fn close_info(&mut self) -> Result<()> {
        let Some(mut info) = self.info.take() else { return Ok(()) };
        if info.visible() {
            info.fade = Fade::start(false, self.animate);
            info.path_hover = false;
            info.path_pressed = false;
            info.path_focused = false;
            self.info_closing = info.fade.is_some().then_some(info);
        }
        self.redraw()
    }

    /// Drops the flyout at once, with any leftover still fading: the card is changing under it (a new subject, a
    /// fold, the start of an edit).
    pub(crate) fn drop_info(&mut self) {
        self.info = None;
        self.info_closing = None;
    }

    /// Whether the flyout is open, so Esc closes it before the card.
    pub fn info_open(&self) -> bool {
        self.info.is_some()
    }

    /// Takes the facts once the worker has read them (`tick`), or shows "Reading" once they are late.
    pub(crate) fn take_info(&mut self) -> Result<()> {
        let Some(info) = self.info.as_mut() else { return Ok(()) };
        let Some(rx) = &info.reading else { return Ok(()) };
        let shown = info.visible();
        let animate = self.animate;
        match rx.try_recv() {
            Ok(facts) => info.facts = Some(facts),
            Err(TryRecvError::Disconnected) => info.facts = Some(Vec::new()),
            Err(TryRecvError::Empty) => {
                if info.due().is_some_and(|due| Instant::now() >= due) {
                    info.late = true;
                    info.fade = Fade::start(true, animate);
                    return self.redraw();
                }
                return Ok(());
            }
        }
        // The panel fades in as it first shows, with its facts or with "Reading" (then the facts land in it whole).
        if !shown {
            info.fade = Fade::start(true, animate);
        }
        info.reading = None;
        let read_ms = info.opened.elapsed().as_secs_f64() * 1000.0;
        (self.log)(&format!("file info {}: facts read in {read_ms:.0} ms", self.title.name()));
        self.redraw()
    }

    /// What the point (x, y), in DIPs from the card's top-left corner, lands on in the open flyout.
    fn info_hit(&self, x: f32, y: f32) -> Option<Hit> {
        let info = self.info.as_ref()?;
        let card_w = self.rect.w as f32 / self.layout.scale;
        Some(info.hit(card_w, self.title.facts.as_deref(), x, y))
    }

    /// Whether the screen pixel (x, y) is on the open flyout, so a double-click there is two presses of its own and
    /// never fills the screen.
    pub(crate) fn on_info(&self, x: i32, y: i32) -> bool {
        let (dx, dy) = self.dips_at(x, y);
        self.info_hit(dx, dy).is_some_and(|hit| hit != Hit::Outside)
    }

    /// A press while the flyout is open: on the Path row it shows pressed until the release (`info_pointer_up`
    /// copies), elsewhere on the panel it does nothing, and outside it closes the panel. True when the press was the
    /// flyout's.
    pub(crate) fn info_pointer_down(&mut self, x: f32, y: f32) -> Result<bool> {
        let Some(hit) = self.info_hit(x, y) else { return Ok(false) };
        match hit {
            Hit::Path => {
                // The keyboard focus ring goes, as on any press of a button (`strip_pointer_down`).
                self.set_focus(None);
                if let Some(info) = self.info.as_mut() {
                    info.path_pressed = true;
                    info.path_focused = false;
                }
                self.redraw()?;
            }
            Hit::Panel => {}
            Hit::Outside => self.close_info()?,
        }
        Ok(true)
    }

    /// Ends a press on the Path row: a release over the row copies the path, one dragged off it does nothing. False
    /// when no press began on the row.
    pub(crate) fn info_pointer_up(&mut self, x: f32, y: f32) -> Result<bool> {
        let Some(info) = self.info.as_mut().filter(|info| info.path_pressed) else { return Ok(false) };
        info.path_pressed = false;
        if self.info_hit(x, y) == Some(Hit::Path) {
            self.copy_info_path()?;
        }
        self.redraw()?;
        Ok(true)
    }

    /// The press was lost (the capture went away): the Path row goes back to rest.
    pub(crate) fn info_cancel(&mut self) -> Result<()> {
        if let Some(info) = self.info.as_mut().filter(|info| info.path_pressed) {
            info.path_pressed = false;
            self.redraw()?;
        }
        Ok(())
    }

    /// Notes the pointer over the Path row (screen pixel `at`, None off the card), redrawing when that changed.
    pub(crate) fn info_hover(&mut self, at: Option<(i32, i32)>) -> Result<()> {
        let over = at.is_some_and(|(x, y)| {
            let (dx, dy) = self.dips_at(x, y);
            self.info_hit(dx, dy) == Some(Hit::Path)
        });
        let Some(info) = self.info.as_mut().filter(|info| info.path_hover != over) else { return Ok(()) };
        info.path_hover = over;
        self.redraw()
    }

    /// Copies the file's path, from the Path row's click or its Enter or Space; `PATH_COPIED` passes under the name.
    pub(crate) fn copy_info_path(&mut self) -> Result<()> {
        let Some(info) = &self.info else { return Ok(()) };
        let path = info.file.display().to_string();
        match markup::output::copy_text(self.hwnd, &path) {
            Ok(()) => self.flash(crate::PATH_COPIED),
            Err(error) => {
                (self.log)(&format!("copy path {path}: {error}"));
                self.set_notice("Couldn't copy")?;
            }
        }
        Ok(())
    }

    /// Whether the Path row holds the keyboard focus ring.
    pub(crate) fn info_path_focused(&self) -> bool {
        self.info.as_ref().is_some_and(|info| info.path_focused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_leaves_out_a_value_a_later_one_repeats() {
        let values = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(join(&values(&["Google", "Pixel 9 Pro"]), " "), "Google Pixel 9 Pro");
        assert_eq!(join(&values(&["Google", "Google Pixel 9"]), " "), "Google Pixel 9");
        assert_eq!(
            join(&values(&["f/1.8", "1/120 sec.", "ISO-100"]), " \u{00B7} "),
            "f/1.8 \u{00B7} 1/120 sec. \u{00B7} ISO-100"
        );
        assert_eq!(join(&[], " "), "");
    }

    #[test]
    fn the_details_row_is_named_for_what_it_holds() {
        assert_eq!(details_label("4,000 \u{00D7} 3,000"), "Dimensions");
        assert_eq!(details_label("6 pages"), "Pages");
        assert_eq!(details_label("9 lines"), "Lines");
        assert_eq!(details_label("1:23"), "Length");
        assert_eq!(details_label("3 items"), DETAILS);
    }

    #[test]
    fn the_panel_sits_under_the_title_row_at_the_right() {
        let (left, top, right, bottom) = Info::bounds(600.0, 3);
        assert_eq!(right, 600.0 - style::HEADER_INSET);
        assert_eq!(left, right - PANEL_W);
        assert_eq!(top, style::HEADER_H + PANEL_GAP);
        assert_eq!(bottom, top + 2.0 * PANEL_PAD + 3.0 * ROW_H);
        // A narrow card keeps the panel inside its edges.
        let (left, _, right, _) = Info::bounds(200.0, 1);
        assert_eq!(left, style::HEADER_INSET);
        assert!(right > left);
    }

    #[test]
    fn rows_list_every_row_label_once() {
        let labels: Vec<&str> = ROWS.iter().map(|row| row.0).collect();
        let mut unique = labels.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(labels.len(), unique.len());
        assert!(labels.contains(&DETAILS) && labels.contains(&PATH));
    }
}
