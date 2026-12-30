use super::*;
use crate::view::{Area, UndoButton};

#[test]
fn settled_encodes_wait_for_events_and_tooltips_get_one_deadline() {
    assert_eq!(rest_wait(true, false, false, LIFETIME, None), Wait::Message);
    assert_eq!(rest_wait(true, true, false, LIFETIME, None), Wait::Message);
    // Windows' default hover time.
    let delay = Duration::from_millis(400);
    assert_eq!(
        rest_wait(true, true, false, LIFETIME, Some(delay)),
        Wait::Until(delay)
    );
    assert_eq!(
        rest_wait(false, false, false, LIFETIME, None),
        Wait::Until(LIFETIME)
    );
    assert_eq!(rest_wait(false, false, true, LIFETIME, None), Wait::Message);
}
#[test]
fn mouse_coordinates_decode_signed_words() {
    for (x, y) in [(-1i16, -20i16), (100, -30), (-200, 40)] {
        let packed = u32::from(x as u16) | (u32::from(y as u16) << MOUSE_COORDINATE_BITS);
        assert_eq!(
            client_point(LPARAM(packed as isize)),
            (i32::from(x), i32::from(y))
        );
    }
}
#[test]
fn corner_placement_clamps_large_gaps_on_negative_monitors() {
    assert_eq!(corner_axis(-3840, -1920, 308, 9), -2237);
    assert_eq!(corner_axis(-3840, -1920, 308, i32::MAX), -3840);
    assert_eq!(corner_axis(0, 200, 308, 9), 0);
}

#[test]
fn only_actionable_targets_get_press_feedback() {
    assert!(!press_is_actionable(Hit::Body, true));
    assert!(press_is_actionable(Hit::Body, false));
    assert!(press_is_actionable(Hit::Undo, false));
    assert!(press_is_actionable(Hit::Row(2), true));
    let middle = UndoButton::Ready.opacity(0.5);
    assert!(middle > UndoButton::Ready.opacity(0.0));
    assert!(middle < UndoButton::Ready.opacity(1.0));
}

#[test]
fn click_requires_matching_press_and_release_targets() {
    let targets = Targets {
        body: Area {
            x: 0,
            y: 0,
            w: 100,
            h: 50,
        },
        buttons: vec![(
            Area {
                x: 60,
                y: 10,
                w: 30,
                h: 30,
            },
            Hit::Undo,
        )],
    };
    let body = targets.hit((10, 10));
    let undo = targets.hit((70, 20));
    assert_eq!(released_target(body, undo), None);
    assert_eq!(released_target(undo, body), None);
    assert_eq!(released_target(undo, targets.hit((-1, 20))), None);
    assert_eq!(released_target(undo, undo), Some(Hit::Undo));
    // A press on Cancel must never become an Undo when the worker completes before release.
    assert_eq!(released_target(Some(Hit::Cancel), Some(Hit::Undo)), None);
    // Two rows' buttons are different targets.
    assert_eq!(released_target(Some(Hit::Row(0)), Some(Hit::Row(1))), None);
    assert_eq!(released_target(body, body), Some(Hit::Body));
    PRESS.set(undo);
    unsafe {
        proc(HWND::default(), WM_CAPTURECHANGED, WPARAM(0), LPARAM(0));
    }
    assert_eq!(released_target(PRESS.take(), undo), None);
}
