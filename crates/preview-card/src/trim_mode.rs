//! Trim mode (`docs/trim.md`, The UI): the card trims its video or audio in place. The picture stays the viewer's
//! media player (its play bar hidden); a strip under it holds the filmstrip or waveform (`trim_scan.rs`) with two
//! yellow handles, and the trim row takes the title row's place (`trim_view.rs` lays out and draws both). Save cuts
//! the kept range through the journal (`trim_save.rs`), so the card's Undo takes it back.
//!
//! Keys, on a card that takes the keyboard (Peep, which keeps the card on top first): `,` and `.` step a frame,
//! Shift with them moves the selected handle a frame, I and O set the start and end at the playhead, Space plays
//! and pauses the kept part, Ctrl+S saves, and Esc stops a save or leaves Trim before it closes the card (asking
//! first when a handle has moved, `question.rs`). Tab and Shift+Tab walk the trim row's enabled buttons with a focus
//! ring, as the edit row's keys do (`edit_keys.rs`): the arrows walk it once it has the ring, Enter or Space presses
//! the ringed button, and Esc takes the ring off first; with no ring Space is play and pause (the keys are in
//! `trim_mode/keys.rs`). Scout's
//! and Stash's cards never take the keyboard, so every key has a pointer way: the handles drag, a press on the
//! strip moves the playhead, the row's buttons step (Shift-click moves the selected handle) and play, Ctrl+wheel
//! over the strip zooms the timeline and the wheel pans it, and Close cancels a save under way.

use crate::{
    card::Card,
    jobs::Job,
    question,
    trim_scan::{self, Found, Scan},
    trim_view::{self, ButtonState, End, FILM_H, Film, Frames, RowButton, RowFormats, STRIP_H, StripPart, Timeline},
};
use flip::undo::SourceStamp;
use markup::model::Point;

mod keys;
use peep_viewer::{Kind, cursor::Shape, style};
use std::sync::Arc;
use std::time::Instant;
use windows::{
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
                D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1DeviceContext,
            },
            DirectWrite::{
                DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS,
                DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteTextFormat,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_SHIFT},
            WindowsAndMessaging::SetForegroundWindow,
        },
    },
    core::Result,
};

/// The narrowest an audio card is in trim mode, in DIPs, so a long recording's timeline has room to aim a handle:
/// the 448-DIP audio card gave a 5-minute memo about 0.8 s per DIP; at 720 a minute is about 0.09 s per DIP.
const AUDIO_TRIM_MIN_W: f32 = 720.0;
/// What the row says when the content can't play here (a video whose GPU device failed, a file the engine refused).
const NOT_PLAYABLE: &str = "a clip that plays here";
/// The glyph size of the row's buttons, as the strip draws.
const GLYPH_SIZE: f32 = style::ACTION_GLYPH_SIZE;
/// Windows expresses logical dimensions at 96 DPI.
const LOGICAL_DPI: f32 = 96.0;
/// Bytes per pixel of a filmstrip frame (`trim_scan::Found::Frame`).
const BGRA: u32 = 4;
/// A save is a second or more; the playhead stops this far (in frames) before the end of the kept part, so the last
/// kept frame shows and the next Space plays from the start again.
const RESTART_WITHIN_FRAMES: f64 = 1.5;

/// Trim mode's state on a card.
pub(crate) struct Trimming {
    /// Taken as trim mode began, so a save over a clip that changed meanwhile is refused.
    stamp: Arc<SourceStamp>,
    audio: bool,
    timeline: Timeline,
    fps: Option<f64>,
    /// The scan set the length (the engine's may be rounder), so the ends follow the scan's.
    scanned_length: bool,
    /// Neither end has moved yet.
    untouched: bool,
    playhead: f64,
    /// The end the Shift keys and Shift-clicks nudge: the one last dragged or set.
    selected: End,
    /// A handle or the playhead being dragged.
    drag: Option<StripPart>,
    /// A press on the picture, which plays or pauses on release.
    picture_pressed: bool,
    hover: Option<RowButton>,
    pressed: Option<RowButton>,
    /// The row button the keyboard focus ring is on (Tab put it there).
    focus: Option<RowButton>,
    /// The pointer's last place over the card (screen pixels): the wheel carries none.
    pointer: Option<(i32, i32)>,
    /// Space or Play started the kept part: playback stops at its end.
    playing: bool,
    scan: Option<Scan>,
    /// When trim mode began, until the strip's frames or waveform are whole and the log says how long that took
    /// (hand check, 2026-11-23: the strip showed a moment after the video on some clips).
    scan_began: Option<Instant>,
    /// The filmstrip's frames as they arrive (`trim_scan::FRAMES` slots), and their bitmaps on the card's device.
    frames: Vec<Option<(u32, u32, Vec<u8>)>>,
    bitmaps: Vec<Option<ID2D1Bitmap1>>,
    peaks: Vec<(f32, f32)>,
    formats: Option<RowFormats>,
    /// The discard question is up (`Close`): which answer the keyboard is on, true for Discard.
    question: Option<bool>,
    /// Tab or an arrow has moved between the answers, so the keyboard's answer shows the focus ring
    /// (`question.rs`).
    question_keyed: bool,
    /// The pointer on the question's answers while it is up.
    answers: question::Pointer,
}

impl Trimming {
    fn frames(&self) -> Frames {
        Frames::of(self.fps, self.audio)
    }

    /// Whether a row button is dimmed and takes no press: everything but Close while a save runs (`busy`) or before
    /// the clip's length is known, and Save while the handles keep the whole clip.
    fn disabled(&self, button: RowButton, busy: bool) -> bool {
        let unknown = self.timeline.duration <= 0.0;
        match button {
            RowButton::Close => false,
            RowButton::Save => busy || unknown || self.timeline.keeps_all(self.frames()),
            _ => busy || unknown,
        }
    }

    /// Whether the strip can show what it found: the frames show together once the scan has them all, not tile by
    /// tile as they decode (UI review 2 of `trim-ui`, 2026-11-16: a 720p strip filled left to right over 230 ms, a
    /// 4K one over seconds); a waveform shows once its peaks arrive.
    fn film_whole(&self) -> bool {
        if self.audio {
            !self.peaks.is_empty() || self.scan.is_none()
        } else {
            self.scan.is_none() || self.frames.iter().all(Option::is_some)
        }
    }
}

/// How wide `text` is on one line in `format`, in DIPs; infinite when DirectWrite can't say, so it counts as not
/// fitting.
fn text_width(gfx: &peep_viewer::Gfx, text: &str, format: &IDWriteTextFormat) -> f32 {
    let measure = || -> Result<f32> {
        let layout = gfx.layout(text, format, MEASURE_W, style::HEADER_H)?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` is a live output the call fills in.
        unsafe { layout.GetMetrics(&mut metrics)? };
        Ok(metrics.widthIncludingTrailingWhitespace)
    };
    measure().unwrap_or(f32::INFINITY)
}

/// The layout width text is measured in: far wider than any row, so the text sets on one line.
const MEASURE_W: f32 = 10_000.0;

/// Whether a key is down now: the physical state, since Scout's and Stash's cards never have the keyboard.
fn held(vk: u16) -> bool {
    // SAFETY: GetAsyncKeyState only reads the keyboard's current state.
    unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
}

impl<T> Card<T> {
    /// Whether the card is in trim mode now.
    pub fn is_trimming(&self) -> bool {
        self.trimming.is_some()
    }

    /// Turns the card into trim mode on its video or audio (`Action::Trim`). A clip that can't play here says why in
    /// the row instead.
    pub(crate) fn begin_trim(&mut self) -> Result<()> {
        if self.trimming.is_some() || self.editing.is_some() || self.work.is_some() {
            return Ok(());
        }
        let Some(file) = self.subject.file.clone() else { return Ok(()) };
        let playable = self.content.kind() == Kind::Media && self.content.transport().is_some();
        if !playable {
            return self.set_notice(&markup::outcome::failure("trim", NOT_PLAYABLE));
        }
        let stamp = match flip::undo::stamp_path(&file) {
            Ok(stamp) => stamp,
            Err(error) => {
                (self.log)(&format!("card {}: trim: {error:#}", self.title.name()));
                return self.set_notice(&markup::outcome::failure("trim", &format!("{error:#}")));
            }
        };
        let audio = peep_viewer::is_audio(&file);
        let height = (FILM_H * self.layout.scale).round() as u32;
        let scan = trim_scan::start(&file, audio, height, self.hwnd.0 as isize);
        let Some(transport) = self.content.transport() else { return Ok(()) };
        transport.set_playing(false);
        transport.set_bar_hidden(true);
        let (duration, playhead) = (transport.duration(), transport.position());
        self.drop_info();
        // The strip gives way to the trim row, so its keyboard focus goes; after Trim, Tab starts from the first.
        self.set_focus(None);
        self.forget_tip();
        self.title.notice.clear();
        self.trimming = Some(Box::new(Trimming {
            stamp: Arc::new(stamp),
            audio,
            timeline: Timeline::whole(duration),
            fps: None,
            scanned_length: false,
            untouched: true,
            playhead,
            selected: End::Start,
            drag: None,
            picture_pressed: false,
            hover: None,
            pressed: None,
            focus: None,
            pointer: None,
            playing: false,
            scan: Some(scan),
            scan_began: Some(Instant::now()),
            frames: vec![None; trim_scan::FRAMES],
            bitmaps: vec![None; trim_scan::FRAMES],
            peaks: Vec::new(),
            formats: None,
            question: None,
            question_keyed: false,
            answers: Default::default(),
        }));
        (self.log)(&format!("card {}: trim mode, {}", self.title.name(), if audio { "audio" } else { "video" }));
        if self.activates {
            // The press on the button is this process's own input, so Windows lets the card take the foreground.
            // SAFETY: a plain request about the card's own window; failing only leaves the focus where it is.
            let _ = unsafe { SetForegroundWindow(self.hwnd) };
        }
        self.fit_trim_room()
    }

    /// Lays the card out for trim mode starting or ending (`trim_room`) and fits the picture to what is left. The
    /// card grows or shrinks below the picture, which stays still (`frame::Keep::Top`).
    fn fit_trim_room(&mut self) -> Result<()> {
        self.keep = Some(crate::frame::Keep::Top);
        self.relayout()?;
        self.content.fit(self.content_size(), self.layout.scale);
        self.redraw()
    }

    /// The card's size in trim mode, from its size `(w, h)` outside it: a video's strip is added under the picture,
    /// so the picture keeps its size; an audio card keeps its height (its strip takes the body, `trim_strip_h`) and
    /// widens to `AUDIO_TRIM_MIN_W`; both within `bounds`.
    pub(crate) fn trim_room(&self, (w, h): (i32, i32), bounds: crate::geometry::Px) -> (i32, i32) {
        let Some(trim) = self.trimming.as_ref() else { return (w, h) };
        let s = self.layout.scale;
        let h = (h + (self.trim_added_h() * s).round() as i32).min(bounds.h);
        let w = if trim.audio { w.max((AUDIO_TRIM_MIN_W * s).round() as i32).min(bounds.w) } else { w };
        (w, h)
    }

    /// Leaves trim mode without saving: the handles go and the play bar comes back.
    pub fn end_trim(&mut self) -> Result<()> {
        if self.trimming.take().is_none() {
            return Ok(());
        }
        if let Some(transport) = self.content.transport() {
            transport.set_playing(false);
            transport.set_bar_hidden(false);
        }
        peep_viewer::cursor::forget();
        self.fit_trim_room()
    }

    /// The strip's height at the card's bottom while trimming, else nothing: a video's strip under its picture, or an
    /// audio card's whole body, whose only picture is a music note, so the waveform grows with the card as Voice
    /// Memos' and Audacity's do (hand check, 2026-11-16: "making the window bigger didnt make the waveform any
    /// bigger"). The content keeps what is left (`Card::content_size`).
    pub(crate) fn trim_strip_h(&self) -> f32 {
        let body = self.rect.h as f32 / self.layout.scale - style::HEADER_H;
        self.trimming.as_ref().map_or(0.0, |trim| trim_view::strip_h(trim.audio, body))
    }

    /// How much taller trim mode makes the card than outside it: a video's strip; nothing for audio, whose strip
    /// takes the body it already had. A size the user drags the card to is remembered without it (`remember_size`).
    pub(crate) fn trim_added_h(&self) -> f32 {
        match self.trimming.as_ref() {
            Some(trim) if !trim.audio => STRIP_H,
            _ => 0.0,
        }
    }

    /// The strip's top and bottom on a card `h` DIPs tall.
    fn strip_span(&self, h: f32) -> (f32, f32) {
        (h - self.trim_strip_h(), h)
    }

    /// The card's device changed (`move_to_hardware`): the frames' bitmaps and the row's formats are made again.
    pub(crate) fn trim_forget_device(&mut self) {
        if let Some(trim) = self.trimming.as_mut() {
            trim.bitmaps.iter_mut().for_each(|bitmap| *bitmap = None);
            trim.formats = None;
        }
    }

    /// Takes what the scan found, follows playback, and stops the kept part at its end (`tick`).
    pub(crate) fn trim_tick(&mut self) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        let mut changed = false;
        while let Some(found) = trim.scan.as_ref().and_then(|scan| scan.rx.try_recv().ok()) {
            changed = true;
            match found {
                Found::Facts { duration, fps } => {
                    trim.fps = fps;
                    if duration > 0.0 {
                        trim.scanned_length = true;
                        if trim.untouched {
                            trim.timeline = Timeline::whole(duration);
                        } else {
                            trim.timeline.duration = duration;
                            trim.timeline.end = trim.timeline.end.min(duration);
                        }
                    }
                    if !trim.untouched {
                        let frames = trim.frames();
                        trim.timeline.resnap(frames);
                    }
                }
                Found::Frame { index, w, h, pixels } => {
                    if let Some(slot) = trim.frames.get_mut(index) {
                        *slot = Some((w, h, pixels));
                    }
                }
                Found::Peaks(peaks) => trim.peaks = peaks,
                Found::Failed(why) => {
                    (self.log)(&format!("card {}: trim strip: {why}", self.title.name()));
                    trim.scan = None;
                }
                Found::Done => trim.scan = None,
            }
        }
        if changed
            && trim.film_whole()
            && let Some(began) = trim.scan_began.take()
        {
            let what = if trim.audio { "waveform" } else { "filmstrip" };
            (self.log)(&format!("card {}: trim {what} whole in {} ms", self.title.name(), began.elapsed().as_millis()));
        }
        let step = trim.frames().step;
        let Some(transport) = self.content.transport() else {
            return if changed { self.redraw() } else { Ok(()) };
        };
        if !trim.scanned_length && trim.timeline.duration <= 0.0 && transport.duration() > 0.0 {
            trim.timeline = Timeline::whole(transport.duration());
            changed = true;
        }
        if transport.playing() {
            let last_frame = (trim.timeline.end - step).max(trim.timeline.start);
            let position = transport.position();
            // While the kept part plays, the playhead goes no further than its last frame, where it stops: drawn at
            // the player's own position it ran up to a tick past the end and then jumped back (hand check,
            // 2026-11-16: "the seek moves all the way, then moves a little bit back").
            trim.playhead = if trim.playing { position.min(last_frame) } else { position };
            if trim.playing && position >= trim.timeline.end {
                // The kept part has played: stop on its last frame.
                transport.set_playing(false);
                trim.playing = false;
                trim.playhead = last_frame;
                transport.seek(last_frame);
            }
            trim.timeline.show(trim.playhead);
            changed = true;
        } else if trim.playing {
            trim.playing = false;
            changed = true;
        }
        if changed { self.redraw() } else { Ok(()) }
    }

    /// The trim row in the title row's place. False when not trimming, so the caller draws the title row.
    pub(crate) fn paint_trim_row(&mut self, dc: &ID2D1DeviceContext, w: f32) -> Result<bool> {
        if self.trimming.is_none() {
            return Ok(false);
        }
        let formats = self.trim_formats()?;
        let busy = self.work.is_some();
        let playing = self.content.transport().is_some_and(|t| t.playing());
        let Some(trim) = self.trimming.as_ref() else { return Ok(false) };
        let (text, ink) = if !self.title.notice.is_empty() {
            (self.title.notice.clone(), style::TEXT)
        } else {
            let room = trim_view::text_room(w);
            let texts = trim_view::row_texts(&trim.timeline, trim.playhead);
            let fitting = texts.iter().find(|text| text_width(&self.gfx, text, &formats.words) <= room);
            (fitting.or(texts.last()).cloned().unwrap_or_default(), style::TEXT_DIM)
        };
        let asking = trim.question.map(|selected| (trim.question_keyed.then_some(selected), trim.answers));
        let state = |button| ButtonState {
            hover: trim.hover == Some(button),
            pressed: trim.pressed == Some(button),
            disabled: trim.disabled(button, busy),
            focused: trim.focus == Some(button) && trim.question.is_none(),
        };
        trim_view::draw_row(dc, &formats, w, (&text, ink), playing, asking, state)?;
        Ok(true)
    }

    /// The row's text formats, made on the first draw and after a device change.
    fn trim_formats(&mut self) -> Result<RowFormats> {
        if let Some(formats) = self.trimming.as_ref().and_then(|t| t.formats.clone()) {
            return Ok(formats);
        }
        let glyphs = self.gfx.format(style::ICON_FONT, GLYPH_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        let words = self.gfx.format(style::UI_FONT, style::TITLE_SIZE, DWRITE_FONT_WEIGHT_NORMAL)?;
        // SAFETY: plain configuration of formats this function just made.
        unsafe {
            glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            words.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            words.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        }
        let formats = RowFormats { glyphs, words, question: question::Formats::new(&self.gfx)? };
        if let Some(trim) = self.trimming.as_mut() {
            trim.formats = Some(formats.clone());
        }
        Ok(formats)
    }

    /// The strip under the picture, on a card `w` by `h` DIPs, at the card's transform.
    pub(crate) fn paint_trim_strip(&mut self, dc: &ID2D1DeviceContext, w: f32, h: f32) -> Result<()> {
        let hairline = 1.0 / self.layout.scale;
        let (rim, header) = (self.look.rim, self.look.header);
        let span = self.strip_span(h);
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        let top = span.0;
        // A video's strip is a band like the title row under the picture; an audio card's waveform sits on the body.
        if !trim.audio {
            // SAFETY: plain fills on the open drawing session's context.
            unsafe {
                if let Some(header) = header {
                    dc.FillRectangle(&peep_viewer::rect(0.0, top, w, h), &peep_viewer::brush(dc, header)?);
                }
                dc.FillRectangle(&peep_viewer::rect(0.0, top, w, top + hairline), &peep_viewer::brush(dc, rim)?);
            }
        }
        for (frame, bitmap) in trim.frames.iter().zip(trim.bitmaps.iter_mut()) {
            if let (Some((fw, fh, pixels)), None) = (frame, bitmap.as_ref()) {
                *bitmap = Some(frame_bitmap(dc, *fw, *fh, pixels)?);
            }
        }
        let film = if trim.audio {
            if trim.peaks.is_empty() { Film::Nothing } else { Film::Peaks(&trim.peaks) }
        } else if trim.film_whole() {
            Film::Frames(&trim.bitmaps)
        } else {
            Film::Nothing
        };
        trim_view::draw_strip(dc, trim_view::strip_layout(w, span), &trim.timeline, film, trim.playhead, trim.selected)
    }

    /// The hovered row button's rectangle in screen pixels and what it does, for its tooltip.
    pub(crate) fn trim_tip(&self) -> Option<(crate::geometry::Px, &'static str)> {
        let trim = self.trimming.as_ref()?;
        let button = trim.hover.filter(|_| trim.pressed.is_none() && trim.drag.is_none())?;
        let (left, top, right, bottom) = trim_view::row_layout(self.rect.w as f32 / self.layout.scale).bounds(button)?;
        let s = self.layout.scale;
        let px = |dips: f32| (dips * s).round() as i32;
        let rect = crate::geometry::Px {
            x: self.rect.x + px(left),
            y: self.rect.y + px(top),
            w: px(right) - px(left),
            h: px(bottom) - px(top),
        };
        let words = if button == RowButton::Close && self.work.is_some() { "Cancel" } else { button.tooltip(self.activates) };
        Some((rect, words))
    }

    /// The job that saved the trim ended. A save that landed ends trim mode (the caller reloads the clip); one that
    /// failed or was canceled opens the clip again under the same handles, since the save made the player let go.
    pub(crate) fn trim_job_done(&mut self, job: Job, landed: bool) -> Result<()> {
        if job != Job::Trim || self.trimming.is_none() {
            return Ok(());
        }
        if landed {
            self.trimming = None;
            // The card loses the strip at once, top held, while the old clip still shows: the reload that follows
            // may wait for the trimmed clip's first frame, and until then the old picture, laid out for the card
            // without its strip, sat centered in the taller trim card, a strip's height lower (hand check,
            // 2026-11-23: "the window jumps a bit down then back up"). The reload's own layout holds the top too.
            self.keep = Some(crate::frame::Keep::Top);
            self.relayout()?;
            self.keep = Some(crate::frame::Keep::Top);
            return Ok(());
        }
        let kept = self.trimming.take();
        self.keep = Some(crate::frame::Keep::Top);
        self.reload()?;
        self.trimming = kept;
        self.fit_trim_room()?;
        let playhead = self.trimming.as_ref().map_or(0.0, |t| t.playhead);
        if let Some(transport) = self.content.transport() {
            transport.stay_paused();
            transport.set_bar_hidden(true);
            transport.seek(playhead);
        }
        Ok(())
    }
}

/// A filmstrip frame as a bitmap on the card's device.
fn frame_bitmap(dc: &ID2D1DeviceContext, w: u32, h: u32, pixels: &[u8]) -> Result<ID2D1Bitmap1> {
    let mut dpi = (LOGICAL_DPI, LOGICAL_DPI);
    // SAFETY: a plain query on the open drawing session's context.
    unsafe { dc.GetDpi(&mut dpi.0, &mut dpi.1) };
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        // At the card's DPI, the frame's pixels are the strip's own: it was decoded at the strip's height in pixels.
        dpiX: dpi.0,
        dpiY: dpi.1,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        ..Default::default()
    };
    // SAFETY: `pixels` holds `w * h` rows of `w * 4` bytes (`trim_scan::pixels_of`), read during the call.
    unsafe { dc.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(pixels.as_ptr().cast()), w * BGRA, &props) }
}

/// Pointer and keys while trimming. Each returns true when trim mode took the input.
impl<T> Card<T> {
    fn width_and_height(&self) -> (f32, f32) {
        (self.rect.w as f32 / self.layout.scale, self.rect.h as f32 / self.layout.scale)
    }

    pub(crate) fn trim_pointer_down(&mut self, x: i32, y: i32) -> Result<bool> {
        if self.trimming.is_none() {
            return Ok(false);
        }
        let (dx, dy) = self.dips_at(x, y);
        let (w, h) = self.width_and_height();
        if self.work.is_none() {
            self.title.notice.clear();
        }
        let asking = self.trimming.as_ref().is_some_and(|trim| trim.question.is_some());
        if dy < style::HEADER_H {
            let at = Point { x: dx, y: dy };
            if asking && self.trimming.as_mut().is_some_and(|trim| trim.answers.press(style::HEADER_INSET, at)) {
                self.redraw()?;
                return Ok(true);
            }
            // While the question is up, only Close (which asks again) takes a press.
            let hit = trim_view::row_layout(w).hit(dx, dy).filter(|button| !asking || *button == RowButton::Close);
            let Some(button) = hit else { return Ok(false) };
            if let Some(trim) = self.trimming.as_mut() {
                trim.pressed = Some(button);
                // The keyboard focus ring goes, as on any press of a button (`strip_pointer_down`).
                trim.focus = None;
            }
            self.redraw()?;
            return Ok(true);
        }
        // A resize edge reaches into the content's margin; the frame takes that press.
        if self.grab_kind_at(x, y).is_some() {
            return Ok(false);
        }
        let busy = self.work.is_some();
        let span = self.strip_span(h);
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        if trim.question.is_some() {
            return Ok(true);
        }
        if dy < span.0 {
            trim.picture_pressed = true;
            return Ok(true);
        }
        if busy || trim.timeline.duration <= 0.0 {
            return Ok(true);
        }
        let layout = trim_view::strip_layout(w, span);
        match layout.hit(&trim.timeline, dx, dy) {
            Some(StripPart::Handle(end)) => {
                trim.drag = Some(StripPart::Handle(end));
                trim.selected = end;
                let at = trim.timeline.at(end);
                self.trim_seek(at);
            }
            Some(StripPart::Film) => {
                trim.drag = Some(StripPart::Film);
                let at = trim.frames().snap(trim.timeline.t_of(dx, layout.film), trim.timeline.duration);
                self.trim_seek(at);
            }
            None => {}
        }
        self.redraw()?;
        Ok(true)
    }

    pub(crate) fn trim_pointer_up(&mut self, x: i32, y: i32) -> Result<bool> {
        let (dx, dy) = self.dips_at(x, y);
        let w = self.width_and_height().0;
        let on_picture = self.content_point(x, y).is_some();
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        if trim.answers.pressing() {
            // A key may have answered while the press was held; then the release has nothing left to answer.
            let answer = trim.answers.release(style::HEADER_INSET, Point { x: dx, y: dy }).filter(|_| trim.question.is_some());
            match answer {
                Some(discard) => self.answer_question(discard)?,
                None => self.redraw()?,
            }
            return Ok(true);
        }
        if let Some(pressed) = trim.pressed.take() {
            if dy < style::HEADER_H && trim_view::row_layout(w).hit(dx, dy) == Some(pressed) {
                self.press_trim_button(pressed)?;
            }
            self.redraw()?;
            return Ok(true);
        }
        if trim.drag.take().is_some() {
            self.redraw()?;
            return Ok(true);
        }
        if std::mem::take(&mut trim.picture_pressed) {
            if on_picture && self.work.is_none() {
                self.toggle_kept_play()?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// The press was lost: a drag in progress stops where it was.
    pub(crate) fn trim_cancel(&mut self) -> Result<bool> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        trim.drag = None;
        trim.pressed = None;
        trim.answers.cancel();
        trim.picture_pressed = false;
        self.finish_grab();
        self.redraw().map(|()| true)
    }

    /// The pointer moved, or left (None): a drag follows it, and the row's buttons light under it.
    pub(crate) fn trim_hover(&mut self, at: Option<(i32, i32)>) -> Result<bool> {
        if self.trimming.is_none() || self.grab.is_some() {
            return Ok(false);
        }
        let (w, h) = self.width_and_height();
        let dips = at.map(|(x, y)| self.dips_at(x, y));
        let span = self.strip_span(h);
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        trim.pointer = at;
        let layout = trim_view::strip_layout(w, span);
        if let (Some(drag), Some((dx, _))) = (trim.drag, dips) {
            let t = trim.timeline.t_of(dx, layout.film);
            let frames = trim.frames();
            let to = match drag {
                StripPart::Handle(end) => {
                    trim.timeline.set(end, t, frames);
                    trim.untouched = false;
                    trim.timeline.at(end)
                }
                StripPart::Film => frames.snap(t, trim.timeline.duration),
            };
            if to != trim.playhead {
                self.trim_seek(to);
                self.redraw()?;
            }
            return Ok(true);
        }
        // While the question is up its answers take the hover, only Close lights on the row, and the strip takes no
        // drag, so its handles keep the arrow (Cohesion rule 13).
        let asking = trim.question.is_some();
        let on_row = dips.filter(|(_, dy)| *dy < style::HEADER_H);
        let answers_at = on_row.filter(|_| asking).map(|(x, y)| Point { x, y });
        let answers_changed = trim.answers.hover(style::HEADER_INSET, answers_at);
        let hover = on_row
            .and_then(|(dx, dy)| trim_view::row_layout(w).hit(dx, dy))
            .filter(|button| !asking || *button == RowButton::Close);
        let on_handle =
            !asking && dips.and_then(|(dx, dy)| layout.hit(&trim.timeline, dx, dy)).is_some_and(|part| part != StripPart::Film);
        let changed = answers_changed || hover != trim.hover;
        trim.hover = hover;
        if on_handle {
            peep_viewer::cursor::set(Shape::SizeWe);
        } else {
            peep_viewer::cursor::forget();
        }
        self.update_tip(at);
        if changed {
            self.redraw()?;
        }
        Ok(true)
    }

    /// The wheel over the strip: Ctrl zooms the timeline around the pointer, a plain wheel pans a zoomed one. Over
    /// the picture it is the content's, as on any card.
    pub(crate) fn trim_wheel(&mut self, notches: f32) -> Result<bool> {
        let (w, h) = self.width_and_height();
        let Some(trim) = self.trimming.as_ref() else { return Ok(false) };
        let Some((x, y)) = trim.pointer else { return Ok(false) };
        let (dx, dy) = self.dips_at(x, y);
        let span = self.strip_span(h);
        if dy < span.0 {
            return Ok(false);
        }
        let Some(trim) = self.trimming.as_mut() else { return Ok(false) };
        let film = trim_view::strip_layout(w, span).film;
        if held(VK_CONTROL.0) {
            let (around, frames, audio) = (trim.timeline.t_of(dx, film), trim.frames(), trim.audio);
            trim.timeline.zoom(notches, around, frames, audio);
        } else {
            trim.timeline.pan(notches);
        }
        self.redraw().map(|()| true)
    }

    /// A row button's press, released on it.
    fn press_trim_button(&mut self, button: RowButton) -> Result<()> {
        if button == RowButton::Close {
            return self.request_close();
        }
        if self.work.is_some() {
            return Ok(());
        }
        match button {
            RowButton::Back | RowButton::Forward => {
                let forward = button == RowButton::Forward;
                if held(VK_SHIFT.0) { self.nudge_selected(forward) } else { self.step_frame(forward) }
            }
            RowButton::Play => self.toggle_kept_play(),
            RowButton::Save => self.save_trim(),
            RowButton::Close => Ok(()),
        }
    }

    /// Close or Esc: cancels a save under way, else leaves Trim at once when no handle has moved, else asks first
    /// whether to throw the moved handles away (`close_step`).
    fn request_close(&mut self) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        match close_step(self.work.is_some(), trim.untouched) {
            Close::CancelSave => {
                self.cancel_work();
                Ok(())
            }
            Close::Ask => {
                trim.question = Some(false);
                trim.question_keyed = false;
                // The question takes the row's place; after it, Tab starts from the first button again.
                trim.focus = None;
                (self.log)(&format!("card {}: trim asks to discard the moved handles", self.title.name()));
                // A press in progress on the strip doesn't carry on behind the question.
                trim.drag = None;
                self.redraw()
            }
            Close::End => self.end_trim(),
        }
    }

    /// An answer to the question: Discard leaves Trim, Keep editing goes back to the handles.
    fn answer_question(&mut self, discard: bool) -> Result<()> {
        if let Some(trim) = self.trimming.as_mut() {
            trim.question = None;
        }
        (self.log)(&format!(
            "card {}: trim question answered: {}",
            self.title.name(),
            if discard { "discard" } else { "keep editing" }
        ));
        if discard { self.end_trim() } else { self.redraw() }
    }

    /// Moves the playhead (and the picture) to `t`, pausing playback.
    fn trim_seek(&mut self, t: f64) {
        let Some(trim) = self.trimming.as_mut() else { return };
        trim.playhead = t;
        trim.playing = false;
        trim.timeline.show(t);
        if let Some(transport) = self.content.transport() {
            transport.set_playing(false);
            transport.seek(t);
        }
    }

    /// `,` and `.`: the playhead a frame back or forward.
    fn step_frame(&mut self, forward: bool) -> Result<()> {
        let Some(trim) = self.trimming.as_ref() else { return Ok(()) };
        let frames = trim.frames();
        let to = frames.snap(trim.playhead + if forward { frames.step } else { -frames.step }, trim.timeline.duration);
        self.trim_seek(to);
        self.redraw()
    }

    /// Shift with `,` or `.`: the selected end a frame back or forward, with the playhead on it.
    fn nudge_selected(&mut self, forward: bool) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        let (frames, end) = (trim.frames(), trim.selected);
        let to = trim.timeline.at(end) + if forward { frames.step } else { -frames.step };
        trim.timeline.set(end, to, frames);
        trim.untouched = false;
        let at = trim.timeline.at(end);
        self.trim_seek(at);
        self.redraw()
    }

    /// I and O: the start or end at the playhead; that end is the selected one after.
    fn set_end_at_playhead(&mut self, end: End) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        let frames = trim.frames();
        trim.timeline.set(end, trim.playhead, frames);
        trim.selected = end;
        trim.untouched = false;
        self.redraw()
    }

    /// Space or Play: plays the kept part from its start (or from the playhead, when that is inside it and not at
    /// its last frame), or pauses.
    fn toggle_kept_play(&mut self) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        let Some(transport) = self.content.transport() else { return Ok(()) };
        if transport.playing() {
            transport.set_playing(false);
            trim.playing = false;
            trim.playhead = transport.position();
        } else {
            let step = trim.frames().step;
            let (start, end) = (trim.timeline.start, trim.timeline.end);
            if trim.playhead < start || trim.playhead >= end - RESTART_WITHIN_FRAMES * step {
                trim.playhead = start;
                transport.seek(start);
            }
            transport.set_playing(true);
            trim.playing = true;
        }
        self.redraw()
    }

    /// Save: the kept part goes over the file through the journal, on a worker, with its progress in the row. The
    /// player lets go of the file first, since Windows won't replace a file it holds open.
    fn save_trim(&mut self) -> Result<()> {
        let Some(trim) = self.trimming.as_mut() else { return Ok(()) };
        if self.work.is_some() || trim.timeline.duration <= 0.0 || trim.timeline.keeps_all(trim.frames()) {
            return Ok(());
        }
        let keep = trim::Keep { start: trim.timeline.start, end: trim.timeline.end };
        let stamp = trim.stamp.clone();
        trim.playing = false;
        // The scan's reader holds the file too; it stops at its next sample. The player lets go in `start_with`.
        trim.scan = None;
        (self.log)(&format!("card {}: trim keeps {:.3} s to {:.3} s", self.title.name(), keep.start, keep.end));
        let log = self.log;
        self.start_with(Job::Trim, move |file, progress, window, cancellation| {
            crate::trim_save::save(file, keep, &stamp, progress, window, cancellation, log)
        })
    }
}

/// What Close or Esc does on the trim row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Close {
    /// A save is under way: it is canceled (one that can't stop is left to finish), and Trim stays.
    CancelSave,
    /// Moved handles would be lost: the question comes up.
    Ask,
    /// Nothing to lose: Trim ends at once.
    End,
}

/// Which `Close` applies: a save under way comes first, then whether a handle has moved (`Trimming::untouched`).
fn close_step(saving: bool, untouched: bool) -> Close {
    match (saving, untouched) {
        (true, _) => Close::CancelSave,
        (false, false) => Close::Ask,
        (false, true) => Close::End,
    }
}

#[cfg(test)]
mod tests {
    use super::{Close, close_step};
    use crate::frame::{Keep, kept};
    use crate::geometry::Px;

    const BOUNDS: Px = Px { x: 0, y: 0, w: 1920, h: 1080 };

    #[test]
    fn the_strip_grows_the_card_downward_and_a_wider_audio_card_about_its_middle() {
        let before = Px { x: 300, y: 100, w: 640, h: 400 };
        assert_eq!(kept(Keep::Top, before, Px { h: 460, ..before }, BOUNDS), Px { h: 460, ..before });
        assert_eq!(kept(Keep::Top, before, Px { w: 740, ..before }, BOUNDS), Px { x: 250, w: 740, ..before });
    }

    #[test]
    fn a_card_at_the_bottom_of_its_room_is_pushed_up_to_fit() {
        let before = Px { x: 300, y: 700, w: 640, h: 360 };
        assert_eq!(kept(Keep::Top, before, Px { h: 420, ..before }, BOUNDS).y, 660);
    }

    #[test]
    fn a_turned_card_keeps_its_size_and_place_unless_the_room_runs_out() {
        // Portrait to landscape: the card stays as it was and the picture refits inside it.
        let before = Px { x: 1000, y: 100, w: 400, h: 600 };
        assert_eq!(kept(Keep::Size, before, Px { w: 600, h: 400, ..before }, BOUNDS), before);
        // A card partly outside its room (the work area shrank) is pushed back inside, and only then moves.
        let outside = Px { x: -50, y: 100, w: 400, h: 600 };
        assert_eq!(kept(Keep::Size, outside, Px { w: 600, h: 400, ..outside }, BOUNDS), Px { x: 0, ..outside });
    }

    #[test]
    fn close_leaves_at_once_with_untouched_handles_and_asks_once_one_moved() {
        assert_eq!(close_step(false, true), Close::End);
        assert_eq!(close_step(false, false), Close::Ask);
    }

    #[test]
    fn close_while_a_save_runs_cancels_it_whatever_the_handles() {
        assert_eq!(close_step(true, true), Close::CancelSave);
        assert_eq!(close_step(true, false), Close::CancelSave);
    }
}
