use super::*;
use crate::pdf_place::page_left;

#[test]
fn counter_text_stays_inside_the_pill_with_symmetric_padding() {
    let area = rect(200.0, 100.0, 300.0, 130.0);
    let text = area_inset(area);
    assert_eq!(text.left - area.left, area.right - text.right);
    assert_eq!(text.top - area.top, area.bottom - text.bottom);
    assert!(text.left < text.right && text.top < text.bottom);
}

#[test]
fn password_hresult_mapping_is_typed() {
    for code in [ERROR_INVALID_PASSWORD, ERROR_WRONG_PASSWORD] {
        let error = Error::from_hresult(HRESULT::from_win32(code.0));
        assert!(matches!(open_error(error), crate::PreviewError::PdfProtected));
    }
    assert!(matches!(open_error(Error::empty()), crate::PreviewError::Native(_)));
}

#[test]
fn long_documents_keep_page_ranges_and_counters_in_bounds() {
    for count in [0, 1, 2, 1000, 5000] {
        let l = layout(&vec![1.5; count], 124.0);
        assert!(l.total.is_finite());
        for scroll in [0.0, l.total / 2.0, l.max_scroll(100.0), l.total + 100.0] {
            let visible = l.visible(scroll, 100.0);
            assert!(visible.start <= visible.end && visible.end <= count);
            assert!(l.current(scroll, 100.0) <= count.saturating_sub(1));
        }
    }
}

#[test]
fn rendered_pages_fit_the_budget_even_at_extreme_aspects() {
    for count in [1, 2, 20, 1000] {
        let budget = style::PDF_CACHE_BYTES / count;
        for aspect in [0.000001, 0.01, 1.0, 100.0, 1000000.0] {
            let (w, h) = render_size(MAX_SIDE, aspect, budget).unwrap();
            assert!((1..=MAX_SIDE).contains(&w));
            assert!((1..=MAX_SIDE).contains(&h));
            assert!(bitmap_bytes(w, h) * count <= style::PDF_CACHE_BYTES);
        }
    }
    assert_eq!(render_size(100, 1.5, style::PDF_CACHE_BYTES), Some((100, 150)));
    assert_eq!(render_size(100, 1.0, 3), None);
    assert_eq!(render_size(100, f32::NAN, 1024), None);
    assert_eq!(render_size(MAX_SIDE, 1_000_000.0, BGRA_BYTES_PER_PIXEL), Some((1, 1)));
}

#[test]
fn failed_pages_wait_before_retrying_and_success_clears_the_failure() {
    let now = Instant::now();
    let mut retry = None;
    let mut calls = 0;
    let mut fail = || {
        calls += 1;
        Err::<(), _>(windows::core::Error::empty())
    };
    assert!(render_attempt(&mut retry, now, &mut fail).is_err());
    assert!(render_attempt(&mut retry, now + PAGE_RETRY_DELAY / 2, &mut fail).unwrap().is_none());
    assert!(render_attempt(&mut retry, now + PAGE_RETRY_DELAY, &mut fail).is_err());
    assert_eq!(calls, 2);
    let ready = now + PAGE_RETRY_DELAY * 2;
    assert_eq!(render_attempt(&mut retry, ready, || Ok(42)).unwrap(), Some(42));
    assert_eq!(retry, None);
}

#[test]
fn pages_stack_with_gaps_and_the_column_width() {
    let l = layout(&[1.5, 1.0], 124.0);
    // Pages are 100 wide: 150 and 100 tall, with a 12 gap above, between, and below.
    assert_eq!(l.heights, vec![150.0, 100.0]);
    assert_eq!(l.tops, vec![12.0, 174.0]);
    assert_eq!(l.total, 286.0);
}

#[test]
fn scroll_never_passes_the_document() {
    let l = layout(&[1.5, 1.0], 124.0);
    assert_eq!(l.max_scroll(200.0), 86.0);
    assert_eq!(l.max_scroll(1000.0), 0.0);
}

#[test]
fn visible_pages_are_the_ones_overlapping_the_view() {
    let l = layout(&[1.5, 1.0, 1.0], 124.0);
    assert_eq!(l.visible(0.0, 100.0), 0..1);
    assert_eq!(l.visible(0.0, 170.0), 0..1);
    assert_eq!(l.visible(0.0, 180.0), 0..2);
    assert_eq!(l.visible(170.0, 100.0), 1..2);
    assert_eq!(l.visible(160.0, 100.0), 0..2);
}

#[test]
fn the_counter_follows_the_middle_of_the_view_and_ends_on_the_last_page() {
    let l = layout(&[1.5, 1.0, 1.0], 124.0);
    assert_eq!(l.current(0.0, 100.0), 0);
    assert_eq!(l.current(150.0, 100.0), 1);
    assert_eq!(l.current(l.max_scroll(100.0), 100.0), 2);
    assert_eq!(layout(&[1.0], 124.0).current(0.0, 50.0), 0);
}

#[test]
fn pages_above_the_view_resizing_keep_the_visible_spot_in_place() {
    let before = layout(&[1.5, 1.5, 1.5], 124.0);
    // Page 1 (index 1) is at the top of the view, 30 DIPs in.
    let scroll = before.tops[1] + 30.0;
    // Page 0 turns out to be landscape: 100 wide, 50 tall, so everything below moves up by 100.
    let after = layout(&[0.5, 1.5, 1.5], 124.0);
    let moved = anchored_scroll(&before, &after, scroll);
    assert_eq!(moved, scroll - 100.0);
    assert_eq!(moved - after.tops[1], 30.0);
}

#[test]
fn pages_below_the_view_resizing_leave_the_scroll_alone() {
    let before = layout(&[1.5, 1.5, 1.5], 124.0);
    let after = layout(&[1.5, 1.5, 0.5], 124.0);
    assert_eq!(anchored_scroll(&before, &after, 40.0), 40.0);
}

#[test]
fn a_resized_top_page_keeps_the_distance_into_it_and_the_end_keeps_its_distance() {
    let before = layout(&[1.5, 1.5], 124.0);
    let after = layout(&[1.0, 1.5], 124.0);
    assert_eq!(anchored_scroll(&before, &after, 0.0), 0.0);
    assert_eq!(anchored_scroll(&before, &after, 50.0), 50.0);
    // Scrolled past the last page into the bottom margin.
    let end = before.total - 5.0;
    assert_eq!(anchored_scroll(&before, &after, end), after.total - 5.0);
}

#[test]
fn pdf_zoom_runs_from_half_to_four_times_fit_width() {
    let clamp = |zoom: f32, notches: f32| zoomed(zoom, notches, style::PDF_ZOOM_MIN, style::PDF_ZOOM_MAX);
    assert_eq!(clamp(1.0, -100.0), 0.5);
    assert_eq!(clamp(1.0, 100.0), 4.0);
    assert!(clamp(1.0, 1.0) > 1.0 && clamp(1.0, -1.0) < 1.0);
    assert_eq!(page_width(524.0, 1.0), 500.0);
    assert_eq!(page_width(524.0, 0.5), 250.0);
    assert_eq!(page_width(524.0, 4.0), 2000.0);
}

#[test]
fn pages_are_centered_until_the_column_is_wider_than_the_card() {
    // Fit width: the column is exactly the card, the page sits at the margin.
    assert_eq!(page_left(524.0, 500.0, 0.0), style::PAGE_GAP);
    assert_eq!(max_hscroll(524.0, 500.0), 0.0);
    // Half width: centered in the card.
    assert_eq!(page_left(524.0, 250.0, 0.0), 137.0);
    // Four times fit: 2000 wide plus margins, scrolled sideways by up to the overflow.
    assert_eq!(max_hscroll(524.0, 2000.0), 1500.0);
    assert_eq!(page_left(524.0, 2000.0, 0.0), style::PAGE_GAP);
    assert_eq!(page_left(524.0, 2000.0, 300.0), style::PAGE_GAP - 300.0);
}

#[test]
fn zooming_keeps_the_page_spot_under_the_pointer_sideways() {
    // Pointer at x 262 (the card's middle) while going from fit (500) to 2x (1000).
    let scroll = zoom_hscroll(524.0, 500.0, 0.0, 1000.0, 262.0);
    let spot = |page_w: f32, hscroll: f32| (262.0 - page_left(524.0, page_w, hscroll)) / page_w;
    assert!((spot(500.0, 0.0) - spot(1000.0, scroll)).abs() < 1e-4);
    // Zooming back out returns to the centered column.
    assert_eq!(zoom_hscroll(524.0, 1000.0, scroll, 500.0, 262.0), 0.0);
    // The pointer at the left edge of the card keeps the page's left edge there: no sideways scroll.
    assert_eq!(zoom_hscroll(524.0, 500.0, 0.0, 1000.0, style::PAGE_GAP), 0.0);
    // The scroll never leaves its range, even for a pointer far outside the pages.
    assert_eq!(zoom_hscroll(524.0, 500.0, 0.0, 1000.0, 5000.0), max_hscroll(524.0, 1000.0));
}

#[test]
fn zooming_keeps_the_page_spot_under_the_pointer_vertically() {
    let before = layout(&[1.5, 1.5, 1.5], 124.0);
    let after = layout(&[1.5, 1.5, 1.5], 224.0);
    // A spot a quarter of the way down page 1, 40 DIPs below the top of the card.
    let y = before.tops[1] + before.heights[1] / 4.0;
    let scroll = y - 40.0;
    let moved = zoom_scroll(&before, &after, scroll, 40.0);
    assert!((moved + 40.0 - (after.tops[1] + after.heights[1] / 4.0)).abs() < 1e-3);
    // A spot in the margin below page 0 keeps its distance from the page.
    let y = before.tops[0] + before.heights[0] + 5.0;
    let moved = zoom_scroll(&before, &after, y - 10.0, 10.0);
    assert!((moved + 10.0 - (after.tops[0] + after.heights[0] + 5.0)).abs() < 1e-3);
    // Above the first page and past the last page.
    assert_eq!(zoom_scroll(&before, &after, 0.0, 3.0), 0.0);
    let end = before.total + 20.0;
    assert!((zoom_scroll(&before, &after, end - 10.0, 10.0) + 10.0 - (after.total + 20.0)).abs() < 1e-3);
    // No zoom change is no scroll change.
    assert!((zoom_scroll(&before, &before, 123.0, 40.0) - 123.0).abs() < 1e-3);
}

#[test]
fn the_card_fits_the_first_page_to_the_room_height() {
    let s = fit_size(1.5, Size { w: 1000.0, h: 774.0 });
    // 750 tall page area at aspect 1.5 is 500 wide, plus the margins.
    assert_eq!((s.w, s.h), (524.0, 774.0));
    let s = fit_size(0.5, Size { w: 300.0, h: 774.0 });
    assert_eq!(s.w, 300.0);
}

/// Verify E2: every layout call allocates and fills each page's top and height. Times one `layout` and the
/// `visible` and `current` scans a frame makes, on long documents.
/// `cargo test -p peep-viewer --release health_bench_pdf_layout -- --ignored --nocapture`
#[test]
#[ignore = "timing probe; run with --release --nocapture"]
fn health_bench_pdf_layout() {
    const ROUNDS: u32 = 1000;
    for pages in [100, 1000, 10_000] {
        let aspects = vec![1.294; pages];
        let started = std::time::Instant::now();
        let mut sink = 0.0;
        for round in 0..ROUNDS {
            let l = layout(&aspects, 800.0 + round as f32 % 3.0);
            let scroll = l.total * 0.9;
            sink += l.visible(scroll, 900.0).end as f32 + l.current(scroll, 900.0) as f32;
        }
        let per_call_us = started.elapsed().as_secs_f64() * 1e6 / f64::from(ROUNDS);
        println!("verify-e2 pages={pages} layout_visible_current_us={per_call_us:.1}");
        assert!(sink > 0.0);
    }
}

#[test]
fn a_page_point_round_trips_through_its_placement_at_any_zoom_scroll_and_pan() {
    use crate::pdf_place::{page_left, page_width};
    use crate::pdf_sizes::{Aspects, Measured};
    // Five Letter pages (612 x 792 points), all measured.
    let mut aspects = Aspects::new(1, 5, 792.0 / 612.0, 612.0);
    for index in 1..5 {
        aspects.apply(Measured { generation: 1, index, aspect: 792.0 / 612.0, width: 612.0 });
    }
    let view = Size { w: 500.0, h: 400.0 };
    for zoom in [1.0, 2.0, 0.5] {
        let page_w = page_width(view.w, zoom);
        let lay = layout(&aspects, page_w + 2.0 * style::PAGE_GAP);
        // Scrolled to page 3 (index 2), and panned sideways when the column is wider than the card.
        let scroll = lay.tops[2] + 10.0;
        let hscroll = 30.0;
        let left = page_left(view.w, page_w, hscroll);
        let placements = page_placements(&aspects, &lay, page_w, left, scroll, view.h);
        let third = placements.iter().find(|p| p.part == 2).expect("page 3 is in view");
        assert_eq!(third.pixels, (612, 792));
        for (x, y) in [(0.0, 0.0), (306.0, 396.0), (612.0, 792.0), (100.5, 20.25)] {
            let (vx, vy) = third.to_view(x, y);
            let (px, py) = third.to_image(vx, vy);
            assert!((px - x).abs() < 1e-3 && (py - y).abs() < 1e-2, "zoom {zoom}: ({x}, {y}) came back ({px}, {py})");
        }
        // The page's top-left corner is where the column puts it.
        assert_eq!(third.to_view(0.0, 0.0), (left, lay.tops[2] - scroll));
        // A page in view has its neighbors too, and no page far from the view does.
        assert!(placements.iter().any(|p| p.part == 1));
        assert!(placements.iter().all(|p| p.part != 4 || zoom < 1.0));
    }
    // A page not measured yet has no placement.
    let fresh = Aspects::new(1, 3, 1.5, 400.0);
    let lay = layout(&fresh, 500.0);
    let placements = page_placements(&fresh, &lay, 500.0 - 2.0 * style::PAGE_GAP, style::PAGE_GAP, 0.0, 2000.0);
    assert_eq!(placements.iter().map(|p| p.part).collect::<Vec<_>>(), [0]);
}

#[test]
fn page_steps_snap_to_the_next_and_previous_page_top() {
    // Three pages of 100 DIPs (aspect 1.0 at page width 100 + 2 gaps), a 150 DIP view.
    let l = layout(&[1.0, 1.0, 1.0], 100.0 + 2.0 * style::PAGE_GAP);
    let tops: Vec<f32> = (0..3).map(|i| l.page_top(i)).collect();
    assert_eq!(tops[0], 0.0, "the first page shows its gap");
    let view = 150.0;
    // Forward from the top and from mid-page goes to the next page's top.
    assert_eq!(l.page_step(0.0, true, view), tops[1]);
    assert_eq!(l.page_step(tops[1] - 40.0, true, view), tops[1]);
    assert_eq!(l.page_step(tops[1] + 10.0, true, view), l.max_scroll(view).min(tops[2]));
    // On a page top, a step moves a whole page; a tolerance of one DIP counts as "on".
    assert_eq!(l.page_step(tops[1] - 0.5, true, view), l.max_scroll(view).min(tops[2]));
    // The end stays at the end, never past max_scroll.
    assert_eq!(l.page_step(l.max_scroll(view), true, view), l.max_scroll(view));
    // Backward from mid-page goes to that page's own top, then the previous page's.
    assert_eq!(l.page_step(tops[2] + 30.0, false, view), tops[2]);
    assert_eq!(l.page_step(tops[2], false, view), tops[1]);
    assert_eq!(l.page_step(tops[1], false, view), 0.0);
    assert_eq!(l.page_step(0.0, false, view), 0.0);
}
