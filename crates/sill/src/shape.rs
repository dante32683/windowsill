//! Corner radii in DIPs, Windows 11's own scale (Microsoft, "Geometry in Windows 11"). Do the math in DIPs and
//! scale to pixels afterward. Every keyboard focus ring comes from `focus_ring`, which gives it the control's
//! radius plus its gap (not `nested_radius`).

/// Windows, panels, and cards; matches `DWMWCP_ROUND`.
pub const WINDOW_RADIUS: f32 = 8.0;
/// Buttons, rows, fields, tooltips, and scrollbars; matches `DWMWCP_ROUNDSMALL`.
pub const CONTROL_RADIUS: f32 = 4.0;
/// Every keyboard focus ring's width in DIPs: Windows' focus visual, whose outer ring is `FocusVisualPrimaryThickness`
/// 2 (Microsoft Learn, "Reveal Focus" and the XAML focus visuals). One width everywhere (title-row buttons, the
/// editor's tools, the index sheet's tiles), so the ring reads the same wherever the keyboard is.
pub const FOCUS_RING_W: f32 = 2.0;
/// The clear space between a control and its focus ring, in DIPs: where WinUI's focus visual draws its 1 px
/// secondary border (Microsoft Learn, "Guidelines for visual feedback", High Visibility Focus Visuals).
pub const FOCUS_RING_GAP: f32 = 1.0;

/// Which side of a control's edge its focus ring sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RingPlace {
    /// Around the control: buttons, toolbar buttons, and tiles (WinUI's `FocusVisualMargin` -3 on `Button`,
    /// `AppBarButton`, and `GridViewItem`). It reads on an accent fill too.
    Outside,
    /// Inside a row that touches the rows above and below it, where an outside ring would run into them (WinUI's
    /// `ListViewItem`, `FocusVisualMargin` 1).
    Inside,
}

/// A focus ring's stroke: the rectangle its center line follows, its corner radius, and its width, in DIPs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ring {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub radius: f32,
    pub width: f32,
}

/// `[left, top, right, bottom]` (DIPs) with each edge on the nearest whole device pixel at `scale` pixels per DIP.
/// A control that takes a focus ring fills this rect and hands it to `focus_ring`, so the fill's edges are crisp
/// and the gap between fill and ring is the same whole number of pixels on all four sides; a fill at a half pixel
/// blends its edge pixel and leaves the gap uneven (UX review round 2 of `focus-ring`, 2026-11-26).
pub fn snap_rect(control: [f32; 4], scale: f32) -> [f32; 4] {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    control.map(|dips| (dips * scale).round() / scale)
}

/// The clear space between a row and a ring inside it, in DIPs: none. File info's Path row is 20 DIPs with 12 DIP
/// text centered in it, so the descenders of g, p, and y reach about 17.4 DIPs down (Segoe UI's ascent 2210 and
/// descent 514 of 2048 units); a 1 DIP gap would put the ring's inner edge at 17 and let them touch it.
pub const FOCUS_RING_GAP_INSIDE: f32 = 0.0;

/// The focus ring of a control at `[left, top, right, bottom]` (DIPs) with corner `radius`, at `scale` device pixels
/// per DIP: `FOCUS_RING_W` wide, `FOCUS_RING_GAP` outside the control's edge (`FOCUS_RING_GAP_INSIDE` inside it).
/// The gap is a whole number of device pixels from the control's own snapped edges, and the width is whole pixels
/// rounded down (2 px at 125%), so all four sides keep the same clean gap and are equally crisp at any scale.
pub fn focus_ring(control: [f32; 4], radius: f32, place: RingPlace, scale: f32) -> Ring {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let width = (FOCUS_RING_W * scale).floor().max(1.0) / scale;
    let half = width / 2.0;
    let [left, top, right, bottom] = snap_rect(control, scale);
    // `near` is the ring's edge nearest the control, measured outward from the control's edge (negative: inward);
    // `away` is the direction the stroke grows from there (+1 outward, -1 inward).
    // The gap is a whole number of pixels measured from the control's own snapped edges, so it is the same on all
    // four sides wherever the control falls (a 1 DIP gap stays at least 1 px).
    let gap_px = |dips: f32| {
        if dips > 0.0 {
            (dips * scale).round().max(1.0) / scale
        } else {
            0.0
        }
    };
    let (near, away, ring_radius) = match place {
        RingPlace::Outside => (gap_px(FOCUS_RING_GAP), 1.0, radius + FOCUS_RING_GAP + half),
        RingPlace::Inside => (
            -gap_px(FOCUS_RING_GAP_INSIDE),
            -1.0,
            (radius - FOCUS_RING_GAP_INSIDE - half).max(0.0),
        ),
    };
    let center = away * half;
    Ring {
        left: left - near - center,
        top: top - near - center,
        right: right + near + center,
        bottom: bottom + near + center,
        radius: ring_radius,
        width,
    }
}

/// The radius of a shape inset `inset` DIPs inside a shape of radius `outer`: `outer - inset`, never below
/// `CONTROL_RADIUS`.
pub fn nested_radius(outer: f32, inset: f32) -> f32 {
    (outer - inset).max(CONTROL_RADIUS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_radius_stops_at_control_radius() {
        assert_eq!(nested_radius(8.0, 0.0), 8.0);
        assert_eq!(nested_radius(8.0, 2.0), 6.0);
        // Glimpse's card thumbnail has a 4 DIP padding inside its 8 DIP card.
        assert_eq!(nested_radius(8.0, 4.0), 4.0);
        // Stash and Scout rows sit at an 8 DIP inset.
        assert_eq!(nested_radius(8.0, 8.0), 4.0);
        assert_eq!(nested_radius(8.0, 10.0), 4.0);
    }

    #[test]
    fn focus_ring_outside_and_inside_at_100_percent() {
        let button = [10.0, 6.0, 34.0, 30.0];
        let out = focus_ring(button, CONTROL_RADIUS, RingPlace::Outside, 1.0);
        assert_eq!(
            out,
            Ring {
                left: 8.0,
                top: 4.0,
                right: 36.0,
                bottom: 32.0,
                radius: 6.0,
                width: 2.0
            }
        );
        let inside = focus_ring(button, CONTROL_RADIUS, RingPlace::Inside, 1.0);
        assert_eq!(
            inside,
            Ring {
                left: 11.0,
                top: 7.0,
                right: 33.0,
                bottom: 29.0,
                radius: 3.0,
                width: 2.0
            }
        );
    }

    #[test]
    fn a_snapped_fill_and_its_ring_leave_the_same_whole_pixel_gap_at_125_percent() {
        // The index sheet's tile at 125%: inset 2 DIP (2.5 px) from its cell, so its raw edges sit on half pixels.
        let scale = 1.25;
        let fill = snap_rect([2.0, 10.0, 242.0, 130.0], scale);
        let px = |dips: f32| dips * scale;
        for edge in fill {
            assert!(
                (px(edge) - px(edge).round()).abs() < 1e-3,
                "fill edge {edge} off the grid"
            );
        }
        let ring = focus_ring(fill, CONTROL_RADIUS, RingPlace::Outside, scale);
        let half = ring.width / 2.0;
        let gaps = [
            px(fill[0] - (ring.left + half)),
            px(fill[1] - (ring.top + half)),
            px((ring.right - half) - fill[2]),
            px((ring.bottom - half) - fill[3]),
        ];
        for gap in gaps {
            assert!((gap - gaps[0]).abs() < 1e-3, "gaps differ: {gaps:?}");
            assert!(
                (gap - gap.round()).abs() < 1e-3 && gap >= 1.0 - 1e-3,
                "gap {gap} px"
            );
        }
    }

    #[test]
    fn focus_ring_keeps_its_gap_on_whole_pixels_at_every_scale() {
        // A control on fractional DIPs, as a centered button often is.
        let control = [10.3, 6.1, 34.3, 30.1];
        for scale in [1.0, 1.25, 1.5, 1.75] {
            let px = 1.0 / scale;
            let whole = |dips: f32| ((dips * scale) - (dips * scale).round()).abs() < 1e-3;
            for (place, gap, away) in [
                (RingPlace::Outside, FOCUS_RING_GAP, 1.0),
                (RingPlace::Inside, FOCUS_RING_GAP_INSIDE, -1.0),
            ] {
                let ring = focus_ring(control, CONTROL_RADIUS, place, scale);
                assert!(whole(ring.width), "{scale}: width {}", ring.width);
                assert!(
                    ring.width <= FOCUS_RING_W + 1e-4,
                    "{scale}: width {} eats the gap",
                    ring.width
                );
                let half = ring.width / 2.0;
                // Each side's edge nearest the control, and its clear space from the control's edge.
                let near = [
                    ring.left + away * half,
                    ring.top + away * half,
                    ring.right - away * half,
                    ring.bottom - away * half,
                ];
                let clear = [
                    away * (control[0] - near[0]),
                    away * (control[1] - near[1]),
                    away * (near[2] - control[2]),
                    away * (near[3] - control[3]),
                ];
                for (edge, space) in near.into_iter().zip(clear) {
                    assert!(whole(edge), "{scale} {place:?}: edge {edge}");
                    assert!(
                        (space - gap).abs() <= px + 1e-3,
                        "{scale} {place:?}: gap {space}, want {gap}"
                    );
                }
                // Against the control's snapped edges, every side's gap is the same whole number of pixels.
                let snap = |dips: f32| (dips * scale).round() / scale;
                let snapped_clear = [
                    away * (snap(control[0]) - near[0]),
                    away * (snap(control[1]) - near[1]),
                    away * (near[2] - snap(control[2])),
                    away * (near[3] - snap(control[3])),
                ];
                for space in snapped_clear {
                    assert!(
                        (space - snapped_clear[0]).abs() < 1e-3,
                        "{scale} {place:?}: sides differ {snapped_clear:?}"
                    );
                    assert!(
                        whole(space) && space >= gap - px / 2.0 - 1e-3,
                        "{scale} {place:?}: gap {space}"
                    );
                }
            }
        }
    }
}
