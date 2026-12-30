//! How big a small picture opens for markup (`docs/canvas.md`, section 12). A capture of a few hundred pixels shown at
//! actual size is too small to mark up, so the editing card enlarges it by a whole number (2x, 3x), drawn with square
//! pixels (`Content::set_crisp`), until it reaches about the smallest picture area a screenshot editor opens with.
//! The marks stay in the picture's own pixels, so a save is at its real size whatever the zoom.

use peep_viewer::Size;

/// The picture area an edit should reach, in DIPs: about Greenshot's editor floor (a 650 x 530 window holding its
/// toolbars, `ImageEditorForm.cs`, `GetOptimalWindowSize`) less that chrome.
pub(crate) const MIN_PICTURE: Size = Size { w: 640.0, h: 400.0 };
/// At most this many screen pixels per image pixel, so a tiny capture (an icon) stays a picture rather than a few
/// huge blocks; a person can still zoom further with the wheel.
pub(crate) const MAX_ZOOM: u32 = 4;

/// The whole zoom, in screen pixels per image pixel, that a `pixels` picture opens at for markup at `scale` pixels
/// per DIP with at most `room` DIPs for the picture: the smallest whole number that makes either side reach
/// `MIN_PICTURE`, at most `MAX_ZOOM`, and stepped down until the picture fits `room`. 1 for a picture already big
/// enough, which then opens as it always has.
pub(crate) fn zoom_for(pixels: (u32, u32), scale: f32, room: Size) -> u32 {
    let (w, h) = (pixels.0.max(1) as f32, pixels.1.max(1) as f32);
    let reaching = |target: f32, side: f32| (target * scale / side).ceil().max(1.0);
    let wanted = reaching(MIN_PICTURE.w, w).min(reaching(MIN_PICTURE.h, h));
    let mut zoom = (wanted as u32).clamp(1, MAX_ZOOM);
    while zoom > 1 && (w * zoom as f32 > room.w * scale || h * zoom as f32 > room.h * scale) {
        zoom -= 1;
    }
    zoom
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: Size = Size { w: 1600.0, h: 900.0 };

    #[test]
    fn a_small_capture_opens_at_a_whole_zoom_that_reaches_the_minimum() {
        // A 359 x 211 shot that looked too tiny: 2x at 100%, 3x at 150% (the same size on screen).
        assert_eq!(zoom_for((359, 211), 1.0, ROOM), 2);
        assert_eq!(zoom_for((359, 211), 1.5, ROOM), 3);
        // Big enough already, or wide enough on one side: as before.
        assert_eq!(zoom_for((1601, 1169), 1.0, ROOM), 1);
        assert_eq!(zoom_for((1000, 100), 1.0, ROOM), 1);
        assert_eq!(zoom_for((640, 120), 1.0, ROOM), 1);
        // An icon stops at the cap.
        assert_eq!(zoom_for((32, 32), 1.0, ROOM), MAX_ZOOM);
    }

    #[test]
    fn the_zoom_steps_down_to_fit_the_room() {
        let small_room = Size { w: 600.0, h: 400.0 };
        assert_eq!(zoom_for((359, 211), 1.0, small_room), 1);
        assert_eq!(zoom_for((100, 100), 1.0, small_room), 4);
        assert_eq!(zoom_for((180, 100), 1.0, small_room), 3);
    }
}
