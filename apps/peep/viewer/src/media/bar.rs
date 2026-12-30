//! The media player's play bar (`apps/peep/docs/viewers.md`, Media): a panel floating over the bottom of the
//! picture with Play, Mute, the elapsed time, the seek track and its thumb, and the length. Layout and hit testing
//! are pure and tested here; `draw` only fills shapes and draws text.

use crate::{Size, draw_text, gfx::brush, rect, style};
use windows::{
    Win32::Graphics::{
        Direct2D::{D2D1_ROUNDED_RECT, ID2D1DeviceContext},
        DirectWrite::IDWriteTextFormat,
    },
    core::Result,
};

/// Segoe Fluent Icons glyphs for the play bar.
const GLYPH_PLAY: &str = "\u{E768}";
const GLYPH_PAUSE: &str = "\u{E769}";
const GLYPH_VOLUME: &str = "\u{E767}";
const GLYPH_MUTED: &str = "\u{E74F}";

/// What a press on the content lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Body,
    Play,
    Mute,
    Seek,
}

/// Where the parts of the play bar go, in DIPs relative to the content. The bar is a panel floating over the
/// picture's bottom, inset and at most `MEDIA_PANEL_MAX_W` wide (`apps/peep/docs/viewers.md`, Media).
#[derive(Debug, PartialEq)]
pub(crate) struct Bar {
    /// The panel's edges.
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    /// The play button's left and right edges; its hit cell is the panel's height square.
    pub play: (f32, f32),
    /// The mute button, left and right edges.
    pub mute: (f32, f32),
    pub elapsed: (f32, f32),
    pub total: (f32, f32),
    pub track: (f32, f32),
}

impl Bar {
    fn contains(&self, x: f32, y: f32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }

    /// The track's vertical middle.
    fn middle(&self) -> f32 {
        (self.top + self.bottom) / 2.0
    }
}

pub(crate) fn bar_layout(size: Size, hours: bool) -> Bar {
    let time_w = if hours { style::MEDIA_HOUR_TIME_W } else { style::MEDIA_TIME_W };
    let inset = style::MEDIA_PANEL_INSET;
    let width = (size.w - 2.0 * inset).clamp(0.0, style::MEDIA_PANEL_MAX_W);
    let left = (size.w - width) / 2.0;
    let right = left + width;
    let bottom = size.h - inset;
    let play = (left, left + style::MEDIA_BAR_H);
    let mute = (play.1, play.1 + style::MEDIA_BAR_H);
    let elapsed = (mute.1, mute.1 + time_w);
    let total = (right - style::MEDIA_MARGIN - time_w, right - style::MEDIA_MARGIN);
    Bar {
        left,
        top: bottom - style::MEDIA_BAR_H,
        right,
        bottom,
        play,
        mute,
        elapsed,
        total,
        track: (elapsed.1 + style::MEDIA_TRACK_GAP, total.0 - style::MEDIA_TRACK_GAP),
    }
}

/// The share of the track a click at `x` lands on, 0 to 1.
pub(crate) fn seek_fraction(x: f32, track: (f32, f32)) -> f64 {
    let width = (track.1 - track.0).max(1.0);
    f64::from(((x - track.0) / width).clamp(0.0, 1.0))
}

pub(super) fn target_at(x: f32, y: f32, size: Size, audio: bool, bar_visible: bool, hours: bool) -> Option<Target> {
    if x < 0.0 || y < 0.0 || x >= size.w || y >= size.h {
        return None;
    }
    let bar = bar_layout(size, hours);
    if bar_visible && bar.contains(x, y) {
        if x < bar.play.1 {
            Some(Target::Play)
        } else if x < bar.mute.1 {
            Some(Target::Mute)
        } else if x >= bar.track.0 - style::MEDIA_TRACK_HIT_PAD && x <= bar.track.1 + style::MEDIA_TRACK_HIT_PAD {
            Some(Target::Seek)
        } else {
            None
        }
    } else if !audio {
        Some(Target::Body)
    } else {
        None
    }
}

/// The tooltip words of the bar's glyph buttons: what a click does now, with the key that does the same (Peep's K and
/// M, `apps/peep/docs/design.md`, Keys in the preview) only with `keys`, a card that takes the keyboard. The seek
/// track and the body have none.
pub(super) fn tip_words(target: Target, playing: bool, muted: bool, keys: bool) -> Option<&'static str> {
    let words = match (target, keys) {
        (Target::Play, true) if playing => "Pause (K)",
        (Target::Play, true) => "Play (K)",
        (Target::Play, false) if playing => "Pause",
        (Target::Play, false) => "Play",
        (Target::Mute, true) if muted => "Unmute (M)",
        (Target::Mute, true) => "Mute (M)",
        (Target::Mute, false) if muted => "Unmute",
        (Target::Mute, false) => "Mute",
        (Target::Seek | Target::Body, _) => return None,
    };
    Some(words)
}

/// A glyph button's rectangle (left, top, right, bottom) on the bar laid out for `size`: the cell the tooltip
/// points at.
pub(super) fn button_rect(target: Target, size: Size, hours: bool) -> Option<[f32; 4]> {
    let bar = bar_layout(size, hours);
    let (left, right) = match target {
        Target::Play => bar.play,
        Target::Mute => bar.mute,
        Target::Seek | Target::Body => return None,
    };
    Some([left, bar.top, right, bar.bottom])
}

/// What the bar shows now.
pub(super) struct Shown {
    pub duration: f64,
    /// Where playback is (the length once it has ended).
    pub elapsed: f64,
    pub playing: bool,
    pub muted: bool,
    /// The control under the pointer, and whether the pointer is pressed on it.
    pub over: Option<Target>,
    pub pressed: bool,
}

/// Draws the bar on a content `size` DIPs at `scale` pixels per DIP: the panel, Play and Mute, the times, and the
/// seek track with its thumb. `formats` are the glyphs' and the times'.
pub(super) fn draw(
    dc: &ID2D1DeviceContext,
    size: Size,
    scale: f32,
    (icons, small): (&IDWriteTextFormat, &IDWriteTextFormat),
    shown: &Shown,
) -> Result<()> {
    let bar = bar_layout(size, shown.duration >= super::SECONDS_PER_HOUR as f64);
    let rounded = |r, radius: f32, color| -> Result<()> {
        let shape = D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius };
        // SAFETY: a plain fill on the open drawing session's context.
        unsafe { dc.FillRoundedRectangle(&shape, &brush(dc, color)?) };
        Ok(())
    };
    let panel_radius = sill::shape::WINDOW_RADIUS;
    rounded(rect(bar.left, bar.top, bar.right, bar.bottom), panel_radius, style::MEDIA_PANEL)?;
    // The rim's 1 px stroke sits inside the panel's edge.
    let hairline = 1.0 / scale.max(f32::EPSILON);
    let half = hairline / 2.0;
    let rim = D2D1_ROUNDED_RECT {
        rect: rect(bar.left + half, bar.top + half, bar.right - half, bar.bottom - half),
        radiusX: panel_radius - half,
        radiusY: panel_radius - half,
    };
    // SAFETY: a plain stroke on the open drawing session's context.
    unsafe { dc.DrawRoundedRectangle(&rim, &brush(dc, style::MEDIA_PANEL_RIM)?, hairline, None) };
    let buttons = [
        (Target::Play, bar.play, if shown.playing { GLYPH_PAUSE } else { GLYPH_PLAY }),
        (Target::Mute, bar.mute, if shown.muted { GLYPH_MUTED } else { GLYPH_VOLUME }),
    ];
    for (target, (left, right), glyph) in buttons {
        if shown.over == Some(target) {
            let shade = if shown.pressed { style::MEDIA_BUTTON_PRESSED } else { style::MEDIA_BUTTON_HOVER };
            let inset = style::MEDIA_BUTTON_INSET;
            let tile = rect(left + inset, bar.top + inset, right - inset, bar.bottom - inset);
            rounded(tile, sill::shape::CONTROL_RADIUS, shade)?;
        }
        draw_text(dc, glyph, icons, rect(left, bar.top, right, bar.bottom), style::TEXT)?;
    }
    let times = |(left, right): (f32, f32)| rect(left, bar.top, right, bar.bottom);
    draw_text(dc, &super::format_time(shown.elapsed), small, times(bar.elapsed), style::TEXT)?;
    draw_text(dc, &super::format_time(shown.duration), small, times(bar.total), style::TEXT_DIM)?;
    let (x0, x1) = bar.track;
    let (cy, half) = (bar.middle(), style::MEDIA_TRACK_H / 2.0);
    let on_track = shown.over == Some(Target::Seek);
    let track = if shown.pressed && on_track { style::TRACK_PRESSED } else { style::TRACK };
    rounded(rect(x0, cy - half, x1, cy + half), half, track)?;
    if shown.duration > 0.0 {
        let done = (shown.elapsed / shown.duration).clamp(0.0, 1.0) as f32;
        let at = x0 + (x1 - x0) * done;
        if done > 0.0 {
            rounded(rect(x0, cy - half, at, cy + half), half, style::accent())?;
        }
        let dot = match (on_track, shown.pressed) {
            (true, true) => style::MEDIA_THUMB_DOT_PRESSED_D,
            (true, false) => style::MEDIA_THUMB_DOT_HOVER_D,
            _ => style::MEDIA_THUMB_DOT_D,
        };
        let disc = |d: f32| rect(at - d / 2.0, cy - d / 2.0, at + d / 2.0, cy + d / 2.0);
        rounded(disc(style::MEDIA_THUMB_D), style::MEDIA_THUMB_D / 2.0, style::MEDIA_THUMB)?;
        rounded(disc(dot), dot / 2.0, style::accent())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pointer::Press;

    #[test]
    fn video_body_and_controls_are_distinct_release_targets() {
        let size = Size { w: 440.0, h: 180.0 };
        let bar = bar_layout(size, false);
        assert_eq!(target_at(20.0, 40.0, size, false, true, false), Some(Target::Body));
        assert_eq!(target_at(20.0, 40.0, size, true, true, false), None);
        assert_eq!(target_at(bar.left + 20.0, bar.top + 10.0, size, false, true, false), Some(Target::Play));
        // Under the floating panel, the picture still takes the click; inside it, a gap between controls doesn't.
        assert_eq!(target_at(bar.left + 20.0, bar.bottom + 4.0, size, false, true, false), Some(Target::Body));
        assert_eq!(target_at(bar.left - 4.0, bar.top + 10.0, size, false, true, false), Some(Target::Body));
        assert_eq!(target_at(bar.total.1 + 2.0, bar.top + 10.0, size, false, true, false), None);
        // With the bar hidden (a playing video, pointer away), the whole picture is the body.
        assert_eq!(target_at(bar.left + 20.0, bar.top + 10.0, size, false, false, false), Some(Target::Body));
        assert_eq!(target_at(bar.mute.0 + 1.0, bar.top + 10.0, size, false, true, false), Some(Target::Mute));
        assert_eq!(target_at(bar.mute.1 - 1.0, bar.top + 10.0, size, true, true, false), Some(Target::Mute));
        assert_eq!(target_at(bar.track.0, bar.top + 10.0, size, false, true, false), Some(Target::Seek));
        assert_eq!(target_at(440.0, 40.0, size, false, true, false), None);
        let mut press = Press::default();
        press.down(Some(Target::Body));
        assert_eq!(press.up(Some(Target::Play)), None);
    }

    #[test]
    fn clicks_on_the_track_map_to_a_share_of_it() {
        let bar = bar_layout(Size { w: 440.0, h: 180.0 }, false);
        assert_eq!(bar.top, 180.0 - style::MEDIA_PANEL_INSET - style::MEDIA_BAR_H);
        assert_eq!(seek_fraction(bar.track.0, bar.track), 0.0);
        assert_eq!(seek_fraction(bar.track.1, bar.track), 1.0);
        assert_eq!(seek_fraction((bar.track.0 + bar.track.1) / 2.0, bar.track), 0.5);
        assert_eq!(seek_fraction(bar.track.0 - 3.0, bar.track), 0.0);
    }

    #[test]
    fn the_glyph_buttons_say_what_a_click_does_and_their_key_only_where_keys_work() {
        assert_eq!(tip_words(Target::Play, false, false, true), Some("Play (K)"));
        assert_eq!(tip_words(Target::Play, true, false, true), Some("Pause (K)"));
        assert_eq!(tip_words(Target::Mute, false, false, true), Some("Mute (M)"));
        assert_eq!(tip_words(Target::Mute, false, true, true), Some("Unmute (M)"));
        assert_eq!(tip_words(Target::Play, true, false, false), Some("Pause"));
        assert_eq!(tip_words(Target::Mute, false, true, false), Some("Unmute"));
        assert_eq!(tip_words(Target::Seek, false, false, true), None);
        let size = Size { w: 640.0, h: 360.0 };
        let bar = bar_layout(size, false);
        assert_eq!(button_rect(Target::Mute, size, false), Some([bar.mute.0, bar.top, bar.mute.1, bar.bottom]));
        assert_eq!(button_rect(Target::Body, size, false), None);
    }

    #[test]
    fn the_mute_button_sits_between_play_and_the_elapsed_time() {
        let bar = bar_layout(Size { w: 440.0, h: 180.0 }, false);
        assert_eq!(bar.mute, (bar.play.1, bar.play.1 + style::MEDIA_BAR_H));
        assert_eq!(bar.elapsed.0, bar.mute.1);
        assert!(bar.track.0 > bar.elapsed.1 && bar.track.1 < bar.total.0);
    }

    #[test]
    fn the_bar_floats_inset_over_the_picture_and_stops_growing_at_its_widest() {
        let inset = style::MEDIA_PANEL_INSET;
        let small = bar_layout(Size { w: 480.0, h: 270.0 }, false);
        assert_eq!((small.left, small.right, small.bottom), (inset, 480.0 - inset, 270.0 - inset));
        assert_eq!(small.bottom - small.top, style::MEDIA_BAR_H);
        assert_eq!(small.play, (inset, inset + style::MEDIA_BAR_H));
        // A wide card centers a panel no wider than WinUI's transport controls.
        let wide = bar_layout(Size { w: 1600.0, h: 900.0 }, false);
        assert_eq!(wide.right - wide.left, style::MEDIA_PANEL_MAX_W);
        assert_eq!(wide.left, (1600.0 - style::MEDIA_PANEL_MAX_W) / 2.0);
        assert_eq!(wide.total.1, wide.right - style::MEDIA_MARGIN);
        // The thumb at either end of the track clears the times beside it.
        for bar in [&small, &wide, &bar_layout(Size { w: 360.0, h: 220.0 }, true)] {
            assert!(bar.track.0 - style::MEDIA_THUMB_D / 2.0 > bar.elapsed.1);
            assert!(bar.track.1 + style::MEDIA_THUMB_D / 2.0 < bar.total.0);
            assert!(bar.track.1 > bar.track.0, "the narrowest card keeps a track: {bar:?}");
        }
    }
}
