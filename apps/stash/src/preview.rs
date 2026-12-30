//! Stash's side of the expand preview: a glass card beside the panel that shows the selected entry with Peep's
//! viewer, on the side with more room (the panel moves aside to make room, as Scout's popup does), or centered on
//! the work area when no side has room. The card itself (windows, motion, drawing, input, and placement) is the
//! shared `preview-card` crate, which Peep and Scout use too. It never takes the keyboard: the panel keeps its
//! search box and hands the card the keys it takes (`App::preview_takes`, through `preview_card::deck::offer_key`).

use crate::{
    app::{self, Event},
    icons,
    store::{self, Body},
    style::Palette,
};
use peep_viewer::{Content, Gfx, Size};
use preview_card::{
    Action, ActionSet, Card, Config, Look, Subject,
    drag::DragOut,
    place::{self, Beside, Layout, Monitor, Spacing},
    sizes::{self, CardSizes},
};
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        UI::WindowsAndMessaging::WM_APP,
    },
    core::Result,
};

/// Private host message after the preview commit, beside the panel's WM_APP + 10 reveal.
pub const WM_PREVIEW_REVEAL: u32 = WM_APP + 11;

/// Stash's spacing around the card, in DIPs: 12 from the panel and the screen's sides and 40 from its top and
/// bottom (the margin Stash's preview always had), at most 1100 by 800 (its old maximum), and not worth showing
/// narrower than 240 beside the panel.
const SPACING: Spacing =
    Spacing { gap: 12.0, side_margin: 12.0, vertical_margin: 40.0, max_room: Size { w: 1100.0, h: 800.0 }, min_width: 240.0 };
/// Clear space around a card centered on the work area, in DIPs.
const CENTERED_MARGIN: f32 = 40.0;

/// What Stash remembers about the entry a card shows.
pub struct Shown {
    pub id: u64,
    /// The file behind the card, for its Open button; None for text.
    pub path: Option<PathBuf>,
}

/// Stash's card.
pub type Preview = Card<Shown>;

/// The title row's actions Stash offers (`preview-card/docs/actions.md`): the window actions, File info for a clip
/// that is a file, Copy text, which only reads the clip's image, Markup, whose Save on an image clip adds the
/// marked-up picture as a new entry (`Edits::Handoff`) and on a copied file saves over that file, as in Peep, and
/// Trim, which shows only for a video or audio clip, always a copied file (`preview-card/docs/trim.md`).
/// Convert will be the existing Paste as; Rotate on a clip is open work.
pub const ACTIONS: ActionSet =
    ActionSet::of(&[Action::Markup, Action::CopyText, Action::KeepOnTop, Action::Open, Action::Info, Action::Trim]);

/// Where the card goes for a panel at `panel` (screen pixels): beside it, or None when neither side has room.
pub fn beside(panel: RECT) -> Beside {
    let center = POINT { x: (panel.left + panel.right) / 2, y: (panel.top + panel.bottom) / 2 };
    let Monitor { monitor, work, scale } = Monitor::at(center);
    Beside { monitor, work, host: panel, scale, spacing: SPACING, chosen: None }
}

/// The card centered on the work area of the panel's monitor: the fallback when no side has room.
pub fn centered(panel: RECT) -> Layout {
    let center = POINT { x: (panel.left + panel.right) / 2, y: (panel.top + panel.bottom) / 2 };
    place::centered(Monitor::at(center), CENTERED_MARGIN, SPACING.max_room)
}

/// The settings key holding the card sizes, camelCase like the rest of Stash's file.
const CARD_SIZES: &str = "cardSizes";

/// The card sizes the user gave each kind of entry, from Stash's settings file.
fn card_sizes() -> CardSizes {
    crate::config::settings_path().map(|path| sizes::read(&path, CARD_SIZES)).unwrap_or_default()
}

/// Builds an entry's content with the card's graphics context; it may borrow the entry (a text clip).
type Make<'a> = Box<dyn FnOnce(&Gfx) -> Box<dyn Content> + 'a>;

/// What the card shows for `body`, the tag Stash keeps for it, and how to build its content. None for what can't be
/// previewed (an image whose file is gone, files none of which exist).
fn subject<'a>(id: u64, body: &'a Body, dir: &Path) -> Option<(Subject, Shown, Make<'a>)> {
    match body {
        Body::Text { text, .. } => Some((
            Subject { name: "Text".into(), ..Subject::default() },
            Shown { id, path: None },
            Box::new(move |gfx| peep_viewer::open_text(gfx, text)),
        )),
        Body::Image { hash, width, height } => {
            let path = store::image_path(dir, *hash);
            if !path.exists() {
                return None;
            }
            // The image is stored under its hash; a drag hands out a copy with a name a person can read.
            let drag = DragOut::CopyOf { file: path.clone(), name: format!("Image {width}x{height}.png") };
            // The file is Stash's own copy of the clip: a markup edit comes back as a new entry, never over it.
            let subject = Subject {
                name: "Image".into(),
                file: Some(path.clone()),
                drag: Some(drag),
                edits: preview_card::Edits::Handoff,
                ..Subject::default()
            };
            let open = path.clone();
            Some((subject, Shown { id, path: Some(path) }, Box::new(move |gfx| peep_viewer::open(gfx, &open))))
        }
        Body::Files { paths } => {
            // A network path isn't checked here (a dead share would block the UI thread, `filecheck`); the card's own
            // load reports a file that turns out to be gone.
            let path = paths.iter().find(|p| icons::is_remote(p) || p.exists())?.clone();
            // The entry is a copy of the clipboard, not the live file, so the card doesn't follow changes on disk.
            let subject = Subject { watch: false, ..Subject::file(&path) };
            let open = path.clone();
            Some((subject, Shown { id, path: Some(path) }, Box::new(move |gfx| peep_viewer::open(gfx, &open))))
        }
    }
}

/// Builds the content with the list's image zoom: the list draws small images up to 2x, so the expanded view may
/// too, or it would come out smaller than its thumbnail.
fn zoomed(make: Make<'_>) -> impl FnOnce(&Gfx) -> Box<dyn Content> + '_ {
    move |gfx| {
        let mut content = make(gfx);
        content.set_max_zoom(crate::rows::MAX_IMAGE_ZOOM);
        content
    }
}

/// Builds the preview of `body`, hidden, at `layout`, and posts `WM_PREVIEW_REVEAL` to `host` once its first frame
/// has committed. Returns None for what can't be previewed.
pub fn open(host: HWND, id: u64, body: &Body, dir: &Path, layout: Layout) -> Result<Option<Preview>> {
    let Some((subject, shown, make)) = subject(id, body, dir) else { return Ok(None) };
    let palette = Palette::from(&sill::palette::read_accent_ladder()?);
    let config = Config {
        reveal: Some((host, WM_PREVIEW_REVEAL)),
        look: Look::glass(palette.tint, palette.rim),
        activates: false,
        full_screen: false,
        app_name: Some("Stash"),
        sizes: card_sizes(),
        // The app saves it, so its settings watch knows the write is its own (`Event::CardSized`).
        sized: Box::new(|slot, size| app::push(Event::CardSized(slot, size))),
        around_drag: Box::new(|_| {}),
        keep_device: None,
        input: Box::new(|input| app::push(Event::Card(input))),
        actions: ACTIONS,
        log: app::log,
    };
    Card::open(config, layout, subject, shown, zoomed(make)).map(Some)
}

/// Shows `body` in the open card, morphing it to the new entry's size; `layout` is where the panel is now. Returns
/// false for what can't be previewed.
pub fn step(card: &mut Preview, id: u64, body: &Body, dir: &Path, layout: Layout) -> Result<bool> {
    let Some((subject, shown, make)) = subject(id, body, dir) else { return Ok(false) };
    card.set_content(subject, shown, Some(layout), zoomed(make))?;
    Ok(true)
}

/// Saves a card size the user chose in Stash's settings file, or forgets it (None: they reset the size).
pub fn save_size(slot: sizes::SizeSlot, size: Option<(f32, f32)>) -> std::io::Result<()> {
    let path = crate::config::settings_path().ok_or_else(|| std::io::Error::other("APPDATA is not set"))?;
    sizes::save(&path, CARD_SIZES, slot, size)
}
