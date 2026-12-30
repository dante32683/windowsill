//! Peep's viewer: draws a preview of one file with Direct2D.
//!
//! It knows nothing about Explorer, windows, or motion, so other apps can build it in. Peep uses it for
//! Space previews, and Stash's expand preview is meant to use it too. A host makes a [`Gfx`], opens a
//! file with [`open`], asks the content what size it wants with [`Content::fit`], and calls
//! [`Content::draw`] inside `BeginDraw`/`EndDraw` with the device context's DPI set to its monitor, so
//! every content draws in DIPs. Colors and sizes live in [`style`].

/// The interactions the viewers time (`sill::latency`); the card that draws them ends the measures.
pub mod timed {
    use sill::latency::Kind;
    /// A keystroke in the find box to the frame that highlights the first match (or shows there is none).
    pub const FIND: Kind = Kind::search("card.find");
}

mod apk;
mod archive;
mod axml;
mod backing;
mod bounded;
mod capped;
mod cert_api;
mod certificate;
mod codec;
pub mod cursor;
mod details;
mod facts;
mod fallback;
mod find;
mod folder;
mod font;
mod gfx;
mod hex;
mod image;
mod intel_hex;
mod keys;
mod kind;
mod latest;
mod list_find;
mod local_ref;
mod markdown;
mod media;
mod native;
mod package;
mod pdf;
pub mod pdf_outline;
pub mod pdf_pins;
mod pdf_place;
mod pdf_render;
mod pdf_sizes;
mod pe;
mod pointer;
mod scrollbar;
mod shared_file;
mod sheet;
mod signature;
mod sqlite;
mod sqlite_api;
mod waiting;
mod wheel;
mod zoom;
pub use scrollbar::Scrollbar;
pub use waiting::{Wait, needs_wait};
pub use wheel::{Slide, Span};
pub mod style;
mod svg;
mod table;
mod text;
mod travel;

pub use codec::has_video_decoder;
pub use fallback::{fit_middle, shell_icon_bitmap};
pub use gfx::{Gfx, Renderer, brush, bytes, focus_ring, rect, snapped, text as draw_text, wide};
pub use image::{decode_upright, fits_whole_decode};
use kind::*;
pub use kind::{is_audio, kind_of, looks_like_text};
pub use pdf_render::{PageImage as PdfPageImage, render_page as render_pdf_page};
pub use sheet::{SheetThumbs, sheet};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::{Win32::Graphics::Direct2D::ID2D1DeviceContext, core::Result};

/// Starts loading shared SVG fonts and activating the Store image codecs in the background. Hosts can call this at
/// startup before any preview.
pub fn warm_up() {
    svg::warm_up();
    image::warm_codecs();
}

/// Removes long-path media aliases left by processes that have ended. A long-running host should call this at
/// startup; media opens also call it so hosts that start only on demand still clean up.
pub fn sweep_stale_aliases() {
    shared_file::sweep_stale_aliases();
}

/// Waits for the background work of closed previews to finish. A host calls it once, just before its process
/// exits and after its last preview is dropped (`preview_card::shutdown` does it for the card hosts).
pub fn shutdown() {
    pdf_render::shutdown(Duration::from_millis(style::PDF_SHUTDOWN_WAIT_MS));
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    Svg,
    Pdf,
    Media,
    Markdown,
    Text,
    Archive,
    Folder,
    Table,
    Font,
    /// The hex view: any binary file with no better viewer.
    Hex,
    /// A Windows program or library: facts, version, signature, imports, and exports.
    Program,
    /// An ELF or Mach-O file: architecture, sections, and symbols.
    Object,
    /// An MSIX or APPX package or bundle: identity, capabilities, and files.
    Package,
    /// Intel HEX records, colored by field.
    IntelHex,
    /// A SQLite database: its tables, columns, and first rows.
    Sqlite,
    /// A certificate, a certificate list (PEM bundle, PKCS #7), or a PKCS #12 file: subject, issuer, validity.
    Certificate,
    /// An Android package: manifest facts, permissions, activities, and signing schemes.
    Apk,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    PageUp,
    PageDown,
    Home,
    End,
    PlayPause,
    SeekBackward,
    SeekForward,
    /// Mutes or unmutes media; the choice carries over to later media previews.
    ToggleMute,
    /// Ctrl+= and Ctrl+-: one step in or out around the center. Ctrl+0 returns to fit.
    ZoomIn,
    ZoomOut,
    ZoomFit,
}

/// A key press with the modifiers held, offered to the content before the host's own shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    /// The Windows virtual-key code.
    pub vk: u16,
    pub ctrl: bool,
    pub shift: bool,
    /// Windows' auto-repeat of a held key (`WM_KEYDOWN`'s previous-key-state bit). False where the host can't tell.
    pub repeat: bool,
}

impl Key {
    /// A press from a host that doesn't track auto-repeat (Scout's and Stash's forwarded keys): `repeat` is false.
    pub const fn new(vk: u16, ctrl: bool, shift: bool) -> Key {
        Key { vk, ctrl, shift, repeat: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// Nothing changed.
    None,
    /// The content changed and needs drawing again.
    Redraw,
    /// The user asked to open the file in its default app.
    Open,
}

/// Where a scrolling content is looking, so a reload of the same file can look at the same place. `scroll` is in
/// the content's own units (rows, DIPs); only the kind of content that gave it reads it back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewState {
    pub scroll: f32,
    /// The view was scrolled to the end of content that scrolls (a log being written): it follows the new end.
    pub at_end: bool,
}

/// Where one picture's pixels sit in the content area at the current zoom and pan: the rectangle `rect`
/// (left, top, right, bottom, in DIPs from the content's top-left corner) holds all `pixels` (width, height) of the
/// upright picture. `part` is 0 for an image and the page index (from 0) for a PDF page, whose `pixels` are its shown
/// size in points. The preview card's edit mode draws marks in image pixels (page points) through it
/// (`crates/preview-card/docs/canvas.md`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub part: u32,
    pub rect: [f32; 4],
    pub pixels: (u32, u32),
}

impl Placement {
    /// DIPs per image pixel. The picture keeps its shape, so the width alone says it.
    pub fn per_pixel(&self) -> f32 {
        (self.rect[2] - self.rect[0]) / self.pixels.0.max(1) as f32
    }

    /// Where image pixel (`x`, `y`) lands, in content DIPs.
    pub fn to_view(&self, x: f32, y: f32) -> (f32, f32) {
        (self.rect[0] + x * self.per_pixel(), self.rect[1] + y * self.per_pixel())
    }

    /// The image pixel under content point (`x`, `y`), which may lie outside the picture.
    pub fn to_image(&self, x: f32, y: f32) -> (f32, f32) {
        let k = self.per_pixel();
        if k <= 0.0 || !k.is_finite() {
            return (0.0, 0.0);
        }
        ((x - self.rect[0]) / k, (y - self.rect[1]) / k)
    }
}

/// One open preview. Sizes and positions are in DIPs, relative to the content's top-left corner.
pub trait Content {
    /// A file read is pending. The card skips file watching until it finishes.
    fn pending(&self) -> bool {
        false
    }
    /// Starts a pending file read, or asks work under way (a slow SVG's) to say when it is done. The host supplies a
    /// thread-safe wake callback; the viewer owns no window.
    fn start_loading(&mut self, _wake: Box<dyn FnOnce() + Send>) {}
    /// Replaces a waiting body, once its work is done, on the UI thread, outside BeginDraw/EndDraw.
    fn take_loaded(&mut self, _gfx: &Gfx) -> Option<Box<dyn Content>> {
        None
    }
    /// Whether a draw now would show the content as it should first appear. A host holds a card hidden (cloaked)
    /// while this is false and shows it once it turns true, drawing it first; a shown card stepping to content that
    /// isn't ready keeps drawing what it shows until it is (the suite's cohesion rules 1 and 4, `docs/design.md`).
    /// An image whose decode runs on a worker is the one that waits (`image.rs`, `HOLD_AT_MOST` bounds it).
    fn ready(&self) -> bool {
        true
    }
    /// Whether a decode for this content is still running on a worker, whatever `ready` says (which turns true once
    /// the host has held long enough). A host reading pictures ahead starts the next only when none is.
    fn decoding(&self) -> bool {
        false
    }
    /// Called on content waiting to replace what a card shows, before it is ever drawn, with the most room it may
    /// get (DIPs) and the scale: starts its slow work, so `ready` can turn true without a draw. The host calls it
    /// again each turn until it swaps the content in. A picture starts its decode and its stand-in lookup here.
    fn prepare(&mut self, _room: Size, _scale: f32) {}
    /// True while content on a software `Gfx` should be on the GPU; the host asks before each draw. The host
    /// makes a `Renderer::Hardware` context, moves its drawing surface onto it, and calls `take_loaded` with it.
    /// Two kinds ask. The stand-in a video gets on a software `Gfx` (`media::open`): video decodes and draws on the
    /// GPU, and `take_loaded` gives the player, or the icon card if the host could only pass the software context.
    /// And a large image once it is zoomed (`image.rs`), which stays itself and draws on whichever context it is
    /// given.
    fn needs_hardware(&self) -> bool {
        false
    }
    /// True for the stand-in a video gets on a software `Gfx`: `take_loaded` with a hardware context gives its
    /// player. A card stepping to it opens the player early on a hardware context, so the step can wait for its
    /// first frame (`ready`) before the card moves to that context and morphs.
    fn opens_on_hardware(&self) -> bool {
        false
    }
    /// The size this content wants, given the most room the host can give it. `scale` is pixels per DIP.
    fn fit(&self, room: Size, scale: f32) -> Size;
    /// Draws the whole content area, `size` DIPs, at the device context's current transform.
    fn draw(&mut self, gfx: &Gfx, dc: &ID2D1DeviceContext, size: Size) -> Result<()>;
    /// The wheel glide under way, for a host that can slide one drawing of the page under the view instead of
    /// asking for `draw` every frame (the preview card does, in its compositor, so the glide holds the screen's
    /// rate whatever the renderer). None when nothing glides, or when this content only draws whole views. While
    /// the host slides, it calls `draw_page` once for the stretch the glide crosses and `draw_overlay` each frame.
    fn slide(&self) -> Option<Slide> {
        None
    }
    /// Draws the page alone (what scrolls, without the scroll thumb or anything else that stays put) for `span`,
    /// in a view `size.w` wide: content at `span.top` is at the drawing's top. False when the page can't be drawn
    /// whole right now (work still pending); the host then draws with `draw` as usual and asks again later.
    fn draw_page(&mut self, _gfx: &Gfx, _dc: &ID2D1DeviceContext, _size: Size, _span: Span) -> Result<bool> {
        Ok(false)
    }
    /// Draws what stays put over the sliding page (the scroll thumb, a find box, a header row), leaving the rest
    /// clear, and advances the glide by a frame as `draw` does.
    fn draw_overlay(&mut self, _gfx: &Gfx, _dc: &ID2D1DeviceContext, _size: Size) -> Result<()> {
        Ok(())
    }
    /// Mouse wheel, in notches (positive scrolls up). Returns true if it needs drawing again.
    fn wheel(&mut self, _notches: f32, _size: Size) -> bool {
        false
    }
    /// Page Up, Page Down, Home, End, media keys, and zoom. Returns true if it needs drawing again.
    fn key(&mut self, _key: NavKey, _size: Size) -> bool {
        false
    }
    /// Offered every key press (on a host that has the keyboard) before the host's shortcuts, so content with a
    /// text field of its own (the text viewer's find box) can use keys such as Space, Esc, and Enter. None means
    /// the content did not use the key; Some(redraw) means it did, and says whether it needs drawing again.
    fn handle_key(&mut self, _key: Key, _size: Size) -> Option<bool> {
        None
    }
    /// A character typed (the host's WM_CHAR). Same answer as `handle_key`.
    fn type_char(&mut self, _ch: char, _size: Size) -> Option<bool> {
        None
    }
    /// A text field of the content's own (a find box) is open and takes typing, so the host's own field shows no
    /// caret meanwhile: only the control that has the keyboard draws one.
    fn has_text_field(&self) -> bool {
        false
    }
    /// A click the host delivers once the double-click time has passed, for a press `defer_click` asked to wait
    /// (so a double-click can toggle full screen instead). Every other click comes as `pointer_down` and
    /// `pointer_up`.
    fn click(&mut self, _x: f32, _y: f32, _size: Size) -> Click {
        Click::None
    }
    /// Begin a pointer press. True asks the host to capture the pointer and redraw.
    fn pointer_down(&mut self, _x: f32, _y: f32, _size: Size) -> bool {
        false
    }
    /// End a captured press; activate only when the release matches its original target.
    fn pointer_up(&mut self, _x: f32, _y: f32, _size: Size) -> Click {
        Click::None
    }
    /// Cancel a press after capture loss, closing, or a double-click.
    fn cancel_pointer(&mut self) -> bool {
        false
    }
    /// A link the user just activated (a Ctrl+click on a URL in text), taken once, for the host to open: the
    /// viewer owns no window, so the host opens it and says so if that fails (the preview card's title row).
    fn take_link(&mut self) -> Option<String> {
        None
    }
    /// Delay body clicks until the system double-click interval has elapsed.
    fn defer_click(&self, _x: f32, _y: f32, _size: Size) -> bool {
        false
    }
    /// Whether a double-click at this point may toggle the host's full-screen state.
    fn double_click(&self, _x: f32, _y: f32, _size: Size) -> bool {
        true
    }
    /// The pointer moved to (x, y), or left the content (None). Returns true if it needs drawing again.
    fn hover(&mut self, _at: Option<(f32, f32)>, _size: Size) -> bool {
        false
    }
    /// Ctrl went down or up (`ctrl`), or the host lost keyboard focus (`false`). Optional: a host that has the
    /// keyboard calls it so Ctrl+click links react while the pointer rests; a host without focus (Stash) may
    /// skip it, since `hover` and clicks read the key state themselves. Returns true if it needs drawing again.
    fn modifiers_changed(&mut self, _ctrl: bool) -> bool {
        false
    }
    /// When the content next changes on its own (a GIF frame, a playing video), if ever. `Instant::now()`
    /// means "draw again on the next turn".
    fn due(&self) -> Option<Instant> {
        None
    }
    /// Timing lines (open, first content, background work done) for the host to write to its log, handed over once.
    fn take_log(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// A short line of facts about the file for the card's title, such as `4032 × 3024`, `1:23`, `12 pages`, or
    /// `3 files, 4.2 MB`. None when there is nothing worth saying. It may change (a video's length arrives late,
    /// a folder's size is counted in the background); the host asks again after each draw.
    fn facts(&self) -> Option<String> {
        None
    }
    /// What kind of file this shows. A file that failed to preview is [`Kind::Other`], like the icon card.
    fn kind(&self) -> Kind {
        Kind::Other
    }
    /// Where the view is, for content that scrolls. None for the rest.
    fn view_state(&self) -> Option<ViewState> {
        None
    }
    /// Looks at the place a reloaded copy of this file was looking at.
    fn restore_view(&mut self, _state: ViewState) {}
    /// True once if the size it wants changed since the last `fit` (a video's size arrives after it opens).
    fn take_resize(&mut self) -> bool {
        false
    }
    /// The width (DIPs) of a side list the content lays at its left edge in a content area `size`: a PDF's Contents
    /// pinned beside the pages (`style::PDF_CONTENTS_DOCK_W`) where the pages keep their least room beside it, else
    /// 0 (a pinned list in a narrower area lies over the pages instead). `fit` includes it where it fits. The card
    /// adds it to a size the user gave this kind of content where it fits there, leaves it out of the size it
    /// remembers, and keeps the place of the rest (not of the list) where the user left the card.
    fn dock(&self, _size: Size) -> f32 {
        0.0
    }
    /// Once, how much that width changed since the last call (DIPs, positive when wider). The card widens or narrows
    /// by it on its left, so what lies right of it keeps its place on screen; where the screen has no room, the card
    /// moves right or, at the screen's width, the rest narrows (the content decides whether the list still fits).
    fn take_dock(&mut self) -> Option<f32> {
        None
    }
    /// A tooltip of the content's own where the pointer rests (the Contents list's pin, the find arrows, the play
    /// bar's buttons): the target's rectangle (left, top, right, bottom in content DIPs, in a content area `size`) and
    /// its words, which name the target's key only with `keys` (the card takes the keyboard). None elsewhere.
    fn tip(&self, _size: Size, _keys: bool) -> Option<([f32; 4], &'static str)> {
        None
    }
    /// How far an image is enlarged to fit its card, in screen pixels per image pixel. Peep keeps 1 (actual
    /// size); Stash raises it so its large preview is never smaller than its list's thumbnail. The user's own
    /// zoom (wheel, Ctrl+=) goes past this up to `style::IMAGE_MAX_ZOOM`.
    fn set_max_zoom(&mut self, _zoom: f32) {}
    /// The enlargement `set_max_zoom` set (1 when none was), so a reload or the end of an edit can give it back.
    fn max_zoom(&self) -> f32 {
        1.0
    }
    /// Draws enlarged pixels as squares (nearest neighbor) from exactly `style::IMAGE_PIXELATED_ABOVE` on, instead of
    /// only past it: the markup editor shows a small capture at a whole zoom of 2x or more so its pixels are easy to
    /// see and mark. Content that isn't a picture ignores it.
    fn set_crisp(&mut self, _crisp: bool) {}
    /// The name the host shows for this file, when it isn't the file's own (a Recycle Bin item's storage name is
    /// `$R…`). Content that labels the file with its name, such as the icon card, uses this one.
    fn set_name(&mut self, _name: &str) {}
    /// Where each picture's pixels sit in a content area of `size` DIPs, as of the last draw. Empty for content
    /// that isn't a picture; an image has one, and a PDF one per measured page in or next to the view.
    fn placements(&self, _size: Size) -> Vec<Placement> {
        Vec::new()
    }
    /// Stops moving on its own for an edit: an animated GIF shows its first frame alone, as `decode_upright`
    /// reads it, so the marks land on the pixels that are saved. True if something stopped (the host may reload
    /// the file to animate it again).
    fn hold_still(&mut self) -> bool {
        false
    }
    /// Shows only `window` of the picture (left, top, right, bottom in upright image pixels: a markup edit's
    /// applied crop), fitted as if it were the whole picture, or all of it again for None. `placements` still
    /// gives the whole picture's rect, reaching past the shown part, so marks map as before. Zoom and pan start
    /// over. True if what is shown changed (the host relayouts).
    fn set_window(&mut self, _window: Option<[f32; 4]>) -> bool {
        false
    }
    /// Turns the picture `quarters` quarter turns clockwise at once, as Rotate is about to save it, so the preview
    /// turns without waiting for the file to be written and read again. True if it turned (the host relayouts);
    /// content that can't turn says false, and the host reloads the saved file instead.
    fn turn(&mut self, _quarters: u8) -> bool {
        false
    }
    /// A video's or audio file's playback, for the card's trim mode (`preview-card/docs/trim.md`); else None.
    fn transport(&mut self) -> Option<&mut dyn Transport> {
        None
    }
}

/// The playback of a media preview, as the preview card's trim mode drives it: it seeks to the handles, plays the
/// kept range, and draws its own strip where the play bar was.
pub trait Transport {
    /// The length in seconds; 0 until the engine knows it.
    fn duration(&self) -> f64;
    /// Where playback is, in seconds.
    fn position(&self) -> f64;
    fn playing(&self) -> bool;
    /// Goes to `seconds` (clamped to the length), paused or playing as before; the frame there shows.
    fn seek(&mut self, seconds: f64);
    fn set_playing(&mut self, play: bool);
    /// Hides the play bar (trim mode draws its own strip below the picture) or shows it again.
    fn set_bar_hidden(&mut self, hidden: bool);
    /// Keeps a just-opened clip paused on its first frame (a preview autoplays); a save's reload calls it.
    fn stay_paused(&mut self);
    /// Lets go of the file for good, so a save can replace it (Windows won't rename an open file): the last frame
    /// stays drawn with its length and place, and nothing plays again. The host opens the file anew afterwards.
    fn release(&mut self);
    /// Whether the clip's picture is ready to show: a frame of it is drawn (at its start, after `stay_paused`).
    fn showing(&self) -> bool;
}

/// The content a viewer's refused file opens as, per [`after_refusal`].
fn text_or_hex(gfx: &Gfx, path: &Path) -> std::result::Result<Box<dyn Content>, PreviewError> {
    if after_refusal(path) == Kind::Text {
        text::Text::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from)
    } else {
        hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from)
    }
}

/// A failed preview keeps the icon card and its Open action, with a short explanation.
pub fn failed(gfx: &Gfx, path: &Path, reason: &str) -> Box<dyn Content> {
    Box::new(fallback::Fallback::with_reason(gfx, path, Some(reason)))
}

/// The icon card for content that opened but failed to draw: a picture's missing codec shows up only there, when its
/// pixels are read. `kind` is what the content was.
pub fn failed_draw(gfx: &Gfx, path: &Path, kind: Kind) -> Box<dyn Content> {
    let codec = (kind == Kind::Image).then(|| codec::missing(&gfx.wic, path)).flatten();
    failed(gfx, path, codec.unwrap_or(failure::DRAW))
}

/// Only failures with distinct user-visible treatment get a variant. Native decoder failures
/// keep the format's generic explanation; presentation text never controls error classification.
#[derive(Debug)]
pub(crate) enum PreviewError {
    Native(windows::core::Error),
    PdfProtected,
    PdfEmpty,
    /// The Store extension a picture needs is missing (`codec.rs`): the reason that names it.
    ImageCodec(&'static str),
    SvgBusy,
    SvgTimeout,
    SvgLarge,
}

impl From<windows::core::Error> for PreviewError {
    fn from(error: windows::core::Error) -> Self {
        Self::Native(error)
    }
}

impl From<std::io::Error> for PreviewError {
    fn from(error: std::io::Error) -> Self {
        Self::Native(error.into())
    }
}

impl PreviewError {
    fn reason(&self, kind: Kind) -> &'static str {
        match self {
            Self::PdfProtected => failure::PDF_PROTECTED,
            Self::PdfEmpty => failure::PDF_EMPTY,
            Self::ImageCodec(reason) => reason,
            Self::SvgBusy => failure::SVG_BUSY,
            Self::SvgTimeout => failure::SVG_TIMEOUT,
            Self::SvgLarge => failure::SVG_LARGE,
            // Preserve the decoder error for diagnostics, but use the format's generic explanation.
            Self::Native(_error) => match kind {
                Kind::Media => failure::MEDIA,
                Kind::Pdf => failure::PDF,
                Kind::Image => failure::IMAGE,
                Kind::Svg => failure::SVG,
                Kind::Text | Kind::Markdown | Kind::Table | Kind::Folder => failure::READ,
                Kind::Archive => "Couldn't read archive",
                Kind::Font => "Couldn't preview font",
                Kind::Hex
                | Kind::Program
                | Kind::Object
                | Kind::Package
                | Kind::IntelHex
                | Kind::Sqlite
                | Kind::Certificate
                | Kind::Apk => failure::READ,
                Kind::Other => unreachable!(),
            },
        }
    }
}

pub(crate) mod failure {
    pub const MEDIA: &str = "Couldn't play file";
    pub const PDF: &str = "Couldn't preview PDF";
    pub const IMAGE: &str = "Couldn't preview image";
    pub const SVG: &str = "Couldn't preview SVG";
    pub const DRAW: &str = "Couldn't show preview";
    pub const READ: &str = "Couldn't read file";
    pub const PDF_PROTECTED: &str = "Couldn't preview password-protected PDF";
    pub const PDF_EMPTY: &str = "Couldn't preview empty PDF";
    pub const SVG_BUSY: &str = "Couldn't preview SVG: another SVG is still loading";
    pub const SVG_TIMEOUT: &str = "Couldn't preview SVG: timed out";
    pub const SVG_LARGE: &str = "Couldn't preview SVG: size limit";
}

pub(crate) fn truncation_note(limit: usize) -> String {
    format!("Only the first {} of the file is shown.", gfx::bytes(limit as u64))
}

/// Opens a preview of `path`. It never fails: anything that can't be shown gets the icon card instead.
/// A host starts pending content with `Content::start_loading`, then replaces it via `Content::take_loaded`.
pub fn open(gfx: &Gfx, path: &Path) -> Box<dyn Content> {
    // The cursor the last content set isn't this one's.
    cursor::forget();
    if let Some(wait) = needs_wait(path) {
        return Box::new(waiting::Waiting::new(path, wait));
    }
    open_ready(gfx, path)
}

/// A still picture opened ahead of an arrow, so a card can show it the moment the arrow comes: its decode starts
/// now, at below-normal priority, at the width it fits `room` (DIPs, at `scale`) at. None for anything else, which
/// opens when it is shown: other kinds read or start players as they open, a file that must be waited for (cloud,
/// network) would be hydrated for a look no one asked for, and an animation decodes as it plays.
pub fn open_ahead(gfx: &Gfx, path: &Path, room: Size, scale: f32) -> Option<Box<dyn Content>> {
    if !reads_ahead(path) {
        return None;
    }
    image::Image::open_ahead(gfx, path, room, scale).map(|image| Box::new(image) as Box<dyn Content>)
}

/// Whether `path` may be read ahead (`open_ahead`): a picture file that needn't be waited for. A network path is
/// refused before anything touches the file system, so an unreachable share never stalls the caller's thread.
pub fn reads_ahead(path: &Path) -> bool {
    needs_wait(path).is_none() && kind_of(path) == Kind::Image
}

/// The worker has warmed the file: do not classify a network path as waiting again.
fn open_ready(gfx: &Gfx, path: &Path) -> Box<dyn Content> {
    let kind = kind_of(path);
    let attempt: std::result::Result<Box<dyn Content>, PreviewError> = match kind {
        Kind::Image => image::Image::open(gfx, path)
            .map(|c| Box::new(c) as Box<dyn Content>)
            .map_err(|error| codec::missing(&gfx.wic, path).map_or_else(|| PreviewError::from(error), PreviewError::ImageCodec)),
        Kind::Svg => svg::Svg::open(gfx, path),
        Kind::Pdf => pdf::open(gfx, path),
        Kind::Media => media::open(gfx, path).map_err(PreviewError::from),
        Kind::Markdown => {
            markdown::Markdown::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from)
        }
        Kind::Text => text::Text::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        Kind::Archive => match archive::Archive::open(gfx, path) {
            Ok(Some(archive)) => Ok(Box::new(archive) as Box<dyn Content>),
            // A 7z or RAR that tar.exe can't list: the plain icon card, with no error text.
            Ok(None) => return Box::new(fallback::Fallback::new(gfx, path)),
            Err(error) => Err(PreviewError::from(error)),
        },
        Kind::Folder => return Box::new(folder::Folder::open(gfx, path)),
        Kind::Font => font::Font::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        Kind::Table => match table::Table::open(gfx, path) {
            Ok(table) => return Box::new(table),
            Err(_) => text::Text::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        },
        // A program the parser can't read is still a file of bytes.
        Kind::Program => match pe::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        },
        // No readable manifest: a plain zip listing, and failing that, bytes.
        Kind::Package => match package::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => match archive::Archive::open(gfx, path) {
                Ok(Some(archive)) => Ok(Box::new(archive) as Box<dyn Content>),
                _ => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
            },
        },
        Kind::IntelHex => match intel_hex::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => text_or_hex(gfx, path),
        },
        Kind::Certificate => match certificate::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => text_or_hex(gfx, path),
        },
        // A database SQLite can't read in time is still a file of bytes.
        Kind::Sqlite => match sqlite::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        },
        // No readable manifest: a plain zip listing, and failing that, bytes.
        Kind::Apk => match apk::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => match archive::Archive::open(gfx, path) {
                Ok(Some(archive)) => Ok(Box::new(archive) as Box<dyn Content>),
                _ => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
            },
        },
        Kind::Object => match native::open(gfx, path) {
            Ok(details) => Ok(Box::new(details) as Box<dyn Content>),
            Err(_) => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        },
        Kind::Hex => hex::Hex::open(gfx, path).map(|c| Box::new(c) as Box<dyn Content>).map_err(PreviewError::from),
        Kind::Other => return Box::new(fallback::Fallback::new(gfx, path)),
    };
    match attempt {
        Ok(content) => content,
        Err(error) => failed(gfx, path, error.reason(kind)),
    }
}

/// Previews text held in memory, such as a clipboard clip, with the text viewer's look and no syntax colors.
/// Like [`open`], it never fails.
pub fn open_text(gfx: &Gfx, text: &str) -> Box<dyn Content> {
    match text::Text::in_memory(gfx, text) {
        Ok(t) => Box::new(t),
        Err(_) => failed(gfx, Path::new("Text"), "Couldn't preview text"),
    }
}

/// A frame interval for content that changes every display frame.
pub const EVERY_FRAME: Duration = Duration::from_millis(0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_sniffing_accepts_text_and_rejects_binary() {
        assert!(looks_like_text(b"fn main() {}\n"));
        assert!(looks_like_text("caf\u{e9} \u{2014} na\u{ef}ve".as_bytes()));
        assert!(looks_like_text(&[0xFF, 0xFE, b'h', 0, b'i', 0]));
        assert!(looks_like_text(&[0xFF, 0xFE, 0, 0, b'h', 0, 0, 0]));
        assert!(looks_like_text(&[0, 0, 0xFE, 0xFF, 0, 0, 0, b'h']));
        assert!(!looks_like_text(&[0x4D, 0x5A, 0x90, 0x00, 0x03]));
        // A UTF-8 character cut off by the 8 KB sample.
        let mut cut = "abc\u{2014}".as_bytes().to_vec();
        cut.pop();
        assert!(looks_like_text(&cut));
        assert!(looks_like_text(b"Windows-1252 caf\xe9 text with an accent"));
        // UTF-16 without a mark, little and big endian; UTF-32 and zero-filled data stay binary.
        assert!(looks_like_text(&[b'h', 0, b'i', 0, b'\n', 0]));
        assert!(looks_like_text(&[0, b'h', 0, b'i', 0, b'\n']));
        assert!(!looks_like_text(&[b'h', 0, 0, 0, b'i', 0, 0, 0]));
        assert!(!looks_like_text(&[0; 64]));
    }

    #[test]
    fn typescript_and_transport_stream_extensions_use_content_to_disambiguate() {
        let dir = std::env::temp_dir().join(format!("peep-type-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for extension in ["ts", "mts"] {
            let path = dir.join(format!("sample.{extension}"));
            std::fs::write(&path, b"export const value: number = 42;\n").unwrap();
            assert_eq!(kind_of(&path), Kind::Text);
            for prefix in [0, M2TS_PREFIX_BYTES] {
                let mut packets = vec![0; (TS_PACKET_BYTES + prefix) * TS_SNIFF_PACKETS];
                for i in 0..TS_SNIFF_PACKETS {
                    packets[prefix + i * (TS_PACKET_BYTES + prefix)] = TS_SYNC_BYTE;
                }
                std::fs::write(&path, &packets).unwrap();
                assert_eq!(kind_of(&path), Kind::Media);
                packets[prefix + (TS_PACKET_BYTES + prefix)] = 0;
                std::fs::write(&path, &packets).unwrap();
                assert_eq!(kind_of(&path), Kind::Text);
            }
            std::fs::write(&path, [TS_SYNC_BYTE, 0, 0]).unwrap();
            assert_eq!(kind_of(&path), Kind::Text);
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn transport_sniff_rejects_empty_short_and_misaligned_samples() {
        assert!(!transport_stream(&[]));
        assert!(!transport_stream(b"export const grid = 188;"));
        for prefix in [0, M2TS_PREFIX_BYTES] {
            let stride = TS_PACKET_BYTES + prefix;
            let mut data = vec![0; TS_SNIFF_BYTES];
            for i in 0..TS_SNIFF_PACKETS {
                data[prefix + i * stride] = TS_SYNC_BYTE;
            }
            let last_sync = prefix + (TS_SNIFF_PACKETS - 1) * stride;
            assert!(!transport_stream(&data[..last_sync]));
            assert!(transport_stream(&data[..=last_sync]));
            data.rotate_right(1);
            assert!(!transport_stream(&data));
        }
    }

    #[test]
    fn preview_error_kind_controls_the_explanation() {
        let native = PreviewError::from(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, failure::PDF_PROTECTED));
        assert_eq!(native.reason(Kind::Pdf), failure::PDF);
        for (error, kind, reason) in [
            (PreviewError::PdfProtected, Kind::Pdf, failure::PDF_PROTECTED),
            (PreviewError::PdfEmpty, Kind::Pdf, failure::PDF_EMPTY),
            (PreviewError::SvgBusy, Kind::Svg, failure::SVG_BUSY),
            (PreviewError::SvgTimeout, Kind::Svg, failure::SVG_TIMEOUT),
            (PreviewError::SvgLarge, Kind::Svg, failure::SVG_LARGE),
        ] {
            assert_eq!(error.reason(kind), reason);
        }
    }

    #[test]
    fn truncation_notice_uses_the_actual_limit() {
        assert!(truncation_note(2 * 1024 * 1024).contains("2.0 MB"));
        assert!(truncation_note(512).contains("512 bytes"));
    }

    #[test]
    fn kinds_come_from_the_extension() {
        assert_eq!(kind_of(Path::new("a/photo.HEIC")), Kind::Image);
        assert_eq!(kind_of(Path::new("a/clip.mp4")), Kind::Media);
        assert_eq!(kind_of(Path::new("a/notes.md")), Kind::Markdown);
        assert_eq!(kind_of(Path::new("a/paper.pdf")), Kind::Pdf);
        assert_eq!(kind_of(Path::new("a/logo.svg")), Kind::Svg);
        assert_eq!(kind_of(Path::new("a/logo.svgz")), Kind::Svg);
        assert_eq!(kind_of(Path::new("a/report.docx")), Kind::Other);
        // Office and OpenDocument files stay on the icon card, as they did before the hex view.
        for name in ["a.docm", "a.xlsm", "a.xlsb", "a.pptm", "a.dotx", "a.xltx", "a.potx", "a.ods", "a.odp", "a.odg"] {
            assert_eq!(kind_of(Path::new(name)), Kind::Other, "{name}");
        }
        for name in ["a/drawing.vsdx", "a/notes.one", "a/data.accdb"] {
            assert_eq!(kind_of(Path::new(name)), Kind::Other, "{name}");
        }
        assert_eq!(kind_of(Path::new("a/firmware.bin")), Kind::Hex);
        assert_eq!(kind_of(Path::new("a/data.sqlite")), Kind::Hex);
        for (name, kind) in [("a/app.apk", Kind::Apk), ("a/site.pem", Kind::Certificate), ("a/ca.crt", Kind::Certificate)] {
            assert_eq!(kind_of(Path::new(name)), kind, "{name}");
        }
        for name in ["a/x.cer", "a/x.der", "a/x.p7b", "a/x.p7s", "a/x.pfx", "a/x.P12"] {
            assert_eq!(kind_of(Path::new(name)), Kind::Certificate, "{name}");
        }
        for (name, kind) in [
            ("a/setup.EXE", Kind::Program),
            ("a/driver.sys", Kind::Program),
            ("a/strings.mui", Kind::Program),
            ("a/libc.so", Kind::Object),
            ("a/main.o", Kind::Object),
            ("a/app.msix", Kind::Package),
            ("a/set.appxbundle", Kind::Package),
            ("a/firmware.hex", Kind::IntelHex),
            ("a/blink.ihx", Kind::IntelHex),
        ] {
            assert_eq!(kind_of(Path::new(name)), kind, "{name}");
        }
        assert!(is_audio(Path::new("song.flac")));
        assert!(!is_audio(Path::new("clip.mp4")));
    }

    /// Files with no known extension are told apart by their first bytes: text, ELF and Mach-O, else the hex view.
    #[test]
    fn unknown_extensions_are_sniffed() {
        let dir = std::env::temp_dir().join(format!("peep-sniff-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes, kind) in [
            ("README", &b"plain words\n"[..], Kind::Text),
            ("ls", b"\x7fELF\x02\x01\x01\0\0\0\0\0", Kind::Object),
            ("libc.so.6", b"\x7fELF\x02\x01\x01\0\0\0\0\0", Kind::Object),
            ("tool", &[0xCF, 0xFA, 0xED, 0xFE, 7, 0, 0, 1], Kind::Object),
            ("Thing.class", &[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52], Kind::Hex),
            ("Thing", &[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52], Kind::Hex),
            ("blob", &[0, 1, 2, 3, 0xFF], Kind::Hex),
            ("empty", &[], Kind::Text),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(kind_of(&path), kind, "{name}");
            std::fs::remove_file(path).unwrap();
        }
        // A file that can't be read at all still gets the hex view's own error.
        assert_eq!(kind_of(&dir.join("missing")), Kind::Hex);
        std::fs::remove_dir(dir).unwrap();
    }

    /// A `.hex` file that isn't Intel HEX opens as text only when it is text. A binary one (firmware blobs are often
    /// named `.hex`) used to reach the icon card by sniffing, and must not be drawn as garbled text.
    #[test]
    fn a_hex_file_that_is_not_intel_hex_follows_its_content() {
        let dir = std::env::temp_dir().join(format!("peep-after-hex-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes, kind) in [
            ("dump.hex", &b"00 11 22 33\n44 55 66 77\n"[..], Kind::Text),
            ("blob.hex", &[0x00, 0x9F, 0xFF, 0x10, 0x00][..], Kind::Hex),
            ("elf.hex", b"\x7fELF\x02\x01\x01\0\0\0\0\0", Kind::Hex),
            ("empty.hex", b"", Kind::Text),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(kind_of(&path), Kind::IntelHex, "{name}");
            assert_eq!(after_refusal(&path), kind, "{name}");
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    /// A database extension is a database only by its first bytes: a `.db` of anything else (Thumbs.db) is hex as it
    /// was, and a text file named `.sqlite3` is text.
    #[test]
    fn database_extensions_need_the_sqlite_header() {
        let dir = std::env::temp_dir().join(format!("peep-sqlite-kind-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut real = sqlite::MAGIC.to_vec();
        real.extend([0u8; 84]);
        let almost = &sqlite::MAGIC[..15];
        for (name, bytes, kind) in [
            ("a.sqlite", real.clone(), Kind::Sqlite),
            ("a.sqlite3", real.clone(), Kind::Sqlite),
            ("a.DB", real.clone(), Kind::Sqlite),
            ("b.db", b"Thumbs data \x00\x01".to_vec(), Kind::Hex),
            ("b.sqlite", almost.to_vec(), Kind::Hex),
            ("b.sqlite3", b"just notes about sqlite\n".to_vec(), Kind::Text),
            ("c.db", Vec::new(), Kind::Hex),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(kind_of(&path), kind, "{name}");
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    /// `.pub`, `.dot`, `.pot`, and `.msg` are Office files and also plain text elsewhere (an SSH key, a Graphviz
    /// graph): the content decides.
    #[test]
    fn office_extensions_that_text_files_also_use_follow_their_content() {
        let dir = std::env::temp_dir().join(format!("peep-office-text-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for extension in ICON_CARD_IF_BINARY {
            let path = dir.join(format!("sample.{extension}"));
            std::fs::write(&path, b"ssh-ed25519 AAAAC3 key\n").unwrap();
            assert_eq!(kind_of(&path), Kind::Text, "{extension} with text");
            std::fs::write(&path, [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0x00]).unwrap();
            assert_eq!(kind_of(&path), Kind::Other, "{extension} with a compound file");
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn metadata_viewers_claim_their_extensions_before_binary_or_text_sniffing() {
        for extension in ARCHIVE {
            assert_eq!(kind_of(Path::new(&format!("sample.{extension}"))), Kind::Archive);
            assert!(!BINARY.contains(extension));
        }
        assert_eq!(kind_of(Path::new("sample.tar.gz")), Kind::Archive);
        for extension in TABLE {
            assert_eq!(kind_of(Path::new(&format!("sample.{extension}"))), Kind::Table);
        }
        for extension in APK.iter().chain(CERTIFICATE) {
            assert!(!BINARY.contains(extension), "{extension}");
        }
        for extension in FONT {
            assert_eq!(kind_of(Path::new(&format!("sample.{extension}"))), Kind::Font);
            assert!(!BINARY.contains(extension));
        }
        assert_eq!(kind_of(Path::new("sample.rar")), Kind::Archive);
        assert_eq!(kind_of(Path::new("sample.7z")), Kind::Archive);
        assert_eq!(kind_of(Path::new("sample.woff2")), Kind::Other);
        assert_eq!(kind_of(&std::env::temp_dir()), Kind::Folder);
    }
}
