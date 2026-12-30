//! Every color, font, size, and timing in Peep's look, in one place. A restyle
//! should only need to touch this file.

use sill::motion::SpringSpec;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;

pub const fn rgb(hex: u32) -> D2D1_COLOR_F {
    rgba(hex, 1.0)
}

pub const fn rgba(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((hex >> 16) & 0xFF) as f32 / 255.0,
        g: ((hex >> 8) & 0xFF) as f32 / 255.0,
        b: (hex & 0xFF) as f32 / 255.0,
        a,
    }
}

// Surfaces follow Peep's existing dark palette and research on Apple's design; they stay solid for legibility.
/// The card behind every preview.
pub const CARD: D2D1_COLOR_F = rgb(0x1C1C1E);
/// The strip with the file name.
pub const HEADER: D2D1_COLOR_F = rgb(0x242426);
/// `HEADER` for `sill::palette`'s contrast checks.
const HEADER_RGBA: sill::palette::Rgba = sill::palette::Rgba { r: 0x24, g: 0x24, b: 0x26, a: 1.0 };
/// The hairline around the card and under the header.
pub const RIM: D2D1_COLOR_F = rgba(0xFFFFFF, 0.10);
/// Raised controls: buttons, the code gutter, code blocks.
pub const RAISED: D2D1_COLOR_F = rgb(0x2C2C2E);
pub const RAISED_HOVER: D2D1_COLOR_F = rgb(0x3A3A3C);
pub const TEXT: D2D1_COLOR_F = rgb(0xF2F2F7);
pub const TEXT_DIM: D2D1_COLOR_F = rgb(0x98989F);
/// A disabled button's glyph on the card's rows (the strip, the edit row, the trim row): the text color at WinUI's
/// `TextFillColorDisabled` opacity (`sill::button::TEXT_FILL_DISABLED_OPACITY`, about 36%), as every disabled label
/// in the suite takes it (`docs/design.md`, Button states).
pub const TEXT_DISABLED: D2D1_COLOR_F = D2D1_COLOR_F { a: sill::button::TEXT_FILL_DISABLED_OPACITY as f32, ..TEXT };
/// Used when Windows' accent can't be read: the fixed blues Peep drew before it followed the system accent.
const FALLBACK_ACCENT: D2D1_COLOR_F = rgb(0x4CC2FF);
const FALLBACK_LINK: D2D1_COLOR_F = rgb(0x64B5F6);
/// How long a read of the system accent is reused, so a changed accent shows up within this time without a restart
/// while a playing video doesn't query Windows every frame.
const ACCENT_REFRESH: Duration = Duration::from_secs(5);

thread_local! {
    /// The accent and link colors, and when they were read.
    static ACCENT_CACHE: Cell<Option<(D2D1_COLOR_F, D2D1_COLOR_F, Instant)>> = const { Cell::new(None) };
}

fn opaque(c: sill::palette::Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: f32::from(c.r) / 255.0, g: f32::from(c.g) / 255.0, b: f32::from(c.b) / 255.0, a: 1.0 }
}

/// The accent and link colors, read from Windows at most once per `ACCENT_REFRESH` on each thread.
fn accent_colors() -> (D2D1_COLOR_F, D2D1_COLOR_F) {
    ACCENT_CACHE.with(|cache| {
        if let Some((accent, link, read_at)) = cache.get()
            && read_at.elapsed() < ACCENT_REFRESH
        {
            return (accent, link);
        }
        let (accent, link) = sill::palette::read_accent_ladder()
            .map_or((FALLBACK_ACCENT, FALLBACK_LINK), |ladder| (opaque(ladder.on_dark(HEADER_RGBA)), opaque(ladder.light3)));
        cache.set(Some((accent, link, Instant::now())));
        (accent, link)
    })
}

/// Windows' accent at its Light2 step, the one Scout and Stash use and WinUI fills accent controls with on dark
/// surfaces (Media Player's seek bar, for one), or its lighter Light3 step when a dark accent would stand out from
/// the title row (`HEADER`, the lightest surface it marks) by less than 3:1 (`AccentLadder::on_dark`). Every accent
/// mark and accent text in the card uses it: "✓ Converted", focus rings, the sheet's selection, the PDF strip's ring.
pub fn accent() -> D2D1_COLOR_F {
    accent_colors().0
}

/// Link text: the accent's Light3 step, WinUI's accent text color on dark surfaces.
pub fn link() -> D2D1_COLOR_F {
    accent_colors().1
}

/// The accent at opacity `a`.
pub fn accent_alpha(a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a, ..accent() }
}
/// The track a progress bar runs in: WinUI's `ControlStrongFillColorDefault` (white at `#8B` alpha), the unfilled
/// slider track in Photos and Media Player. It's light enough that the accent fill stands out even when the accent
/// is a dark gray (measured in Photos on a gray accent: fill 89,89,89 on a track of 155,157,162).
pub const TRACK: D2D1_COLOR_F = rgba(0xFFFFFF, sill::scroll::THUMB_ALPHA);
/// The track while the pointer is pressed on it.
pub const TRACK_PRESSED: D2D1_COLOR_F = rgba(0xFFFFFF, 0.72);
/// `c` with its alpha replaced, for the suite's tokens in `sill`.
const fn tokens_color(c: sill::palette::Rgba, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c.r as f32 / 255.0, g: c.g as f32 / 255.0, b: c.b as f32 / 255.0, a }
}
/// A Direct2D color as a `sill` color, for the shared tokens' math: 8 bits a channel, as Windows reads the accent.
fn sill_color(c: D2D1_COLOR_F) -> sill::palette::Rgba {
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    sill::palette::Rgba { r: channel(c.r), g: channel(c.g), b: channel(c.b), a: f64::from(c.a) }
}
/// A filled button's fill and label color in `state` (`sill::button`, WinUI's `Button` and `AccentButton`), with
/// Peep's accent and text color.
pub fn button_look(kind: sill::button::Kind, state: sill::button::State) -> (D2D1_COLOR_F, D2D1_COLOR_F) {
    let look = kind.look(state, sill_color(accent()), sill_color(TEXT));
    (tokens_color(look.fill, look.fill.a as f32), tokens_color(look.ink, look.ink.a as f32))
}
/// Paper behind PDF pages.
pub const PAPER: D2D1_COLOR_F = rgb(0xFFFFFF);
/// The gap between PDF pages and around them.
pub const PAGE_GAP: f32 = 12.0;

pub const UI_FONT: &str = "Segoe UI Variable Text";
pub const UI_FONT_SEMIBOLD: &str = "Segoe UI Variable Display Semibold";
pub const MONO_FONT: &str = "Cascadia Mono";
/// Markdown's math (`$...$`): Windows' math font, which holds the symbols, scripts, and letterlike capitals the
/// TeX conversion writes.
pub const MATH_FONT: &str = "Cambria Math";
pub const ICON_FONT: &str = "Segoe Fluent Icons";

/// Existing Peep text sizes in DIPs, retained from its current preview design.
pub const TITLE_SIZE: f32 = 13.0;
pub const BODY_SIZE: f32 = 15.0;
pub const CODE_SIZE: f32 = 13.0;
pub const SMALL_SIZE: f32 = 12.0;

/// Corner radius of the card, in DIPs: Windows 11's window radius (8; controls use 4). Zero when it fills the screen.
pub const CORNER: f32 = sill::shape::WINDOW_RADIUS;
/// Height of the name strip at the top of the card.
pub const HEADER_H: f32 = 36.0;
/// The card never gets smaller than this content area.
pub const MIN_W: f32 = 360.0;
pub const MIN_H: f32 = 220.0;
/// Width of the reading column for code, text, and Markdown.
pub const READING_W: f32 = 900.0;
/// Share of the work area the card may fill.
pub const ROOM: f32 = 0.86;
/// Padding inside text views.
pub const TEXT_PAD: f32 = 20.0;

/// The syntax-color theme for code (a two-face/bat theme).
pub const CODE_THEME: &str = "OneHalfDark";

// Preserve the viewer's style API; Peep and Stash now share these exact card tokens.
pub use sill::motion::{
    CARD_CLOSE_FADE_START as CLOSE_FADE_START, CARD_EASE as MOTION_EASE, CARD_OPEN_FADE_END as OPEN_FADE_END,
    CARD_UNANCHORED_SCALE as UNANCHORED_SCALE, USER_CLOSE_MS as CLOSE_MS, USER_OPEN_MS as OPEN_MS,
};

// Existing Peep document-viewer design metrics.
/// Scroll distance of one mouse-wheel notch in a PDF, in DIPs.
pub const PDF_LINE_H: f32 = 80.0 / 3.0; // Preserve the previous 80-DIP notch at Windows' default three lines.
/// The page counter's pill: its distance from the corner and its padding.
pub const PILL_MARGIN: f32 = 12.0;
pub const PILL_PAD_X: f32 = 10.0;
pub const PILL_PAD_Y: f32 = 4.0;
/// Predictive loading (cohesion rule 14): a view loads ahead by the distance it covers in this many seconds
/// at its current speed, at least `PDF_AHEAD_MIN` and at most `PDF_AHEAD_MAX` pages.
pub const LOOKAHEAD_S: f32 = 0.3;
pub const PDF_AHEAD_MIN: usize = 1;
pub const PDF_AHEAD_MAX: usize = 4;
/// Total bitmap budget for rendered PDF pages, including those on screen.
pub const PDF_CACHE_BYTES: u64 = 192 * 1024 * 1024;
/// An SVG's long side is never drawn smaller than this, in DIPs.
pub const SVG_MIN_SIDE: f32 = 256.0;

// Existing Peep media-viewer design metrics.
/// Height of the play bar along the bottom of a video or audio card.
pub const MEDIA_BAR_H: f32 = 44.0;
/// Videos narrower than this many DIPs are scaled up toward it.
pub const MEDIA_MIN_W: f32 = 480.0;
/// The audio card.
pub const AUDIO_W: f32 = 440.0;
pub const AUDIO_H: f32 = 180.0;
/// Size of the music note on the audio card, and of the play, pause, and volume glyphs.
pub const MEDIA_NOTE_SIZE: f32 = 56.0;
pub const MEDIA_GLYPH_SIZE: f32 = 18.0;
/// Thickness of the progress track: WinUI's `SliderTrackThemeHeight` (microsoft-ui-xaml `Slider_themeresources.xaml`).
pub const MEDIA_TRACK_H: f32 = 4.0;
/// The play bar is a panel floating over the picture, as WinUI's `MediaTransportControls` draws it (microsoft-ui-xaml
/// `MediaTransportControls_themeresources.xaml`): inset this far from the content's edges
/// (`MediaTransportControlsMargin`), at most this wide (`MediaTransportControlsMaxWidth`) and centered.
pub const MEDIA_PANEL_INSET: f32 = 12.0;
pub const MEDIA_PANEL_MAX_W: f32 = 720.0;
/// The panel's fill: WinUI fills it with `AcrylicInAppFillColorDefaultBrush`, the suite's Smoke gray, whose 96%
/// luminosity layer lets almost nothing of the picture through, so it is drawn as that gray, solid (the brush's own
/// FallbackColor): the controls read the same over a white frame as over a black one.
pub const MEDIA_PANEL: D2D1_COLOR_F = tokens_color(sill::smoke::SmokeTokens::NEUTRAL.luminosity, 1.0);
/// The panel's 1 px rim: Smoke's white hairline (`docs/design.md`, Glass), where WinUI draws the flyout stroke.
pub const MEDIA_PANEL_RIM: D2D1_COLOR_F =
    tokens_color(sill::smoke::SmokeTokens::NEUTRAL.rim, sill::smoke::SmokeTokens::NEUTRAL.rim.a as f32);
/// A play bar button's hover and press tile: the card's action strip fills (white at 10% and 16%), inset from the
/// button's 44-DIP hit cell so the tile sits inside the panel's rounded corners.
pub const MEDIA_BUTTON_HOVER: D2D1_COLOR_F = rgba(0xFFFFFF, ACTION_HOVER_FILL);
pub const MEDIA_BUTTON_PRESSED: D2D1_COLOR_F = rgba(0xFFFFFF, ACTION_PRESSED_FILL);
pub const MEDIA_BUTTON_INSET: f32 = 4.0;
/// The seek thumb, WinUI's slider thumb (`Slider_themeresources.xaml`): an 18-DIP disc in
/// `ControlSolidFillColorDefault` (#454545 in the dark theme) around an accent dot 12 DIPs across at rest, 14 under
/// the pointer, and 10 while pressed (the template's inner-thumb scales).
pub const MEDIA_THUMB_D: f32 = 18.0;
pub const MEDIA_THUMB: D2D1_COLOR_F = rgb(0x454545);
pub const MEDIA_THUMB_DOT_D: f32 = 12.0;
pub const MEDIA_THUMB_DOT_HOVER_D: f32 = 14.0;
pub const MEDIA_THUMB_DOT_PRESSED_D: f32 = 10.0;

// Text and Markdown
// Scroll indicator: sizes and timings come from `sill::scroll`.
/// The thumb: white at `#8B` alpha (`ControlStrongFillColorDefault`).
pub const SCROLL_THUMB: D2D1_COLOR_F = rgba(0xFFFFFF, sill::scroll::THUMB_ALPHA);
/// Markdown heading sizes, H1 to H6.
pub const HEADING_SIZES: [f32; 6] = [28.0, 22.0, 18.0, 16.0, 15.0, 14.0];
/// Space between Markdown blocks.
pub const BLOCK_GAP: f32 = 12.0;
/// Corner radius of Markdown code blocks and inline code.
pub const CODE_RADIUS: f32 = sill::shape::CONTROL_RADIUS;
/// The left bar of a block quote.
pub const QUOTE_BAR: D2D1_COLOR_F = rgba(0xFFFFFF, 0.25);
/// Grid lines in Markdown tables and the rule under H1 and H2.
pub const HAIRLINE: D2D1_COLOR_F = rgba(0xFFFFFF, 0.16);

// Existing Peep host geometry and timing, retained from the pre-polish drawing.
pub const SHADOW_BLUR: f32 = 36.0;
pub const SHADOW_OPACITY: f32 = 0.5;
pub const SHADOW_OFFSET_Y: f32 = 10.0;
pub const HEADER_SIDE: f32 = 72.0;
pub const HEADER_INSET: f32 = 14.0;

// The card's frame (resize, move, and the file icon in the name strip). Sizes are DIPs unless noted.
/// How far a resize grab reaches outside the card's edge, and how far inside it. The window region grows by the
/// outside part. A 10 DIP band straddling the 1 DIP rim: easy to hit, narrow enough to leave content alone.
pub const RESIZE_GRAB_OUT: f32 = 4.0;
pub const RESIZE_GRAB_IN: f32 = 6.0;
/// Along a side, this close to a corner also grabs the neighboring side.
pub const RESIZE_CORNER: f32 = 14.0;
/// The file's icon at the left of its name, and the gap between them.
pub const TITLE_ICON: f32 = 16.0;
pub const TITLE_ICON_GAP: f32 = 6.0;
/// The icon's drag-out target reaches this far past the icon on every side.
pub const TITLE_ICON_GRAB_PAD: f32 = 4.0;
/// The gap between the name and the facts after it, and the least width worth drawing facts in.
pub const FACTS_GAP: f32 = 8.0;
pub const FACTS_MIN_W: f32 = 40.0;
/// A saved card size outside the minimum card and this many DIPs is ignored as corrupt (an 8K display at 100%
/// is 7,680 DIPs wide).
pub const SAVED_CARD_MAX: f32 = 16_384.0;
/// How often an open preview looks at its file for changes.
pub const FILE_WATCH_MS: u64 = 1000;
pub const MIN_OPEN_SCALE: f32 = 0.02;
pub const MOTION_SETTLE_MS: u64 = 30;

// Existing fallback and media metrics; pressed fills provide immediate pointer feedback.
pub const RAISED_PRESSED: D2D1_COLOR_F = rgb(0x48484A);
pub const FALLBACK_ICON: f32 = 128.0;
pub const FALLBACK_ICON_PIXELS: i32 = 256;
pub const FALLBACK_BUTTON_W: f32 = 96.0;
pub const FALLBACK_BUTTON_H: f32 = 32.0;
pub const FALLBACK_W: f32 = 440.0;
pub const FALLBACK_H: f32 = 330.0;
pub const FALLBACK_NAME_SIZE: f32 = 17.0;
pub const FALLBACK_DETAIL_SIZE: f32 = 13.0;
pub const FALLBACK_MARGIN: f32 = 16.0;
pub const FALLBACK_NAME_GAP: f32 = 14.0;
/// The big name wraps to at most `FALLBACK_NAME_LINES` lines within the side margins, each `FALLBACK_NAME_LINE_H`
/// tall with its baseline `FALLBACK_NAME_BASELINE` down (Segoe UI's ascent at 17 DIPs is about 18.3, centered in
/// the line), and trims the rest with an ellipsis. One line keeps the earlier layout: the detail line starts
/// `FALLBACK_NAME_LINE_H + FALLBACK_DETAIL_GAP` (28) below the name's top.
pub const FALLBACK_NAME_LINES: u32 = 2;
pub const FALLBACK_NAME_LINE_H: f32 = 24.0;
pub const FALLBACK_NAME_BASELINE: f32 = 19.0;
pub const FALLBACK_DETAIL_GAP: f32 = 4.0;
pub const FALLBACK_DETAIL_H: f32 = 20.0;
/// Between the detail line and the Open button.
pub const FALLBACK_BUTTON_GAP: f32 = 14.0;
pub const FALLBACK_MIN_TOP: f32 = 12.0;
pub const MEDIA_BUSY_MS: u64 = 600;
/// J/K/L media controls use the conventional ten-second seek interval.
pub const MEDIA_SEEK_SECONDS: f64 = 10.0;
pub const MEDIA_TIME_W: f32 = 46.0;
pub const MEDIA_HOUR_TIME_W: f32 = 64.0;
pub const MEDIA_MARGIN: f32 = 12.0;
/// Between the times and the track: the thumb's radius and a little more, so the thumb at either end clears the text.
pub const MEDIA_TRACK_GAP: f32 = MEDIA_THUMB_D / 2.0 + 3.0;
pub const MEDIA_TRACK_HIT_PAD: f32 = 4.0;
pub const VIDEO_BACKGROUND: D2D1_COLOR_F = rgb(0x000000);
pub const MARKDOWN_LINE_H: f32 = BODY_SIZE * MARKDOWN_LINE_FACTOR;
pub const IMAGE_NOTE_PAD_X: f32 = 12.0;
pub const IMAGE_NOTE_PAD_Y: f32 = 8.0;
pub const CLIP_PAD_Y: f32 = 16.0;
/// Existing polling cadence for asynchronous Markdown syntax colors.
pub const LOAD_POLL_MS: u64 = 30;
/// The most time one frame spends laying out the rest of a long Markdown document after its first screen.
pub const MARKDOWN_LAYOUT_SLICE_MS: u64 = 8;
/// How often a PDF checks for page sizes the worker has measured.
pub const PDF_MEASURE_POLL_MS: u64 = 100;
/// How often a PDF checks whether Windows has finished rendering the pages it was asked for. Short, so a page
/// shows within a frame or two of being ready.
pub const PDF_RENDER_POLL_MS: u64 = 16;
/// Full-page requests kept in flight per PDF, including queued work. The process admission limit below bounds
/// actual native renders across documents; this bound keeps any one card's queued pixels small.
pub const PDF_RENDERS_AT_ONCE: usize = 3;
/// Across all previews, allow two native renders, so an abandoned heavy page leaves one slot for the new file.
pub const PDF_PROCESS_RENDERS: usize = 2;
/// Poll for a process slot on workers only; the UI never waits for the limiter.
pub const PDF_SLOT_POLL_MS: u64 = 10;
/// At 480 DIPs, the 112-DIP strip leaves 344 DIPs of paper after the page margins.
pub const PDF_STRIP_MIN_CONTENT_W: f32 = 480.0;
pub const PDF_STRIP_W: f32 = 112.0;
pub const PDF_THUMB_W: f32 = 80.0;
pub const PDF_THUMB_H: f32 = 100.0;
/// A row holds its hover tile (`PDF_THUMB_TILE_GAP` in from the row's top and bottom) and, centered in it, one
/// group: the thumbnail's paper, room for the current page's ring around it, and the page number right under the
/// ring. A landscape page's group is shorter, so its number still sits just under its own paper rather than midway
/// to the next row (bug report, 2026-12-03). 142 = a full-height group's 130 DIPs plus 2 DIPs of tile above
/// and below it and the two tile gaps.
pub const PDF_THUMB_ROW_H: f32 = 142.0;
/// The hover tile's inset from the strip's sides.
pub const PDF_THUMB_PAD: f32 = 8.0;
/// The hover tile's inset from its row's top and bottom, so neighboring tiles are twice this apart.
pub const PDF_THUMB_TILE_GAP: f32 = 4.0;
/// The page number's box under each thumbnail's ring.
pub const PDF_THUMB_LABEL_H: f32 = 18.0;
/// How far the current page's ring reaches outside the paper.
pub const PDF_THUMB_RING_OUT: f32 = PDF_THUMB_RING_GAP + PDF_THUMB_RING_W;
/// Where a full-height thumbnail's paper starts in its row, with its group centered in the row.
const PDF_THUMB_FULL_PAPER_TOP: f32 =
    (PDF_THUMB_ROW_H - (2.0 * PDF_THUMB_RING_OUT + PDF_THUMB_H + PDF_THUMB_LABEL_H)) / 2.0 + PDF_THUMB_RING_OUT;
/// Space above the strip's first row (and below its last), so a full-height first thumbnail's paper starts
/// `PAGE_GAP` down, level with the main view's first page, and its ring clears the title row's divider.
pub const PDF_STRIP_TOP: f32 = PAGE_GAP - PDF_THUMB_FULL_PAPER_TOP;
pub const PDF_STRIP_DIVIDER_W: f32 = 1.0;
/// The current page's ring in the strip hugs the thumbnail's paper, as macOS Quick Look's sidebar does: a stroke
/// `PDF_THUMB_RING_W` wide, `PDF_THUMB_RING_GAP` outside the paper, with small rounded corners. Three DIPs, not two:
/// at two, the accent ring read thin and dim beside Quick Look's (UI review of peep-polish, 2026-11-16).
pub const PDF_THUMB_RING_W: f32 = 3.0;
pub const PDF_THUMB_RING_GAP: f32 = 3.0;
pub const PDF_THUMB_RING_RADIUS: f32 = 4.0;
/// One row either side avoids blank thumbnails on a small wheel step.
pub const PDF_THUMB_MARGIN: usize = 1;
/// Includes queued thumbnail pixels, and is reserved from PDF_CACHE_BYTES, not added to it.
/// 2 MiB holds about sixteen 80x100 BGRA thumbnails at 200% scale.
pub const PDF_THUMB_CACHE_BYTES: u64 = 2 * 1024 * 1024;
pub const PDF_JUMP_TIMEOUT_MS: u64 = 2000;
/// The longest the first draw of a PDF waits for its first page, so the card appears with the page in it (cohesion
/// rule 1). A chosen budget like the SVG worker's: an ordinary page renders well inside it, and a heavy one shows
/// paper and fills in when it lands.
pub const PDF_FIRST_PAGE_WAIT_MS: u64 = 250;
/// The longest a process exiting waits for the PDF render workers of closed previews to stop. Windows' renderer
/// works with DXGI objects, and a process that ends under it dies with an exception (0x87A) in DXGI. A chosen
/// bound: a page can't be cancelled mid-render, and a stuck one must not hold the exit forever.
pub const PDF_SHUTDOWN_WAIT_MS: u64 = 3000;
/// The PDF's Contents (`pdf/contents.rs`): the button's label, which names the list everywhere (the shortcut card
/// says "contents" too), as Preview's and Edge's "Table of Contents" shortened to fit a pill.
pub const PDF_CONTENTS_LABEL: &str = "Contents";
/// The list's width over the pages: room for a 30-odd-character title beside its page number at `TITLE_SIZE`, about
/// SumatraPDF's default bookmark pane. It always leaves `PDF_CONTENTS_PAGE_PEEK` of the pages showing beside it.
pub const PDF_CONTENTS_W: f32 = 280.0;
pub const PDF_CONTENTS_PAGE_PEEK: f32 = 48.0;
/// Rows the height of the archive tree's and the folder list's (`ARCHIVE_ROW_H`), so the lists read as one family.
pub const PDF_CONTENTS_ROW_H: f32 = ARCHIVE_ROW_H;
/// Space above the first row and below the last.
pub const PDF_CONTENTS_TOP: f32 = 4.0;
/// How far a row's highlight sits in from the list's sides, as in the suite's menus, and the text from the highlight.
pub const PDF_CONTENTS_INSET: f32 = 4.0;
pub const PDF_CONTENTS_PAD_X: f32 = 10.0;
/// Each level indents like the archive tree; past `PDF_CONTENTS_MAX_INDENT_LEVELS` levels rows stop indenting, so
/// a deep title keeps room to show.
pub const PDF_CONTENTS_INDENT: f32 = ARCHIVE_INDENT;
pub const PDF_CONTENTS_MAX_INDENT_LEVELS: u8 = 6;
/// The page number column at each row's right, wide enough for four digits at `SMALL_SIZE`.
pub const PDF_CONTENTS_PAGE_W: f32 = 36.0;
/// The current entry's mark: WinUI NavigationView's selection indicator, a 3 by 16 DIP rounded accent bar.
pub const PDF_CONTENTS_MARK_W: f32 = 3.0;
pub const PDF_CONTENTS_MARK_H: f32 = 16.0;
/// The list's header, which holds its pin: the title row's height, so the pin sits in it as Keep on top's does in
/// the title row.
pub const PDF_CONTENTS_HEADER_H: f32 = HEADER_H;
/// The width a pinned list takes at the left of the pages: the list and its hairline (`PDF_STRIP_DIVIDER_W`). The
/// card widens by this much to the left, so the pages keep their place (`apps/peep/docs/design.md`, PDF contents).
pub const PDF_CONTENTS_DOCK_W: f32 = PDF_CONTENTS_W + PDF_STRIP_DIVIDER_W;
/// The least room the pages keep beside a pinned list; narrower, the list goes back over the pages as it is
/// unpinned (the pin stays). 320 DIPs leaves a letter page at about 37% (its 816 DIPs less the margins), the least at
/// which a textbook's formulas still read, and sits under the strip's 344 DIPs of paper (`PDF_STRIP_MIN_CONTENT_W`),
/// so the narrowest card with the strip still pins. Chrome's PDF viewer hides its 300 px sidebar at a 500 px viewport,
/// leaving 200 for the pages; Peep's page is its subject (cohesion 11), so it keeps more.
pub const PDF_PINNED_MIN_PAGES_W: f32 = 320.0;
/// The tooltips of the list's pin, in the suite's sentence case.
/// The list's row while its entries are on the way, shown only once the read has taken
/// `PDF_CONTENTS_READING_AFTER_MS` (cohesion 1: work that usually finishes sooner shows no indicator), worded as the
/// folder and archive lists' rows are ("Reading folder…"); and its row when a read the button promised found none.
pub const PDF_CONTENTS_READING: &str = "Reading contents…";
pub const PDF_CONTENTS_READING_AFTER_MS: u64 = 300;
pub const PDF_CONTENTS_FAILED: &str = "Couldn't read the contents";
pub const PDF_CONTENTS_PIN_TIP: &str = "Pin Contents";
pub const PDF_CONTENTS_UNPIN_TIP: &str = "Unpin Contents";
/// The same, naming P, for a card that takes the keyboard while the list has it (P pins there), as File info's
/// tooltip names I (`preview_card::Action::tooltip`).
pub const PDF_CONTENTS_PIN_KEY_TIP: &str = "Pin Contents (P)";
pub const PDF_CONTENTS_UNPIN_KEY_TIP: &str = "Unpin Contents (P)";

/// The title row's action buttons (preview-card `actions.rs`), and the buttons the viewer draws to match them (the
/// Contents list's pin): a 24 DIP square, a comfortable target in the 36 DIP row, with the glyph on Segoe Fluent
/// Icons' native 16 DIP grid, and a hover and a pressed fill of white over whichever backdrop the card has.
pub const ACTION_SIZE: f32 = 24.0;
pub const ACTION_GLYPH_SIZE: f32 = 16.0;
pub const ACTION_HOVER_FILL: f32 = sill::button::ICON.hover as f32;
pub const ACTION_PRESSED_FILL: f32 = sill::button::ICON.pressed as f32;
/// Segoe Fluent Icons Pin (E718), the outline pin Windows uses for "keep on top": Keep on top's glyph, and the
/// Contents list's pin, accent-colored while on as the kept card's is.
pub const PIN_GLYPH: &str = "\u{E718}";

/// Fits the short header outcomes ("Couldn't open" and "Couldn't copy") at SMALL_SIZE, plus the existing inset.
pub const HEADER_NOTICE_W: f32 = 120.0;

pub const MEDIA_BODY_PRESSED: D2D1_COLOR_F = rgba(0xFFFFFF, 0.08);

// Existing Peep text and Markdown layout metrics, retained from the pre-polish drawing.
pub const GUTTER_PAD: f32 = 10.0;
/// The line-number gutter's minimum width in digits, so every file under 10,000 lines shares one text column and
/// stepping between a 332-line and a 1,592-line file doesn't shift the text (VS Code: `editor.lineNumbersMinChars`).
pub const MIN_GUTTER_DIGITS: usize = 4;
pub const CLIP_MIN_W: f32 = 320.0;
pub const MARKDOWN_LINE_FACTOR: f32 = 1.5;
pub const CODE_PAD: f32 = 12.0;
pub const TABLE_CELL_PAD_X: f32 = 10.0;
pub const TABLE_CELL_PAD_Y: f32 = 6.0;
pub const LIST_ITEM_GAP: f32 = 4.0;
pub const TASK_CHECK_SIZE: f32 = 14.0;
pub const MARKDOWN_IMAGE_MAX_H: f32 = 720.0;
/// The place an image holds, across the column, while its file is still being fetched and its size isn't known: less
/// than most photos and more than most badges, so either moves the text below it by little. Chosen, not measured.
pub const MARKDOWN_IMAGE_UNREAD_H: f32 = 160.0;
pub const TABLE_MIN_COLUMN_W: f32 = 48.0;
/// Existing natural-width measurement room for Markdown table cells before fitting the columns.
pub const TABLE_MEASURE_W: f32 = 10_000.0;

// Existing Peep Markdown drawing metrics moved out of layout code to keep its appearance centralized.
pub const MARKDOWN_MIN_COLUMN_W: f32 = 80.0;
pub const MARKDOWN_WIDTH_CHANGE_EPSILON: f32 = 0.5;
pub const MARKDOWN_SCROLL_EPSILON: f32 = 0.01;
pub const MARKDOWN_PAGE_SCROLL_INSET: f32 = 40.0;
pub const MARKDOWN_BASELINE_FACTOR: f32 = 0.78;
pub const INLINE_CODE_SIZE_FACTOR: f32 = 0.9;
/// DirectWrite requires a positive width and receives a finite maximum height.
pub const MIN_TEXT_LAYOUT_W: f32 = 1.0;
pub const MAX_MARKDOWN_LAYOUT_H: f32 = 1_000_000.0;
pub const MARKDOWN_RULE_W: f32 = 1.0;
pub const HEADING_GAP_EXTRA: f32 = 8.0;
pub const HEADING_RULE_GAP: f32 = 6.0;
pub const QUOTE_INDENT: f32 = 16.0;
pub const QUOTE_BLOCK_GAP: f32 = 8.0;
pub const QUOTE_BAR_W: f32 = 3.0;
pub const QUOTE_BAR_RADIUS: f32 = 1.5;
pub const RULE_GAP_BEFORE: f32 = 8.0;
pub const RULE_GAP_AFTER: f32 = 9.0;
pub const LIST_BASE_INDENT: f32 = 24.0;
pub const LIST_NUMBER_DIGIT_STEP: f32 = 8.0;
pub const LIST_NUMBER_GAP: f32 = 4.0;
pub const LIST_MARKER_GAP: f32 = 8.0;
pub const NESTED_LIST_BLOCK_GAP: f32 = 6.0;
pub const TASK_CHECK_RADIUS: f32 = 3.0;
pub const TASK_CHECK_OUTLINE_W: f32 = 1.2;
pub const TASK_CHECK_MARK_W: f32 = 1.8;
pub const TASK_CHECK_MARK_POINTS: [(f32, f32); 3] = [(3.5, 7.5), (6.0, 10.0), (10.5, 4.5)];
pub const CODE_INLINE_PAD_X: f32 = 3.0;
pub const CODE_INLINE_INSET_Y: f32 = 1.0;

/// Direct2D and WIC use this DPI baseline when converting DIPs to bitmap pixels.
pub const DIPS_PER_INCH: f32 = 96.0;

/// Existing header layout reserves at most one third on each side, leaving room for the title.
pub const HEADER_REGION_COUNT: f32 = 3.0;

// Zoom, shared by images and PDFs.
/// The most an image is enlarged: this many screen pixels per image pixel.
pub const IMAGE_MAX_ZOOM: f32 = 8.0;
/// Above this many screen pixels per image pixel an image is sampled nearest-neighbor, so its pixels stay square.
pub const IMAGE_PIXELATED_ABOVE: f32 = 2.0;
/// The checkerboard behind dark art on transparency (`backing.rs`): Apple's light-mode systemGray5 and systemGray4,
/// two close light grays so the art reads without the board drawing the eye, in squares of 8 DIPs, Photoshop's
/// default "medium" grid. Picked 2026-11-16, open to adjustment.
pub const BACKING_LIGHT: D2D1_COLOR_F = rgb(0xE5E5EA);
pub const BACKING_DARK: D2D1_COLOR_F = rgb(0xD1D1D6);
pub const BACKING_SQUARE: f32 = 8.0;
/// A PDF zooms from half of fit width up to four times fit width.
pub const PDF_ZOOM_MIN: f32 = 0.5;
pub const PDF_ZOOM_MAX: f32 = 4.0;
/// The zoom factor of one wheel notch or one Ctrl+= or Ctrl+- press.
pub const ZOOM_STEP: f32 = 1.25;
/// Zoom eases with a critically damped spring (no overshoot past the limits): the user zooms, so it is the user
/// tier's glide, the same spring as the lists' scrolling. The spring runs on the natural log of the zoom so each
/// doubling takes the same time.
pub const ZOOM_SPRING: SpringSpec = sill::motion::USER_GLIDE;
/// The zoom animation counts as settled within 0.2% of the target (in log units, which are ratios) and slower than
/// 0.05 per second.
pub const ZOOM_POSITION_TOLERANCE: f64 = 0.002;
pub const ZOOM_VELOCITY_TOLERANCE: f64 = 0.05;

// Find in text.
/// The find box: its size and its distance from the top-right corner of the content.
pub const FIND_W: f32 = 376.0;
pub const FIND_H: f32 = 32.0;
pub const FIND_MARGIN: f32 = 12.0;
pub const FIND_PAD_X: f32 = 10.0;
/// Room reserved at the box's right edge for "No matches" or "12345 of 50000+".
pub const FIND_COUNT_W: f32 = 100.0;
/// The previous and next arrows at the box's right end: each a square button this wide, inset from the box's edge,
/// with WinUI's control corner radius (`sill::shape::CONTROL_RADIUS`) and its 16 DIP glyph box drawn at 12
/// (Notepad's and VS Code's find arrows).
pub const FIND_ARROW_W: f32 = 28.0;
pub const FIND_ARROW_INSET: f32 = 2.0;
pub const FIND_ARROW_RADIUS: f32 = sill::shape::CONTROL_RADIUS;
pub const FIND_ARROW_GLYPH_SIZE: f32 = 12.0;
/// Segoe Fluent Icons Up E74A and Down E74B (Microsoft Learn, "Segoe Fluent Icons font"), the arrows Windows 11
/// Notepad's find box uses. Not the chevrons: ChevronUp and ChevronDown already mean fold and unfold on the card.
pub const FIND_PREVIOUS_GLYPH: &str = "\u{E74A}";
pub const FIND_NEXT_GLYPH: &str = "\u{E74B}";
/// An arrow's highlight: white at these opacities over the box, as the shared dropdown's rows use
/// (`sill::button::MENU_ROW`).
pub const FIND_ARROW_HOVER_ALPHA: f32 = sill::button::MENU_ROW.hover as f32;
pub const FIND_ARROW_PRESS_ALPHA: f32 = sill::button::MENU_ROW.pressed as f32;
pub const FIND_TEXT_SIZE: f32 = TITLE_SIZE;
/// The caret's width.
pub const FIND_CARET_W: f32 = 1.0;
/// Every match, and the current one, are shaded with the accent at these opacities. Text is drawn on top of the
/// shade, so the current one stays light enough to keep normal text above 6:1 contrast (a 0.6 shade measured 3.9:1),
/// and the others sit at well under half of it.
pub const FIND_MATCH_ALPHA: f32 = 0.14;
pub const FIND_CURRENT_ALPHA: f32 = 0.38;

// Archive tree: compact, read-only metadata columns using Peep's existing text palette.
pub const ARCHIVE_W: f32 = 820.0;
pub const ARCHIVE_H: f32 = 520.0;
pub const ARCHIVE_ROW_H: f32 = 28.0;
pub const ARCHIVE_HEADER_H: f32 = 32.0;
pub const ARCHIVE_NOTICE_H: f32 = 36.0;
pub const ARCHIVE_DATE_W: f32 = 80.0;
pub const ARCHIVE_SIZE_W: f32 = 84.0;
pub const ARCHIVE_COLUMN_GAP: f32 = 12.0;
pub const ARCHIVE_INDENT: f32 = 16.0;
pub const ARCHIVE_MAX_INDENT_SHARE: f32 = 0.4;

// Rows shared by the archive tree and the folder list, so the two read as one family.
pub const LIST_ICON_W: f32 = 24.0;
pub const LIST_FOLDER_GLYPH: &str = "\u{E8B7}";
pub const LIST_FILE_GLYPH: &str = "\u{E8A5}";
/// Shown where a size or date is unknown (a folder's size, a zeroed timestamp).
pub const UNKNOWN_VALUE: &str = "—";
/// List cards (archive, folder, table) shrink to fit short content but never below the fallback card's height.
pub const LIST_CARD_MIN_H: f32 = FALLBACK_H;

// Delimited-file grid: compact code-sized rows, capped so a single long cell cannot dominate the card.
pub const TABLE_ROW_H: f32 = 30.0;
pub const TABLE_COLUMN_MIN_W: f32 = 80.0;
pub const TABLE_COLUMN_MAX_W: f32 = 320.0;
pub const TABLE_RULE_W: f32 = 1.0;
pub const TABLE_PREVIEW_H: f32 = 620.0;

// Font specimens follow the conventional type-sample size ladder, in DIPs.
pub const FONT_SAMPLE_SIZES: [f32; 5] = [12.0, 18.0, 24.0, 36.0, 48.0];
pub const FONT_HEADING_SIZE: f32 = 28.0;
pub const FONT_GLYPH_SIZE: f32 = 24.0;
pub const FONT_PREVIEW_H: f32 = 620.0;
pub const FONT_SAMPLE_LABEL_W: f32 = 40.0;
// The glyph grid of a font without Latin letters (`font/grid.rs`): glyphs at 32 DIPs (twice the UI's 16-DIP
// icons, big enough to read an icon's detail) in 72 x 76 cells (eleven to a reading-width row) with the code point
// in hex under each, at most 256 of them. Picked 2026-11-16, open to adjustment.
pub const FONT_GRID_GLYPH_SIZE: f32 = 32.0;
pub const FONT_GRID_CELL_W: f32 = 72.0;
pub const FONT_GRID_CELL_H: f32 = 76.0;
pub const FONT_GRID_LABEL_H: f32 = 20.0;
/// The space kept clear around a glyph that has to shrink to fit its cell.
pub const FONT_GRID_INSET: f32 = 6.0;
pub const FONT_GRID_MAX_GLYPHS: usize = 256;

// Folder cards retain the existing icon block and reserve a stable summary slot above their list.
pub const FOLDER_W: f32 = 640.0;
pub const FOLDER_H: f32 = 620.0;
pub const FOLDER_FALLBACK_H: f32 = FALLBACK_H;
pub const FOLDER_PAD_X: f32 = TEXT_PAD;
pub const FOLDER_SUMMARY_H: f32 = 28.0;
pub const FOLDER_LIST_HEADER_H: f32 = 28.0;
pub const FOLDER_ROW_H: f32 = 28.0;
/// How long opening a folder waits for its first-level listing so the card is sized to it. A slower folder opens at
/// the full height and fills in (the card doesn't resize when content arrives). Same budget as an archive's read.
pub const FOLDER_LISTING_WAIT_MS: u64 = 250;
/// How long a developer preview (program, object file, Intel HEX) reads its file, and how long a program's first
/// frame waits for its signature, before it shows what it has. Same budget as an archive's read and a folder's
/// listing, so a slow disk or share costs the same here.
pub const DETAILS_READ_MS: u64 = 250;
/// The time budget a test of what a reader finds passes in place of the real one (`DETAILS_READ_MS`, the archive's
/// `READ_TIME`, the folder scan's `SCAN_TIME`, SQLite's worker budget), so a debug build on a machine loaded by
/// parallel gates still reads the whole sample. A minute is far past the slowest sample (Intel HEX's 16 MiB scan cap
/// takes seconds in a debug build) and short enough that a real hang still ends the run. Tests of a budget itself
/// pass `Duration::ZERO` or the real value instead.
#[cfg(test)]
pub const UNHURRIED: Duration = Duration::from_secs(60);
pub const FOLDER_SIZE_COL_W: f32 = 100.0;

// Details card (Windows programs, ELF and Mach-O, MSIX, Intel HEX): label and value facts, then lists, drawn in the
// archive list's look (same row heights, header, and indent).
pub const DETAILS_W: f32 = ARCHIVE_W;
pub const DETAILS_H: f32 = ARCHIVE_H;
pub const DETAILS_FACT_H: f32 = 26.0;
pub const DETAILS_LABEL_W: f32 = 112.0;
/// Space above and below the hairline that ends the facts.
pub const DETAILS_RULE_GAP: f32 = 8.0;
/// A right-aligned value column ("0x140001000" or "12.5 KB" fit in it with room to spare).
pub const DETAILS_COLUMN_W: f32 = 124.0;

// Hex view: one row is an offset, 16 bytes, and their ASCII.
pub const HEX_ROW_H: f32 = 20.0;
/// Gaps between the offset, hex, and ASCII columns, in monospace characters.
pub const HEX_COLUMN_GAP_CHARS: usize = 2;

// Syntax colors for formats shown as colored text outside the text viewer (Intel HEX records). They are the code
// theme's own colors (`CODE_THEME`, OneHalfDark): a test in `intel_hex.rs` checks each against the theme.
pub const SYNTAX_COMMENT: u32 = 0x5C6370;
pub const SYNTAX_NUMBER: u32 = 0xE5C07B;
pub const SYNTAX_KEYWORD: u32 = 0xC678DD;
pub const SYNTAX_STRING: u32 = 0x98C379;
pub const SYNTAX_FUNCTION: u32 = 0x61AFEF;
pub const SYNTAX_VARIABLE: u32 = 0xE06C75;
