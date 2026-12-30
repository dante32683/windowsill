//! Trim mode's geometry and drawing (`trim_mode.rs` holds its state and input; `docs/trim.md`, The UI): the
//! timeline (which stretch of the clip the strip shows, zoomed by Ctrl+wheel), frame snapping, the trim row that
//! takes the title row's place (frame step, play, the kept length, Save, Close), and the strip under the picture
//! (the filmstrip or waveform, the dimmed cut-off parts, the two yellow handles, the playhead). Pure layout is
//! tested here; the drawing calls only fill rectangles and draw text and bitmaps.

use crate::{actions::ACTION_SIZE, question};
use peep_viewer::{brush, draw_text, rect, style};
use windows::{
    Win32::Graphics::{
        Direct2D::{
            Common::{D2D_RECT_F, D2D1_COLOR_F},
            D2D1_INTERPOLATION_MODE_LINEAR, D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1DeviceContext,
        },
        DirectWrite::IDWriteTextFormat,
    },
    core::Result,
};

/// The strip under a video's picture, in DIPs: the film between two paddings. An audio card's strip takes the whole
/// body instead (`trim_mode::trim_strip_h`), its film as tall as the card allows.
pub(crate) const FILM_H: f32 = 44.0;
const STRIP_PAD: f32 = 8.0;
pub(crate) const STRIP_H: f32 = FILM_H + 2.0 * STRIP_PAD;
/// A handle's grip width, outside the kept range, and the yellow frame's top and bottom edges over it.
const HANDLE_W: f32 = 12.0;
const FRAME_EDGE: f32 = 3.0;
/// A press this far outside a handle still takes it, so a thin handle is easy to grab.
const HANDLE_HIT_PAD: f32 = 6.0;
/// The handles' yellow: Apple's system yellow in dark mode (Human Interface Guidelines, Color), as Quick Look draws
/// its trim handles.
const HANDLE_COLOR: D2D1_COLOR_F = style::rgb(0xFFD60A);
/// The handle the keys and Shift-clicks don't move is this darker yellow (the handle color at 60%), so the selected
/// one stands out at a glance.
const HANDLE_IDLE_COLOR: D2D1_COLOR_F = style::rgb(0x998006);
/// The grip line drawn on each handle, dark on the yellow: a thick, tall one on the selected handle and a thin,
/// short one on the other.
const GRIP_COLOR: D2D1_COLOR_F = style::rgba(0x000000, 0.6);
const GRIP_SELECTED: (f32, f32) = (3.0, 22.0);
const GRIP_IDLE: (f32, f32) = (2.0, 10.0);
/// What is cut off is drawn under this scrim.
const CUT_SCRIM: D2D1_COLOR_F = style::rgba(0x000000, 0.6);
/// The film's own background before its frames arrive, and the waveform's ink.
const FILM_BACKGROUND: D2D1_COLOR_F = style::rgba(0xFFFFFF, 0.06);
const WAVE_COLOR: D2D1_COLOR_F = style::rgba(0xFFFFFF, 0.55);
/// The waveform is scaled so the clip's loudest sample reaches the film's edge, but never by more than for a peak
/// this loud (about -26 dBFS), so a silent or near-silent clip stays a flat line instead of magnified noise.
const PEAK_FLOOR: f32 = 0.05;
/// The playhead: a white line across the film.
const PLAYHEAD_W: f32 = 2.0;
const PLAYHEAD_COLOR: D2D1_COLOR_F = style::rgb(0xFFFFFF);
/// The row's buttons: the action strip's fills (`actions.rs`).
const HOVER_FILL: f32 = style::ACTION_HOVER_FILL;
const PRESSED_FILL: f32 = style::ACTION_PRESSED_FILL;
const BUTTON_GAP: f32 = 4.0;
/// Between the left buttons and the text, and the text and the right buttons.
const TEXT_GAP: f32 = 10.0;
/// The Segoe Fluent Icons glyphs of the row (Microsoft Learn, "Segoe Fluent Icons font"): ChevronLeft E76B and
/// ChevronRight E76C step a frame (Previous E892 and Next E893 read as skip to start or next track), Play E768 and
/// Pause E769, Save E74E, ChromeClose E8BB for Close (it leaves Trim, as the edit row's Close leaves Markup, in the
/// same place).
const GLYPH_BACK: &str = "\u{E76B}";
const GLYPH_FORWARD: &str = "\u{E76C}";
const GLYPH_PLAY: &str = "\u{E768}";
const GLYPH_PAUSE: &str = "\u{E769}";
const GLYPH_SAVE: &str = "\u{E74E}";
const GLYPH_CLOSE: &str = "\u{E8BB}";
/// One Ctrl+wheel notch zooms the timeline by this much.
const ZOOM_PER_NOTCH: f64 = 1.25;
/// A plain wheel notch over a zoomed strip pans by this share of what it shows.
const PAN_PER_NOTCH: f64 = 0.15;
/// The closest zoom shows this many frames across the strip.
const MIN_VISIBLE_FRAMES: f64 = 20.0;
/// Audio has no frames: the handles snap and step by this much, and the closest zoom shows `MIN_VISIBLE_AUDIO`.
pub(crate) const AUDIO_STEP: f64 = 0.01;
const MIN_VISIBLE_AUDIO: f64 = 0.5;
/// What is assumed of a video until the scan reads its real rate.
pub(crate) const DEFAULT_FPS: f64 = 30.0;
const SECONDS_PER_MINUTE: u64 = 60;
const SECONDS_PER_HOUR: u64 = 3600;
const CENTIS_PER_SECOND: f64 = 100.0;

/// One of the two ends of the kept range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Start,
    End,
}

/// The trim row's buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowButton {
    Back,
    Play,
    Forward,
    Save,
    Close,
}

impl RowButton {
    /// The words in the button's tooltip, with the key on a card that takes the keyboard.
    pub(crate) fn tooltip(self, keys: bool) -> &'static str {
        match (self, keys) {
            (RowButton::Back, true) => "Previous frame (,)",
            (RowButton::Back, false) => "Previous frame (Shift: move the selected handle)",
            (RowButton::Forward, true) => "Next frame (.)",
            (RowButton::Forward, false) => "Next frame (Shift: move the selected handle)",
            (RowButton::Play, true) => "Play the kept part (Space)",
            (RowButton::Play, false) => "Play the kept part",
            // Markup's row says "Close markup (Esc)" for the same button in the same place.
            (RowButton::Close, true) => "Close trim (Esc)",
            (RowButton::Close, false) => "Close trim",
            (RowButton::Save, true) => "Save (Ctrl+S)",
            (RowButton::Save, false) => "Save",
        }
    }
}

/// What a press on the strip lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StripPart {
    Handle(End),
    /// The film itself: the playhead goes there.
    Film,
}

/// The step a frame takes: one frame of the video, or `AUDIO_STEP`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Frames {
    pub step: f64,
}

impl Frames {
    pub(crate) fn of(fps: Option<f64>, audio: bool) -> Frames {
        let step = if audio { AUDIO_STEP } else { 1.0 / fps.filter(|f| f.is_finite() && *f > 0.0).unwrap_or(DEFAULT_FPS) };
        Frames { step }
    }

    /// The frame boundary nearest `t`, within `0..=duration` (the end of the clip counts, off the grid or not).
    pub(crate) fn snap(self, t: f64, duration: f64) -> f64 {
        if duration > 0.0 && t >= duration - self.step / 2.0 {
            return duration;
        }
        ((t / self.step).round() * self.step).clamp(0.0, duration.max(0.0))
    }
}

/// The kept range and what the strip shows of the clip, in seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Timeline {
    pub duration: f64,
    pub start: f64,
    pub end: f64,
    /// The stretch the strip shows: `view_start` to `view_start + view_span`.
    pub view_start: f64,
    pub view_span: f64,
}

impl Timeline {
    /// The whole clip kept and shown.
    pub(crate) fn whole(duration: f64) -> Timeline {
        Timeline { duration, start: 0.0, end: duration, view_start: 0.0, view_span: duration }
    }

    /// Whether the range keeps the whole clip, so there is nothing to save.
    pub(crate) fn keeps_all(&self, frames: Frames) -> bool {
        self.start <= frames.step / 2.0 && self.end >= self.duration - frames.step / 2.0
    }

    pub(crate) fn kept(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    /// Where time `t` lies on a film running from `left` to `right` DIPs.
    pub(crate) fn x_of(&self, t: f64, (left, right): (f32, f32)) -> f32 {
        if self.view_span <= 0.0 {
            return left;
        }
        left + ((t - self.view_start) / self.view_span) as f32 * (right - left)
    }

    /// The time at `x` on the film, clamped to the clip.
    pub(crate) fn t_of(&self, x: f32, (left, right): (f32, f32)) -> f64 {
        let share = f64::from((x - left) / (right - left).max(1.0));
        (self.view_start + share * self.view_span).clamp(0.0, self.duration.max(0.0))
    }

    /// Moves one end to `t` (snapped), never past the other end less a frame.
    pub(crate) fn set(&mut self, end: End, t: f64, frames: Frames) {
        let t = frames.snap(t, self.duration);
        match end {
            End::Start => self.start = t.min(self.end - frames.step).max(0.0),
            End::End => self.end = t.max(self.start + frames.step).min(self.duration),
        }
    }

    /// Puts both ends back on `frames`' grid, a frame apart at least: the clip's frame rate arrives with the scan,
    /// after a handle may already have moved on the default rate's grid.
    pub(crate) fn resnap(&mut self, frames: Frames) {
        let (start, end) = (self.start, self.end.min(self.duration));
        self.start = frames.snap(start, self.duration).min(self.duration - frames.step).max(0.0);
        self.end = frames.snap(end, self.duration).max(self.start + frames.step).min(self.duration);
    }

    pub(crate) fn at(&self, end: End) -> f64 {
        match end {
            End::Start => self.start,
            End::End => self.end,
        }
    }

    /// Zooms by `notches` (positive closer) around time `around`, which stays where it is on the strip.
    pub(crate) fn zoom(&mut self, notches: f32, around: f64, frames: Frames, audio: bool) {
        if self.duration <= 0.0 {
            return;
        }
        let closest = if audio { MIN_VISIBLE_AUDIO } else { frames.step * MIN_VISIBLE_FRAMES };
        let span = (self.view_span / ZOOM_PER_NOTCH.powf(f64::from(notches))).clamp(closest.min(self.duration), self.duration);
        let share = if self.view_span > 0.0 { (around - self.view_start) / self.view_span } else { 0.0 };
        self.view_span = span;
        self.view_start = around - share * span;
        self.clamp_view();
    }

    /// Pans a zoomed strip by `notches` (positive toward the start, as the wheel scrolls up).
    pub(crate) fn pan(&mut self, notches: f32) {
        self.view_start -= f64::from(notches) * PAN_PER_NOTCH * self.view_span;
        self.clamp_view();
    }

    /// Scrolls the strip just enough that `t` is on it.
    pub(crate) fn show(&mut self, t: f64) {
        if t < self.view_start {
            self.view_start = t;
        } else if t > self.view_start + self.view_span {
            self.view_start = t - self.view_span;
        }
        self.clamp_view();
    }

    fn clamp_view(&mut self) {
        self.view_span = self.view_span.clamp(0.0, self.duration.max(0.0));
        self.view_start = self.view_start.clamp(0.0, (self.duration - self.view_span).max(0.0));
    }
}

/// The strip's height on a card whose body (under the trim row) is `body` DIPs tall: `STRIP_H` under a video's
/// picture, or the whole body on an audio card, never less than `STRIP_H`.
pub(crate) fn strip_h(audio: bool, body: f32) -> f32 {
    if audio { body.max(STRIP_H) } else { STRIP_H }
}

/// Where the strip's parts sit on a card `w` DIPs wide whose strip spans `top` to `bottom` (card DIPs).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StripLayout {
    pub top: f32,
    pub bottom: f32,
    /// The film's left and right edges: room for a handle stays outside each.
    pub film: (f32, f32),
    pub film_top: f32,
}

pub(crate) fn strip_layout(w: f32, (top, bottom): (f32, f32)) -> StripLayout {
    let left = style::HEADER_INSET + HANDLE_W;
    let right = (w - style::HEADER_INSET - HANDLE_W).max(left + 1.0);
    // Never shorter than a video's strip, so a film always has its height.
    let bottom = bottom.max(top + STRIP_H);
    StripLayout { top, bottom, film: (left, right), film_top: top + STRIP_PAD }
}

impl StripLayout {
    fn film_bottom(&self) -> f32 {
        self.bottom - STRIP_PAD
    }

    fn film_h(&self) -> f32 {
        self.film_bottom() - self.film_top
    }

    /// A handle's grip, in card DIPs: the start's right edge and the end's left edge sit on their times.
    fn handle(&self, timeline: &Timeline, end: End) -> D2D_RECT_F {
        let x = timeline.x_of(timeline.at(end), self.film);
        let (left, right) = match end {
            End::Start => (x - HANDLE_W, x),
            End::End => (x, x + HANDLE_W),
        };
        rect(left, self.film_top, right, self.film_bottom())
    }

    /// What a press at (x, y) card DIPs takes: a handle (the nearer one where they overlap), else the film.
    pub(crate) fn hit(&self, timeline: &Timeline, x: f32, y: f32) -> Option<StripPart> {
        if !(self.top..self.bottom).contains(&y) {
            return None;
        }
        let distance = |end| {
            let r = self.handle(timeline, end);
            let inside = (r.left - HANDLE_HIT_PAD..r.right + HANDLE_HIT_PAD).contains(&x);
            inside.then(|| (x - (r.left + r.right) / 2.0).abs())
        };
        match (distance(End::Start), distance(End::End)) {
            (Some(a), Some(b)) => Some(StripPart::Handle(if a <= b { End::Start } else { End::End })),
            (Some(_), None) => Some(StripPart::Handle(End::Start)),
            (None, Some(_)) => Some(StripPart::Handle(End::End)),
            (None, None) if (self.film.0..self.film.1).contains(&x) => Some(StripPart::Film),
            (None, None) => None,
        }
    }
}

/// The trim row's buttons on a card `w` DIPs wide: Back, Play, Forward from the left inset; Save and Close at the
/// right inset, where Markup's row has its Save and Close; and the text's room between them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RowLayout {
    pub buttons: Vec<(RowButton, f32)>,
    pub text: (f32, f32),
}

pub(crate) fn row_layout(w: f32) -> RowLayout {
    let step = ACTION_SIZE + BUTTON_GAP;
    let mut buttons = Vec::new();
    for (i, button) in [RowButton::Back, RowButton::Play, RowButton::Forward].into_iter().enumerate() {
        buttons.push((button, style::HEADER_INSET + i as f32 * step));
    }
    let right = w - style::HEADER_INSET - ACTION_SIZE;
    buttons.push((RowButton::Close, right));
    buttons.push((RowButton::Save, right - step));
    let text = (style::HEADER_INSET + 3.0 * step - BUTTON_GAP + TEXT_GAP, right - step - TEXT_GAP);
    RowLayout { buttons, text }
}

impl RowLayout {
    fn square(left: f32) -> D2D_RECT_F {
        let top = (style::HEADER_H - ACTION_SIZE) / 2.0;
        rect(left, top, left + ACTION_SIZE, top + ACTION_SIZE)
    }

    pub(crate) fn hit(&self, x: f32, y: f32) -> Option<RowButton> {
        self.buttons.iter().find_map(|&(button, left)| {
            let r = Self::square(left);
            (x >= r.left && x < r.right && y >= r.top && y < r.bottom).then_some(button)
        })
    }

    /// The buttons left to right, the order Tab walks them: the steps and Play, then Save and Close.
    pub(crate) fn tab_order(&self) -> Vec<RowButton> {
        let mut buttons = self.buttons.clone();
        buttons.sort_by(|a, b| a.1.total_cmp(&b.1));
        buttons.into_iter().map(|(button, _)| button).collect()
    }

    /// A button's square (left, top, right, bottom) in card DIPs.
    pub(crate) fn bounds(&self, button: RowButton) -> Option<(f32, f32, f32, f32)> {
        let &(_, left) = self.buttons.iter().find(|(b, _)| *b == button)?;
        let r = Self::square(left);
        Some((r.left, r.top, r.right, r.bottom))
    }
}

/// `m:ss.cc`, or `h:mm:ss.cc` from an hour up: a player's time with hundredths, so a frame step shows.
pub(crate) fn time_text(seconds: f64) -> String {
    let centis = (seconds.max(0.0) * CENTIS_PER_SECOND).round() as u64;
    let (whole, cc) = (centis / CENTIS_PER_SECOND as u64, centis % CENTIS_PER_SECOND as u64);
    let (h, m, s) = (whole / SECONDS_PER_HOUR, whole / SECONDS_PER_MINUTE % SECONDS_PER_MINUTE, whole % SECONDS_PER_MINUTE);
    if h > 0 { format!("{h}:{m:02}:{s:02}.{cc:02}") } else { format!("{m}:{s:02}.{cc:02}") }
}

/// The row's words, longest first: the mode, the playhead, and the kept length of the whole. The row shows the
/// first that fits its room, so a narrow card drops the mode, then the playhead.
pub(crate) fn row_texts(timeline: &Timeline, playhead: f64) -> Vec<String> {
    if timeline.duration <= 0.0 {
        return vec!["Reading the clip".to_owned()];
    }
    let at = format!("Playhead {}", time_text(playhead));
    let keeps = format!("Keeps {} of {}", time_text(timeline.kept()), time_text(timeline.duration));
    vec![format!("Trim  ·  {at}  ·  {keeps}"), format!("{at}  ·  {keeps}"), keeps]
}

/// The row's room for its words, in DIPs, on a card `w` DIPs wide.
pub(crate) fn text_room(w: f32) -> f32 {
    let (left, right) = row_layout(w).text;
    (right - left).max(0.0)
}

/// How a row button looks now.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ButtonState {
    pub hover: bool,
    pub pressed: bool,
    pub disabled: bool,
    /// The keyboard focus ring is on it (Tab put it there, on a card that takes the keyboard).
    pub focused: bool,
}

/// The trim row's text formats: the buttons' glyphs, the row's words, and the discard question's own.
#[derive(Clone)]
pub(crate) struct RowFormats {
    pub glyphs: IDWriteTextFormat,
    pub words: IDWriteTextFormat,
    pub question: question::Formats,
}

/// Draws the trim row's buttons and the text (with its color) on a card `w` DIPs wide. `state` says how each button
/// looks and `playing` picks Play's glyph. With `asking` (which answer the keyboard is on, and the pointer on the
/// answers), the discard question takes the steps, the text, and Save's place and only Close stays, as the edit
/// row's question leaves its commands.
pub(crate) fn draw_row(
    dc: &ID2D1DeviceContext,
    formats: &RowFormats,
    w: f32,
    (text, ink): (&str, D2D1_COLOR_F),
    playing: bool,
    asking: Option<(Option<bool>, question::Pointer)>,
    state: impl Fn(RowButton) -> ButtonState,
) -> Result<()> {
    let (glyphs, words) = (&formats.glyphs, &formats.words);
    let layout = row_layout(w);
    let radius = sill::shape::CONTROL_RADIUS;
    for &(button, left) in &layout.buttons {
        if asking.is_some() && button != RowButton::Close {
            continue;
        }
        // On whole pixels, so the hover fill and the focus ring leave an even gap (`sill::shape::snap_rect`).
        let square = peep_viewer::snapped(dc, RowLayout::square(left));
        let look = state(button);
        if (look.hover || look.pressed) && !look.disabled {
            let fill = style::rgba(0xFFFFFF, if look.pressed { PRESSED_FILL } else { HOVER_FILL });
            let tile = D2D1_ROUNDED_RECT { rect: square, radiusX: radius, radiusY: radius };
            // SAFETY: a plain fill on the open drawing session's context.
            unsafe { dc.FillRoundedRectangle(&tile, &brush(dc, fill)?) };
        }
        let color = if look.disabled {
            style::TEXT_DISABLED
        } else if look.hover || look.pressed || look.focused {
            style::TEXT
        } else {
            style::TEXT_DIM
        };
        if look.focused {
            crate::actions::draw_focus_ring(dc, square, sill::shape::RingPlace::Outside)?;
        }
        let glyph = match button {
            RowButton::Back => GLYPH_BACK,
            RowButton::Forward => GLYPH_FORWARD,
            RowButton::Play if playing => GLYPH_PAUSE,
            RowButton::Play => GLYPH_PLAY,
            RowButton::Close => GLYPH_CLOSE,
            RowButton::Save => GLYPH_SAVE,
        };
        draw_text(dc, glyph, glyphs, square, color)?;
    }
    if let Some((ringed, pointer)) = asking {
        let close = layout.bounds(RowButton::Close).map_or(w, |(left, ..)| left);
        question::draw(dc, &formats.question, (style::HEADER_INSET, close - TEXT_GAP), ringed, pointer)?;
    } else if layout.text.1 > layout.text.0 {
        draw_text(dc, text, words, rect(layout.text.0, 0.0, layout.text.1, style::HEADER_H), ink)?;
    }
    Ok(())
}

/// What the strip draws in the film: the thumbnails in their slots, or the waveform's peaks.
pub(crate) enum Film<'a> {
    /// Frames at even times across the clip: slot `i` of `n` stands for `(i + 0.5) / n` of it.
    Frames(&'a [Option<ID2D1Bitmap1>]),
    /// (min, max) of the samples in each of the buckets that split the clip evenly.
    Peaks(&'a [(f32, f32)]),
    Nothing,
}

/// Draws the strip: the film, the cut-off parts under a scrim, the yellow frame and handles, and the playhead.
/// `selected` is the handle the keys nudge, drawn with its grip line.
pub(crate) fn draw_strip(
    dc: &ID2D1DeviceContext,
    layout: StripLayout,
    timeline: &Timeline,
    film: Film<'_>,
    playhead: f64,
    selected: End,
) -> Result<()> {
    let (left, right) = layout.film;
    let (top, bottom) = (layout.film_top, layout.film_bottom());
    let fill = |r: D2D_RECT_F, color: D2D1_COLOR_F| -> Result<()> {
        // SAFETY: a plain fill on the open drawing session's context.
        unsafe { dc.FillRectangle(&r, &brush(dc, color)?) };
        Ok(())
    };
    // SAFETY: the clip is popped below on every path that pushed it.
    unsafe {
        dc.PushAxisAlignedClip(&rect(left, top, right, bottom), windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED)
    };
    let drawn = (|| -> Result<()> {
        fill(rect(left, top, right, bottom), FILM_BACKGROUND)?;
        match film {
            Film::Frames(frames) => draw_frames(dc, layout, timeline, frames)?,
            Film::Peaks(peaks) => draw_peaks(dc, layout, timeline, peaks)?,
            Film::Nothing => {}
        }
        let (start, end) = (timeline.x_of(timeline.start, layout.film), timeline.x_of(timeline.end, layout.film));
        fill(rect(left, top, start.max(left), bottom), CUT_SCRIM)?;
        fill(rect(end.min(right), top, right, bottom), CUT_SCRIM)?;
        Ok(())
    })();
    // SAFETY: pairs the push above.
    unsafe { dc.PopAxisAlignedClip() };
    drawn?;
    // The yellow frame: its top and bottom edges over the kept range, and the two handles.
    let (start, end) = (timeline.x_of(timeline.start, layout.film), timeline.x_of(timeline.end, layout.film));
    let (start_c, end_c) = (start.clamp(left, right), end.clamp(left, right));
    fill(rect(start_c, top, end_c, top + FRAME_EDGE), HANDLE_COLOR)?;
    fill(rect(start_c, bottom - FRAME_EDGE, end_c, bottom), HANDLE_COLOR)?;
    for end_kind in [End::Start, End::End] {
        let handle = layout.handle(timeline, end_kind);
        // A handle scrolled off the strip isn't drawn.
        if handle.right < left - HANDLE_W || handle.left > right + HANDLE_W {
            continue;
        }
        let radius = sill::shape::CONTROL_RADIUS;
        let tile = D2D1_ROUNDED_RECT { rect: handle, radiusX: radius, radiusY: radius };
        let (color, (grip_w, grip_h)) =
            if end_kind == selected { (HANDLE_COLOR, GRIP_SELECTED) } else { (HANDLE_IDLE_COLOR, GRIP_IDLE) };
        // SAFETY: a plain fill on the open drawing session's context.
        unsafe { dc.FillRoundedRectangle(&tile, &brush(dc, color)?) };
        // Only the outer corners are round: the side against the kept range is square, so the frame's top and bottom
        // edges run into the handle with no notch (Quick Look's trim frame is one shape).
        let cx = (handle.left + handle.right) / 2.0;
        let inner = match end_kind {
            End::Start => rect(cx, handle.top, handle.right, handle.bottom),
            End::End => rect(handle.left, handle.top, cx, handle.bottom),
        };
        fill(inner, color)?;
        // The grip: a rounded line, not a hard bar.
        let cy = (top + bottom) / 2.0;
        let grip = D2D1_ROUNDED_RECT {
            rect: rect(cx - grip_w / 2.0, cy - grip_h / 2.0, cx + grip_w / 2.0, cy + grip_h / 2.0),
            radiusX: grip_w / 2.0,
            radiusY: grip_w / 2.0,
        };
        // SAFETY: a plain fill on the open drawing session's context.
        unsafe { dc.FillRoundedRectangle(&grip, &brush(dc, GRIP_COLOR)?) };
    }
    let x = timeline.x_of(playhead, layout.film);
    if (left..=right).contains(&x) {
        fill(rect(x - PLAYHEAD_W / 2.0, top - STRIP_PAD / 2.0, x + PLAYHEAD_W / 2.0, bottom + STRIP_PAD / 2.0), PLAYHEAD_COLOR)?;
    }
    Ok(())
}

/// Tiles the film with frames: each tile shows the thumbnail nearest its own time, so a zoomed strip repeats the
/// nearest frame instead of stretching one.
fn draw_frames(dc: &ID2D1DeviceContext, layout: StripLayout, timeline: &Timeline, frames: &[Option<ID2D1Bitmap1>]) -> Result<()> {
    let Some(first) = frames.iter().flatten().next() else { return Ok(()) };
    // SAFETY: a plain size query on a bitmap of this device.
    let size = unsafe { first.GetSize() };
    if size.height <= 0.0 || timeline.duration <= 0.0 {
        return Ok(());
    }
    let tile_w = (size.width / size.height * layout.film_h()).max(1.0);
    let (left, right) = layout.film;
    let mut x = left;
    while x < right {
        let t = timeline.t_of(x + tile_w / 2.0, layout.film);
        let slot = ((t / timeline.duration) * frames.len() as f64).floor() as usize;
        if let Some(Some(bitmap)) = frames.get(slot.min(frames.len() - 1)) {
            let dest = rect(x, layout.film_top, x + tile_w, layout.film_bottom());
            // SAFETY: drawing a bitmap of this device on the open drawing session's context.
            unsafe { dc.DrawBitmap(bitmap, Some(&dest), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None) };
        }
        x += tile_w;
    }
    Ok(())
}

/// How much the waveform is magnified: the loudest sample reaches full scale, within `PEAK_FLOOR`.
fn peak_gain(peaks: &[(f32, f32)]) -> f32 {
    let loudest = peaks.iter().fold(0.0f32, |most, &(min, max)| most.max(min.abs()).max(max.abs()));
    1.0 / loudest.clamp(PEAK_FLOOR, 1.0)
}

/// Draws the waveform: one column per DIP, spanning the loudest and quietest sample of the buckets under it, scaled
/// to the clip's own peak (`peak_gain`).
fn draw_peaks(dc: &ID2D1DeviceContext, layout: StripLayout, timeline: &Timeline, peaks: &[(f32, f32)]) -> Result<()> {
    if peaks.is_empty() || timeline.duration <= 0.0 {
        return Ok(());
    }
    let ink = brush(dc, WAVE_COLOR)?;
    let gain = peak_gain(peaks);
    let (left, right) = layout.film;
    let half = layout.film_h() / 2.0;
    let middle = layout.film_top + half;
    let bucket = |t: f64| ((t / timeline.duration) * peaks.len() as f64).floor().clamp(0.0, (peaks.len() - 1) as f64) as usize;
    let mut x = left;
    while x < right {
        let (a, b) = (bucket(timeline.t_of(x, layout.film)), bucket(timeline.t_of(x + 1.0, layout.film)));
        let (low, high) = peaks[a..=b.max(a)].iter().fold((0.0f32, 0.0f32), |(lo, hi), &(min, max)| (lo.min(min), hi.max(max)));
        let (high, low) = (high * gain, low * gain);
        let (top, bottom) = (middle - high.clamp(0.0, 1.0) * half, middle - low.clamp(-1.0, 0.0) * half);
        // At least a hairline, so silence still shows where the clip runs.
        let bottom = bottom.max(top + 1.0);
        // SAFETY: a plain fill on the open drawing session's context.
        unsafe { dc.FillRectangle(&rect(x, top, x + 1.0, bottom), &ink) };
        x += 1.0;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS30: Frames = Frames { step: 1.0 / 30.0 };

    #[test]
    fn ends_snap_to_frames_and_never_cross() {
        let mut t = Timeline::whole(10.0);
        t.set(End::Start, 1.51, FPS30);
        assert!((t.start - 1.5).abs() < 1e-9, "1.51 s snaps to frame 45");
        t.set(End::End, 0.2, FPS30);
        assert!((t.end - (t.start + FPS30.step)).abs() < 1e-9, "the end stops a frame after the start");
        t.set(End::End, 9.99, FPS30);
        assert_eq!(t.end, 10.0, "the clip's own end counts");
        t.set(End::Start, 20.0, FPS30);
        assert!((t.start - (10.0 - FPS30.step)).abs() < 1e-9);
        assert!(!t.keeps_all(FPS30));
        assert!(Timeline::whole(10.0).keeps_all(FPS30));
    }

    #[test]
    fn ends_set_before_the_frame_rate_arrived_resnap_to_it() {
        // Moved on the default 30 fps grid (frame 31 and frame 250), then the clip turns out to be 25 fps.
        let mut t = Timeline::whole(10.0);
        t.set(End::Start, 31.0 / 30.0, FPS30);
        t.set(End::End, 250.0 / 30.0, FPS30);
        let fps25 = Frames::of(Some(25.0), false);
        t.resnap(fps25);
        assert!((t.start - 1.04).abs() < 1e-9, "1.033 s lands on 25 fps frame 26, got {}", t.start);
        assert!((t.end - 8.32).abs() < 1e-9, "8.333 s lands on 25 fps frame 208, got {}", t.end);
        // A one-frame range stays at least one new frame long.
        let mut tight = Timeline::whole(10.0);
        tight.set(End::Start, 5.0, FPS30);
        tight.set(End::End, 5.0 + FPS30.step, FPS30);
        tight.resnap(fps25);
        assert!(tight.end - tight.start >= fps25.step - 1e-9);
    }

    #[test]
    fn the_waveform_scales_to_its_peak_but_silence_stays_flat() {
        // A voice memo peaking at an eighth of full scale draws at full height.
        assert!((peak_gain(&[(-0.1, 0.125), (-0.05, 0.02)]) - 8.0).abs() < 1e-6);
        // Near-silence is magnified no more than a clip peaking at the floor.
        assert_eq!(peak_gain(&[(-0.001, 0.001)]), 1.0 / PEAK_FLOOR);
        assert_eq!(peak_gain(&[]), 1.0 / PEAK_FLOOR);
        // A clipped track isn't shrunk.
        assert_eq!(peak_gain(&[(-1.0, 1.0)]), 1.0);
    }

    #[test]
    fn audio_steps_by_hundredths_and_unknown_rates_use_thirty() {
        assert_eq!(Frames::of(Some(60.0), true).step, AUDIO_STEP);
        assert_eq!(Frames::of(None, false).step, 1.0 / DEFAULT_FPS);
        assert_eq!(Frames::of(Some(f64::NAN), false).step, 1.0 / DEFAULT_FPS);
        assert_eq!(Frames::of(Some(25.0), false).step, 0.04);
    }

    #[test]
    fn zoom_keeps_the_time_under_the_pointer_and_stops_at_twenty_frames() {
        let mut t = Timeline::whole(100.0);
        t.zoom(4.0, 25.0, FPS30, false);
        let share = (25.0 - t.view_start) / t.view_span;
        assert!((share - 0.25).abs() < 1e-9, "25 s stays a quarter of the way along");
        assert!(t.view_span < 100.0);
        t.zoom(1000.0, 25.0, FPS30, false);
        assert!((t.view_span - 20.0 / 30.0).abs() < 1e-9);
        t.zoom(-1000.0, 25.0, FPS30, false);
        assert_eq!((t.view_start, t.view_span), (0.0, 100.0));
        // Panning a zoomed strip stays inside the clip.
        t.zoom(8.0, 0.0, FPS30, false);
        t.pan(-1000.0);
        assert!((t.view_start + t.view_span - 100.0).abs() < 1e-9);
        t.show(1.0);
        assert_eq!(t.view_start, 1.0);
    }

    #[test]
    fn times_and_places_map_both_ways() {
        let t = Timeline::whole(10.0);
        let film = (20.0, 120.0);
        assert_eq!(t.x_of(5.0, film), 70.0);
        assert_eq!(t.t_of(70.0, film), 5.0);
        assert_eq!(t.t_of(0.0, film), 0.0);
        assert_eq!(t.t_of(500.0, film), 10.0);
    }

    #[test]
    fn handles_take_presses_beside_them_and_the_film_takes_the_rest() {
        let mut t = Timeline::whole(10.0);
        t.set(End::Start, 2.0, FPS30);
        t.set(End::End, 8.0, FPS30);
        let layout = strip_layout(400.0, (300.0, 300.0 + STRIP_H));
        let y = layout.film_top + FILM_H / 2.0;
        let start = t.x_of(2.0, layout.film);
        assert_eq!(layout.hit(&t, start - HANDLE_W / 2.0, y), Some(StripPart::Handle(End::Start)));
        assert_eq!(layout.hit(&t, start + HANDLE_HIT_PAD / 2.0, y), Some(StripPart::Handle(End::Start)));
        let end = t.x_of(8.0, layout.film);
        assert_eq!(layout.hit(&t, end + HANDLE_W / 2.0, y), Some(StripPart::Handle(End::End)));
        assert_eq!(layout.hit(&t, t.x_of(5.0, layout.film), y), Some(StripPart::Film));
        assert_eq!(layout.hit(&t, 200.0, layout.top - 1.0), None);
        assert_eq!(layout.hit(&t, 200.0, layout.bottom), None);
        // Ends a frame apart: the nearer handle wins.
        t.set(End::End, 2.0, FPS30);
        let x = t.x_of(t.end, layout.film) + HANDLE_W / 2.0;
        assert_eq!(layout.hit(&t, x, y), Some(StripPart::Handle(End::End)));
    }

    #[test]
    fn an_audio_strip_takes_the_body_and_its_film_and_handles_grow_with_it() {
        assert_eq!(strip_h(false, 500.0), STRIP_H, "a video's strip keeps its height under the picture");
        assert_eq!(strip_h(true, 500.0), 500.0);
        assert_eq!(strip_h(true, 10.0), STRIP_H, "never shorter than a video's");
        let header = style::HEADER_H;
        let layout = strip_layout(720.0, (header, header + 300.0));
        assert_eq!((layout.film_top, layout.film_bottom()), (header + STRIP_PAD, header + 300.0 - STRIP_PAD));
        assert_eq!(layout.film_h(), 300.0 - 2.0 * STRIP_PAD);
        // A handle takes presses along the film's whole height, and the film anywhere on it.
        let mut t = Timeline::whole(180.0);
        t.set(End::Start, 30.0, Frames::of(None, true));
        let x = t.x_of(30.0, layout.film) - HANDLE_W / 2.0;
        for y in [layout.film_top + 1.0, header + 150.0, layout.film_bottom() - 1.0] {
            assert_eq!(layout.hit(&t, x, y), Some(StripPart::Handle(End::Start)));
            assert_eq!(layout.hit(&t, 400.0, y), Some(StripPart::Film));
        }
        // A strip given less than its height still lays out a whole film.
        assert_eq!(strip_layout(720.0, (100.0, 120.0)).film_h(), FILM_H);
    }

    #[test]
    fn the_row_puts_steps_and_play_left_and_save_and_close_right_as_markup_does() {
        let row = row_layout(500.0);
        let (left, _, right, _) = row.bounds(RowButton::Close).unwrap();
        assert_eq!(right, 500.0 - style::HEADER_INSET);
        assert_eq!(row.hit(left + 1.0, style::HEADER_H / 2.0), Some(RowButton::Close));
        assert!(row.bounds(RowButton::Save).unwrap().2 < left, "Save is left of Close");
        let (back, ..) = row.bounds(RowButton::Back).unwrap();
        assert_eq!(back, style::HEADER_INSET);
        assert!(row.text.0 > row.bounds(RowButton::Forward).unwrap().2);
        assert!(row.text.1 < row.bounds(RowButton::Save).unwrap().0);
        assert_eq!(row.hit(row.text.0 + 1.0, style::HEADER_H / 2.0), None);
        assert_eq!(
            row.tab_order(),
            [RowButton::Back, RowButton::Play, RowButton::Forward, RowButton::Save, RowButton::Close],
            "Tab walks the row left to right"
        );
    }

    #[test]
    fn times_read_with_hundredths() {
        assert_eq!(time_text(5.8), "0:05.80");
        assert_eq!(time_text(62.345), "1:02.35");
        assert_eq!(time_text(3723.0), "1:02:03.00");
        assert_eq!(time_text(-1.0), "0:00.00");
        let mut t = Timeline::whole(10.0);
        t.set(End::Start, 1.5, Frames { step: 0.5 });
        assert_eq!(
            row_texts(&t, 2.0),
            [
                "Trim  ·  Playhead 0:02.00  ·  Keeps 0:08.50 of 0:10.00",
                "Playhead 0:02.00  ·  Keeps 0:08.50 of 0:10.00",
                "Keeps 0:08.50 of 0:10.00"
            ]
        );
        assert_eq!(row_texts(&Timeline::whole(0.0), 0.0), ["Reading the clip"]);
    }
}
