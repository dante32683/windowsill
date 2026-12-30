use super::*;

fn entry(page: u32) -> Entry {
    Entry { title: String::new(), depth: 0, page }
}

/// Contents with `entries` read, pinned or not, as a PDF with an outline has once its read answered.
fn read(pinned: bool, entries: Vec<Entry>) -> Contents {
    let mut contents = Contents::start(Path::new(r"C:\a.pdf"), 10, None, false);
    contents.pinned = pinned;
    contents.entries = entries;
    contents
}

#[test]
fn the_current_entry_is_the_latest_one_at_or_before_the_page() {
    let entries = [entry(0), entry(0), entry(4), entry(9), entry(2)];
    assert_eq!(current_entry(&entries, 0), Some(1), "of two on one page, the later");
    assert_eq!(current_entry(&entries, 3), Some(4), "an out-of-order entry still counts by its page");
    assert_eq!(current_entry(&entries, 6), Some(2));
    assert_eq!(current_entry(&entries, 50), Some(3));
    assert_eq!(current_entry(&[entry(3)], 1), None, "the view is before every entry");
}

#[test]
fn the_list_leaves_some_page_in_view_and_never_goes_negative() {
    assert_eq!(panel_width(1000.0), style::PDF_CONTENTS_W);
    assert_eq!(panel_width(200.0), 200.0 - style::PDF_CONTENTS_PAGE_PEEK);
    assert_eq!(panel_width(10.0), 0.0);
}

#[test]
fn rows_and_keeping_a_row_in_view() {
    let row = style::PDF_CONTENTS_ROW_H;
    let view = row * 4.0;
    assert_eq!(rows(0.0, view, 100), 0..4);
    assert_eq!(rows(0.0, view, 2), 0..2);
    // A row below the view brings its bottom (and the list's end space) up to the view's bottom.
    let scroll = keep_visible(0.0, 10, view, 100);
    assert!(row_top(10) + row <= scroll + view && row_top(10) >= scroll);
    // One above it scrolls up to it; one in view stays put.
    assert_eq!(keep_visible(scroll, 0, view, 100), 0.0);
    assert_eq!(keep_visible(scroll, 9, view, 100), scroll);
    // Never past the end.
    assert_eq!(keep_visible(0.0, 99, view, 100), max_scroll(100, view));
}

#[test]
fn digits_on_both_rows_count() {
    assert!(is_digit(VK_0.0) && is_digit(VK_9.0) && is_digit(VK_NUMPAD0.0) && is_digit(VK_NUMPAD9.0));
    assert!(!is_digit(VK_T.0) && !is_digit(VK_RETURN.0));
}

#[test]
fn the_pinned_list_needs_room_for_the_pages_beside_it() {
    let least = style::PDF_CONTENTS_DOCK_W + style::PDF_PINNED_MIN_PAGES_W;
    assert!(dock_fits(least));
    assert!(dock_fits(least + 400.0));
    assert!(!dock_fits(least - 1.0), "narrower, the list goes back over the pages");
    assert!(!dock_fits(style::MIN_W), "the smallest card can't hold it beside the pages");
}

#[test]
fn only_a_pinned_list_with_entries_or_a_read_under_way_wants_the_dock() {
    assert_eq!(read(true, vec![entry(0)]).dock_wanted(), style::PDF_CONTENTS_DOCK_W);
    assert_eq!(read(false, vec![entry(0)]).dock_wanted(), 0.0);
    assert_eq!(read(true, Vec::new()).dock_wanted(), 0.0, "a read that found no outline gives the room back");
}

#[test]
fn the_dock_the_card_hears_of_is_the_one_in_use_at_its_width() {
    // The card trusts `Content::dock(size)` to remember sizes and anchor steps, so a pinned list that falls back over
    // the pages in a narrow card reports no dock there.
    let least = style::PDF_CONTENTS_DOCK_W + style::PDF_PINNED_MIN_PAGES_W;
    let pinned = read(true, vec![entry(0)]);
    assert_eq!(pinned.dock_in(least + 100.0), style::PDF_CONTENTS_DOCK_W);
    assert_eq!(pinned.dock_in(least - 1.0), 0.0, "too narrow: the list lies over the pages and takes no width");
    assert_eq!(read(false, vec![entry(0)]).dock_in(least + 100.0), 0.0);
}

#[test]
fn the_dock_follows_the_card_not_the_pin_until_the_card_has_moved() {
    // Pinned, but the card hasn't widened yet: the pages keep their layout for one more frame.
    let mut contents = read(true, vec![entry(0)]);
    contents.dock_change = Some(style::PDF_CONTENTS_DOCK_W);
    assert!(!contents.wants_dock());
    assert_eq!(contents.take_dock(), Some(style::PDF_CONTENTS_DOCK_W));
    assert!(contents.wants_dock(), "once the card has widened, the list sits beside the pages");
    assert_eq!(contents.take_dock(), None, "the card hears of each change once");
    // Unpinned, but the card hasn't narrowed yet: the list keeps its place until it has.
    contents.pinned = false;
    contents.dock_change = Some(-style::PDF_CONTENTS_DOCK_W);
    assert!(contents.wants_dock());
    contents.take_dock();
    assert!(!contents.wants_dock());
}

#[test]
fn a_change_the_card_is_waiting_for_shows_as_due() {
    let mut contents = read(true, vec![entry(0)]);
    assert!(contents.due().is_none());
    contents.dock_change = Some(style::PDF_CONTENTS_DOCK_W);
    assert!(contents.due().is_some_and(|at| at <= Instant::now()));
}

#[test]
fn the_pin_sits_at_the_header_s_right_like_a_title_row_button() {
    let area = rect(0.0, 0.0, style::PDF_CONTENTS_DOCK_W, 600.0);
    let pin = pin_area(area);
    assert_eq!(pin.right - pin.left, style::ACTION_SIZE);
    assert_eq!(pin.bottom - pin.top, style::ACTION_SIZE);
    assert_eq!(pin.top, (style::PDF_CONTENTS_HEADER_H - style::ACTION_SIZE) / 2.0);
    assert!(pin.right <= area.right - style::PDF_STRIP_DIVIDER_W, "clear of the hairline");
}

fn looked(known: Known) -> Option<Look> {
    let stamp = Stamp { volume: 1, index: 2, len: 3, written: 4 };
    Some(Look { stamp, known, ms: 1.0, cost: String::new() })
}

#[test]
fn a_found_outline_shows_the_button_before_its_entries_arrive() {
    let path = Path::new(r"C:\a.pdf");
    let mut found = Contents::start(path, 10, looked(Known::Checked(Presence::Present)), false);
    assert!(found.shows_button() && !found.has_outline());
    // The read starts with the card (here, in a host without Contents, it has no child, so no row shows).
    assert!(found.read_started.is_some());
    assert_eq!(found.waiting_row(), None, "no row for a read that isn't running");
    let pinned = Contents::start(path, 10, looked(Known::Checked(Presence::Present)), true);
    assert!(pinned.pinned);
    assert_eq!(pinned.dock_wanted(), style::PDF_CONTENTS_DOCK_W, "the remembered pin opens the card wide at once");
    // A read that finds nothing says so in the open list, and gives back a pinned list's room.
    found.failed = true;
    assert_eq!(found.waiting_row(), Some(style::PDF_CONTENTS_FAILED));
    found.pinned = true;
    assert_eq!(found.dock_wanted(), 0.0);
}

#[test]
fn no_outline_shows_nothing_and_a_remembered_one_shows_its_entries() {
    let path = Path::new(r"C:\a.pdf");
    let absent = Contents::start(path, 10, looked(Known::Checked(Presence::Absent)), true);
    assert!(!absent.shows_button() && !absent.pinned && absent.read_started.is_none() && !absent.reading());
    assert_eq!(absent.dock_wanted(), 0.0, "a remembered pin on a file without an outline never widens the card");
    let remembered = Contents::start(path, 10, looked(Known::Remembered(vec![entry(2)])), true);
    assert!(remembered.shows_button() && remembered.has_outline() && remembered.pinned);
    // Unsure, the read starts at once and the button waits for its entries.
    let unsure = Contents::start(path, 10, looked(Known::Checked(Presence::Unsure("why".into()))), false);
    assert!(!unsure.shows_button() && unsure.read_started.is_some());
}

#[test]
fn the_pin_tip_names_p_only_where_p_pins() {
    assert_eq!(pin_tip(false, false), "Pin Contents");
    assert_eq!(pin_tip(true, false), "Unpin Contents");
    assert_eq!(pin_tip(false, true), "Pin Contents (P)");
    assert_eq!(pin_tip(true, true), "Unpin Contents (P)");
}
