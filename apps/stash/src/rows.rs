//! What each kind of row shows and how tall it is, kept apart from drawing so it can be tested.

use crate::store::{Body, Entry};
use std::path::Path;

/// Panel size in DIPs: about Windows' own clipboard panel.
pub const PANEL_W: f32 = 430.0;
pub const PANEL_H: f32 = 500.0;
pub const PAD: f32 = 8.0;
pub const SEARCH_H: f32 = 36.0;
pub const LIST_TOP: f32 = PAD + SEARCH_H + PAD;
/// Notices always have their own slot, including while a search query is present.
pub const NOTICE_H: f32 = 24.0;
pub const LIST_BOTTOM: f32 = PANEL_H - PAD - NOTICE_H;
pub const ROW_GAP: f32 = 2.0;
pub const ROW_PAD_X: f32 = 10.0;
pub const ROW_PAD_Y: f32 = 10.0;
pub const APP_ICON: f32 = 18.0;
pub const CONTENT_X: f32 = ROW_PAD_X + APP_ICON + 10.0;
/// Room at the row's right edge for the pin mark.
pub const PIN_ROOM: f32 = 22.0;
pub const LINE: f32 = 20.0;
pub const MAX_LINES: u32 = 3;
/// Image rows are tall enough to recognize a screenshot.
pub const IMAGE_ROW: f32 = 95.0;
pub const FILE_ROW: f32 = 54.0;
pub const FILE_ICON: f32 = 32.0;
/// Width of the picture slot at the left of a file row whose first file is an image (`shows_thumbnail`). A 3:2
/// photo fills it at the image row's picture height; the name and folder lines start right of it on every such row.
pub const FILE_THUMB_W: f32 = 120.0;

// Existing Stash layout, in DIPs: these values preserve the search, footer, and row geometry.
pub const SEARCH_ICON_INSET: f32 = 4.0;
pub const SEARCH_ICON_RIGHT: f32 = 32.0;
pub const QUERY_INSET: f32 = 36.0;
pub const QUERY_RIGHT_GAP: f32 = 4.0;
pub const MORE_INSET: f32 = 2.0;
pub const QUERY_CARET_ROOM: f32 = 2.0;
pub const CARET_VERTICAL_INSET: f32 = 9.0;
pub const CARET_WIDTH: f32 = 1.0;
pub const QUERY_HIGHLIGHT_INSET: f32 = 8.0;
pub const CARET_PANEL_GAP: f32 = 4.0;
pub const EMPTY_TOP: f32 = 24.0;
pub const EMPTY_HEIGHT: f32 = 24.0;
pub const NOTICE_ICON_INSET: f32 = 2.0;
pub const NOTICE_ICON_RIGHT: f32 = 20.0;
pub const NOTICE_TEXT_INSET: f32 = 24.0;
pub const PIN_TOP: f32 = 6.0;
pub const PIN_RIGHT_INSET: f32 = 4.0;
pub const PIN_HEIGHT: f32 = 20.0;
pub const KEY_ICON_WIDTH: f32 = 16.0;
pub const KEY_TEXT_INSET: f32 = 22.0;
pub const IMAGE_PAD: f32 = 8.0;
pub const IMAGE_GLYPH_WIDTH: f32 = 24.0;
pub const MAX_IMAGE_ZOOM: f32 = 2.0;
pub const FILE_TEXT_GAP: f32 = 10.0;
pub const FILE_TITLE_HEIGHT: f32 = 20.0;
pub const FILE_DETAIL_HEIGHT: f32 = 18.0;
pub const FILE_TITLE_ABOVE_MID: f32 = 19.0;
pub const FILE_DETAIL_BELOW_MID: f32 = 1.0;
// The panel rim occupies one DIP; preview's rim occupies one physical pixel instead.
pub const RIM_WIDTH: f32 = 1.0;

/// The secondary line of an image row whose thumbnail can't be read.
pub const COULDNT_LOAD: &str = "Couldn't load";

pub fn row_width() -> f32 {
    PANEL_W - 2.0 * PAD
}

pub fn content_width() -> f32 {
    row_width() - CONTENT_X - PIN_ROOM
}

pub fn list_height() -> f32 {
    LIST_BOTTOM - LIST_TOP
}

/// Height of a text row with `lines` lines of text.
pub fn text_row(lines: u32) -> f32 {
    lines.clamp(1, MAX_LINES) as f32 * LINE + 2.0 * ROW_PAD_Y
}

/// Height of an image row's picture area, and of a file row's picture slot.
pub fn picture_height() -> f32 {
    IMAGE_ROW - 2.0 * IMAGE_PAD
}

pub fn height(e: &Entry, text_lines: u32) -> f32 {
    match &e.body {
        Body::Text { .. } if e.secret => text_row(1),
        Body::Text { .. } => text_row(text_lines),
        Body::Image { .. } => IMAGE_ROW,
        Body::Files { paths } if shows_thumbnail(paths) => IMAGE_ROW,
        Body::Files { .. } => FILE_ROW,
    }
}

/// True when the path names a picture by its extension alone (it opens no file). The list is Flip's
/// (`flip::plan::guess_detection`, images and HEIC), the one Paste as already uses for file entries.
pub fn is_image_file(path: &Path) -> bool {
    flip::plan::guess_detection(path).is_some_and(|d| matches!(d.kind, flip::plan::Kind::Image | flip::plan::Kind::Heic))
}

/// A file entry draws as a picture row when its first file is an image. The height follows from the stored paths
/// alone, so it never changes when the picture loads or fails (cohesion rule 2).
pub fn shows_thumbnail(paths: &[std::path::PathBuf]) -> bool {
    paths.first().is_some_and(|p| is_image_file(p))
}

/// The start of a text entry as rows show it: no leading blank lines, tabs as spaces, cut short.
pub fn preview(text: &str) -> String {
    const PREVIEW_BYTE_BUDGET: usize = 600;
    const PREVIEW_LINE_CHARACTERS: usize = 300;
    let mut out = String::new();
    for (lines, line) in text.trim_start_matches(['\r', '\n']).lines().enumerate() {
        if lines == MAX_LINES as usize + 1 || out.len() > PREVIEW_BYTE_BUDGET {
            break;
        }
        if lines > 0 {
            out.push('\n');
        }
        // Expand only the displayed prefix; a minified JSON line may be several MiB long.
        out.extend(
            line.chars()
                .flat_map(|ch| std::iter::repeat_n(if ch == '\t' { ' ' } else { ch }, if ch == '\t' { 4 } else { 1 }))
                .take(PREVIEW_LINE_CHARACTERS),
        );
    }
    out.trim_end().to_owned()
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

pub fn missing_files(missing: usize, total: usize) -> String {
    match (missing, total) {
        (1, 1) => "This file is missing.".into(),
        (m, t) if m == t => "These files are missing.".into(),
        (1, t) => format!("1 of {t} files is missing."),
        (m, t) => format!("{m} of {t} files are missing."),
    }
}

/// A file row's two lines: the name or names, then the folder (or where it was, when it's gone).
pub fn file_lines(paths: &[std::path::PathBuf], missing: usize) -> (String, String) {
    let first = paths.first().map(|p| p.as_path()).unwrap_or(Path::new(""));
    let title = match paths.len() {
        0 | 1 => file_name(first),
        2 => format!("{}, {}", file_name(first), file_name(&paths[1])),
        n => format!("{} and {} more", file_name(first), n - 1),
    };
    let folder = first.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let detail = if missing == 0 { folder } else { missing_files(missing, paths.len()) };
    (title, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn previews_trim_and_stop_after_a_few_lines() {
        assert_eq!(preview("\n\n\tfn main() {}\n"), "    fn main() {}");
        let many = "1\n2\n3\n4\n5\n6";
        assert_eq!(preview(many), "1\n2\n3\n4");
    }

    #[test]
    fn long_preview_lines_keep_the_same_tab_and_unicode_prefix() {
        let prefix = format!("{}\t界", "x".repeat(298));
        let text = format!("{prefix}{}\nnext", "z".repeat(4 * 1024 * 1024));
        assert_eq!(preview(&text), format!("{}  \nnext", "x".repeat(298)));
        assert_eq!(preview(&"界".repeat(400)), "界".repeat(300));
    }

    #[test]
    fn rows_have_one_to_three_lines() {
        assert_eq!(text_row(0), text_row(1));
        assert_eq!(text_row(9), text_row(3));
        assert!(text_row(3) < IMAGE_ROW);
    }

    #[test]
    fn file_rows_name_the_files_and_say_when_they_are_gone() {
        let one = vec![PathBuf::from("C:\\docs\\Report.pdf")];
        assert_eq!(file_lines(&one, 0), ("Report.pdf".into(), "C:\\docs".into()));
        assert_eq!(file_lines(&one, 1).1, "This file is missing.");
        let three = vec![PathBuf::from("C:\\a\\x.png"), PathBuf::from("C:\\a\\y.png"), PathBuf::from("C:\\a\\z.png")];
        assert_eq!(file_lines(&three, 0).0, "x.png and 2 more");
        assert_eq!(file_lines(&three, 1).1, "1 of 3 files is missing.");
        assert_eq!(file_lines(&three, 2).1, "2 of 3 files are missing.");
        assert_eq!(file_lines(&three, 3).1, "These files are missing.");
    }

    fn files(paths: &[&str]) -> Entry {
        Entry {
            id: 1,
            body: Body::Files { paths: paths.iter().map(PathBuf::from).collect() },
            pinned: false,
            app: String::new(),
            time: 0,
            secret: false,
            fingerprint: 0,
        }
    }

    #[test]
    fn image_extensions_are_found_by_name_alone_in_any_case() {
        for name in ["a.png", "B.JPG", "c.jpeg", "d.heic", "e.WebP", "f.gif", "g.tif", "h.avif", r"\\host\share\i.bmp"] {
            assert!(is_image_file(Path::new(name)), "{name}");
        }
        for name in ["a.pdf", "b.txt", "c", "png", "d.png.lnk", "e.mp4", r"C:\photos"] {
            assert!(!is_image_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn a_file_row_is_as_tall_as_an_image_row_only_when_its_first_file_is_a_picture() {
        assert_eq!(height(&files(&[r"C:\p\photo.jpg"]), 1), IMAGE_ROW);
        assert_eq!(height(&files(&[r"C:\p\photo.jpg", r"C:\p\notes.txt"]), 1), IMAGE_ROW);
        assert_eq!(height(&files(&[r"C:\p\notes.txt", r"C:\p\photo.jpg"]), 1), FILE_ROW);
        assert_eq!(height(&files(&[r"C:\p\Report.pdf"]), 1), FILE_ROW);
        assert_eq!(height(&files(&[]), 1), FILE_ROW);
        // The slot leaves room for the name beside it.
        assert!(content_width() - FILE_THUMB_W - FILE_TEXT_GAP > FILE_THUMB_W);
    }
}
