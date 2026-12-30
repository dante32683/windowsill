//! The card itself: one preview at a time, in one pair of windows that stays for the whole preview while the content
//! changes under it. It builds hidden, shows once its first frame is drawn, morphs when the content steps, reloads
//! when its file changes on disk, and closes into the row or file it came from. Pointer handling is in `pointer.rs`.

use crate::{
    Config, Look, Subject,
    actions::{ActionSet, Strip},
    frame::{self, Edges},
    geometry::{Outline, Px},
    motion,
    place::{Layout, Monitor},
    pointer::{Grab, GrabKind},
    sizes::CardSizes,
    spare,
    title::TitleRow,
    tree::Tree,
    watch::{self, Change, Watch},
    window::{self, PendingWindow, Receiver, Zones},
};
use peep_viewer::{Content, Gfx, Renderer, Size, brush, rect, style};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Direct2D::{Common::D2D1_COLOR_F, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ROUNDED_RECT, ID2D1DeviceContext},
        System::WinRT::Composition::ICompositionDrawingSurfaceInterop,
        UI::WindowsAndMessaging::{PostMessageW, WM_NULL},
    },
    core::{Interface, PCWSTR, Result, w},
};
use windows_numerics::Matrix3x2;

mod ahead;
mod arrive;
mod hardware;
mod layout;
mod reveal;
mod step;

/// Said in the facts slot when the file has been deleted or moved away while its preview is open.
const MISSING_FILE: &str = "Couldn't find this file";
/// The tooltip over the title icon of a file that drags out. A drop copies the file (`drag::drag` offers only a
/// copy), which the icon alone doesn't say.
pub(crate) const DRAG_TIP: &str = "Drag to copy the file";
/// The window class of the card's tooltip (`sill::tip`).
pub(crate) const TIP_CLASS: PCWSTR = w!("PreviewCardTip");
/// A frame that takes this long is logged: three refreshes of a 60 Hz screen, enough to see as a stutter. It catches
/// work inside the draw call (decoding, uploading a large bitmap), not a slow software zoom: both renderers return
/// before the pixels are made (0 to 1 ms per frame while the software zoom dropped half its frames), so count frames
/// over a gesture for that (`docs/performance.md`).
const SLOW_FRAME: Duration = Duration::from_millis(50);
/// Slow frames are logged at most this often, so a stuttering zoom doesn't fill the log.
const SLOW_FRAME_LOG_GAP: Duration = Duration::from_secs(1);
/// The card's rim and the title row's separator are one physical pixel, whatever the scale.
const HAIRLINE_PIXELS: f32 = 1.0;

/// Each card needs its own reveal identity, even when the host shows the same entry again.
static NEXT_REVEAL: AtomicU64 = AtomicU64::new(1);

/// A preview card. `tag` is the host's own record of what it shows. Build it with `Card::open`, show it, change its
/// content with `set_content`, and drop it once `close` has played (`has_closed`).
pub struct Card<T> {
    pub tag: T,
    /// The token the reveal message carries (`Config::reveal`).
    pub reveal_token: u64,
    pub shown: bool,
    /// Shown but cloaked until the content's first complete frame (`card/reveal.rs`).
    cloaked_until_ready: Option<Instant>,
    /// A step whose content isn't ready yet; the card shows what it showed until then (`card/step.rs`).
    next: Option<step::Next>,
    /// Pictures beside this one, read ahead for the next arrow (`card/ahead.rs`).
    ahead: ahead::Ahead,
    pub(crate) hwnd: HWND,
    pub(crate) render: HWND,
    /// The tooltip over the title icon of a file that drags out, while it shows (`pointer.rs`, `update_tip`).
    pub(crate) tip: Option<sill::tip::Tip>,
    /// The words the tooltip shows, so it can be reworded when its target's change under a still pointer (Play
    /// becomes Pause, or Pause Play when a clip ends).
    pub(crate) tip_words: &'static str,
    /// Since when the pointer has rested on the title icon of a file that drags out.
    pub(crate) tip_rest: Option<Instant>,
    /// The target a press landed on: its tooltip stays away until the pointer leaves it (`pointer.rs`).
    pub(crate) tip_spent: Option<crate::geometry::Px>,
    /// The passing message under the name while it shows (`flash.rs`).
    pub(crate) flash: Option<crate::flash::Flash>,
    pub(crate) tree: Tree,
    pub(crate) gfx: Gfx,
    pub(crate) content: Box<dyn Content>,
    pub(crate) subject: Subject,
    pub(crate) title: TitleRow,
    /// The title row's action buttons (`strip.rs`).
    pub(crate) strip: Strip,
    /// The open file facts flyout (`info.rs`), if any; a new subject closes it.
    pub(crate) info: Option<crate::info::Info>,
    /// The flyout just closed, while it fades out (`Card::close_info`); it takes no input.
    pub(crate) info_closing: Option<crate::info::Info>,
    /// The job a worker is doing to the file, if one is (`jobs.rs`).
    pub(crate) work: Option<crate::jobs::Work>,
    /// The markup edit under way, while the card is the editor (`edit.rs`).
    pub(crate) editing: Option<Box<crate::edit::Editing>>,
    /// A markup Save also puts the saved picture on the clipboard (`set_copy_on_save`, Glimpse).
    pub(crate) copy_on_save: bool,
    /// Leaving edit mode for good (Close, Esc, a Save that landed) asks the host to close the card instead of showing
    /// the file again (`set_close_after_edit`, Glimpse), and whether it has asked (`close_requested`).
    pub(crate) close_after_edit: bool,
    pub(crate) close_requested: bool,
    pub(crate) copy_after_job: Option<crate::clipboard::LaterCopy>, // A Ctrl+C waits for the job under way.
    pub(crate) trimming: Option<Box<crate::trim_mode::Trimming>>,   // Trim mode, while on (`trim_mode.rs`).
    pub(crate) reloaded: crate::reload::Reloaded,                   // What a reload of the file in place keeps (`reload.rs`).
    pub(crate) keep: Option<crate::frame::Keep>,                    // What the next layout holds still (`Card::keeping`).
    pub(crate) fold: crate::fold::Fold,                             // A kept card folded to its title row (`fold.rs`).
    /// What jobs changed that the host keeps a record of, until it takes it (`take_news`).
    pub(crate) news: Vec<crate::jobs::News>,
    /// The file the last job wrote, until the host takes it (`take_written`).
    pub(crate) written: Option<std::path::PathBuf>,
    /// The saves this card made to its file since it opened on it, newest last: all its Undo reaches (`jobs.rs`,
    /// `Undoable`). Cleared by a new subject and by an outside change to the file.
    pub(crate) saves: Vec<crate::own_saves::Save>,
    /// The actions the host offers; the strip shows those the subject allows.
    pub(crate) actions: ActionSet,
    /// The card takes the keyboard when it is in front (`Config::activates`): its strip then has a focus ring.
    pub(crate) activates: bool,
    /// The keyboard was used on the card since its last press (`note_keyboard`): the index sheet's grid shows its focus
    /// ring only then, as WinUI shows focus visuals only for keyboard navigation (`FocusVisualKind`).
    pub(crate) keyed: bool,
    pub(crate) look: Look,
    pub(crate) full_screen: bool,
    pub(crate) app_name: Option<&'static str>,
    pub(crate) sizes: CardSizes,
    pub(crate) sized: crate::SizeSink,
    pub(crate) around_drag: Box<dyn Fn(bool)>,
    pub(crate) keep_device: Option<Duration>,
    pub(crate) log: fn(&str),
    pub(crate) layout: Layout,
    /// What the render window covers (`window::desktop`), whose corner the card's drawing is placed from.
    pub(crate) desktop: RECT,
    /// Where the user left the card's center (moved or resized it), if they did; later layouts keep to it on a card
    /// that moves.
    pub(crate) anchor: Option<(i32, i32)>,
    /// How many pixels the card widened on its left for the content's pinned side list, which unpinning takes back
    /// exactly (`redock`): less than the list's width where the work area clamped it, 0 where it didn't fit. None
    /// when there is no width without the list to go back to (a fitted size, or the user resized the pinned card):
    /// unpinning then takes the list's width, keeping the rest in place.
    pub(crate) list_gain: Option<i32>,
    pub(crate) grab: Option<Grab>,
    pub(crate) watch: Option<Watch>,
    /// The file is gone from disk: the card keeps its last content and says so in the facts slot.
    pub(crate) missing: bool,
    /// The card at rest, in screen pixels.
    pub(crate) rect: Px,
    pub(crate) full: bool,
    pub(crate) animate: bool,
    /// When the running motion ends; the card takes no grabs until then.
    pub(crate) settle_at: Option<Instant>,
    /// The motion last started, so the next one can start from where this one has the card.
    pub(crate) moving: Option<motion::Running>,
    /// When the picture the card last replaced has faded out, while it is still fading (`Tree::begin_crossfade`).
    pub(crate) fading_until: Option<Instant>,
    /// The kind of content last laid out, which decides whether the next picture fades in or swaps
    /// (`motion::Change`). None before the first layout.
    pub(crate) drawn_kind: Option<peep_viewer::Kind>,
    pub(crate) close_at: Option<Instant>,
    /// The rectangle (screen pixels) the first show grows out of.
    pub(crate) grow_from: Option<RECT>,
    pub(crate) pressed: Option<(i32, i32)>,
    pub(crate) pending_click: Option<((f32, f32), Instant)>,
    pub(crate) reusable_gfx: bool,
    /// Making a GPU device failed once, or its first frame did, so the card stays on the software renderer and doesn't
    /// ask again.
    no_hardware: bool,
    /// The context the card drew on before its last move (`move_to`), kept until a frame draws on the new one, so a
    /// failed first frame moves the card back instead of failing it (`settle_move`).
    pub(crate) moved_from: Option<Gfx>,
    /// When a slow frame was last logged (`SLOW_FRAME_LOG_GAP`).
    slow_frame_logged: Option<Instant>,
    /// A viewer failure can replace its content once. Never recursively retry a failed icon card.
    pub(crate) using_draw_fallback: bool,
    /// Refitting must wait until the active drawing session has ended.
    pub(crate) recovery_refit: bool,
    /// Read by the input window's procedure through a raw pointer, so it is dropped after the windows (see `Drop`).
    /// `set_input` replaces the sink inside the box, whose address the window keeps.
    pub(crate) receiver: Box<Receiver>,
}

impl<T> Drop for Card<T> {
    fn drop(&mut self) {
        self.remember_view();
        // A card dropped while it edits (its host quitting) keeps the marks as a copy.
        self.rescue_edit();
        window::clear_zones(self.hwnd);
        // The windows go before `receiver`, which the input window reads.
        window::destroy(self.hwnd);
        window::destroy(self.render);
        // Only a GPU device is worth keeping: a software one is made in a few milliseconds.
        if let Some(keep) = self.keep_device
            && self.reusable_gfx
            && self.gfx.renderer == Renderer::Hardware
        {
            spare::keep(self.gfx.d3d.clone(), Instant::now() + keep);
        }
    }
}

impl<T> Card<T> {
    /// Builds the card for `subject`, drawn but hidden. With `Config::reveal` it posts the reveal message once the
    /// first frame has committed; without one, show it right away (it stays invisible until its motion starts).
    /// `make` builds the content with the card's graphics context.
    pub fn open(
        config: Config,
        layout: Layout,
        subject: Subject,
        tag: T,
        make: impl FnOnce(&Gfx) -> Box<dyn Content>,
    ) -> Result<Card<T>> {
        let Config {
            reveal,
            look,
            activates,
            full_screen,
            app_name,
            sizes,
            sized,
            around_drag,
            keep_device,
            input,
            actions,
            log,
        } = config;
        let mut gfx = spare::take_gfx(Renderer::for_popup())?;
        // The file's stamp is taken before it is read, so a write during the read shows up at the first look.
        let stamp = subject.watched().filter(|file| peep_viewer::needs_wait(file).is_none()).map(watch::stamp_of);
        let opening = Instant::now();
        let mut content = make(&gfx);
        if content.needs_hardware() {
            // A video or a large photo: the card is built on the GPU from the start, so nothing has to move later. A
            // photo with no GPU device kept opens in software instead while a worker makes one, and moves once it
            // lands (`spare::start_warming`).
            if gfx.renderer != Renderer::Hardware
                && !keep_device.is_some_and(|keep| hardware::warms_first(content.as_ref(), keep))
            {
                match spare::take_gfx(Renderer::Hardware) {
                    Ok(hardware) => gfx = hardware,
                    Err(error) => log(&format!("card {}: no GPU device: {error}", subject.name)),
                }
            }
            if let Some(loaded) = content.take_loaded(&gfx) {
                content = loaded;
            }
        }
        let opened = Instant::now();
        let desktop = window::desktop();
        let render = PendingWindow(window::create_render_window(desktop)?);
        let home = Monitor { monitor: layout.monitor, work: layout.work, scale: layout.scale };
        let receiver = Box::new(Receiver { sink: input, home: home.into() });
        let pending = PendingWindow(window::create_input_window(&receiver, render.0, activates)?);
        let tree = Tree::new(render.0, &gfx, look.backdrop, layout.scale)?;
        let mut title = TitleRow::new(&gfx)?;
        title.set(&gfx, &subject.name, subject.file.as_deref(), &subject.counter, subject.drag.is_some());
        let mut card = Card {
            tag,
            reveal_token: NEXT_REVEAL.fetch_add(1, Ordering::Relaxed),
            shown: false,
            cloaked_until_ready: None,
            next: None,
            ahead: Default::default(),
            hwnd: pending.release(),
            render: render.release(),
            tip: None,
            tip_words: "",
            tip_rest: None,
            tip_spent: None,
            flash: None,
            tree,
            gfx,
            content,
            watch: stamp.map(|stamp| Watch::new(stamp, opened)),
            subject,
            title,
            strip: Strip::default(),
            work: None,
            editing: None,
            copy_on_save: false,
            close_after_edit: false,
            close_requested: false,
            copy_after_job: None,
            trimming: None,
            reloaded: Default::default(),
            keep: None,
            fold: crate::fold::Fold::default(),
            news: Vec::new(),
            written: None,
            saves: Vec::new(),
            actions,
            activates,
            keyed: false,
            look,
            full_screen,
            app_name,
            sizes,
            sized,
            around_drag,
            keep_device,
            log,
            layout,
            desktop,
            anchor: None,
            list_gain: None,
            grab: None,
            missing: false,
            rect: Px::default(),
            full: false,
            animate: sill::motion::animations_enabled(),
            settle_at: None,
            moving: None,
            fading_until: None,
            drawn_kind: None,
            close_at: None,
            grow_from: None,
            pressed: None,
            pending_click: None,
            reusable_gfx: true,
            no_hardware: false,
            moved_from: None,
            slow_frame_logged: None,
            info: None,
            info_closing: None,
            using_draw_fallback: false,
            recovery_refit: false,
            receiver,
        };
        card.recall_view();
        card.start_loading();
        card.refresh_actions();
        (card.rect, card.list_gain) = card.windowed_rect();
        card.tree.resize_surface(card.rect)?;
        card.place()?;
        card.redraw()?;
        card.name_window();
        log(&format!(
            "card {}: open {:.0} ms, fit and draw {:.0} ms",
            card.title.name(),
            (opened - opening).as_secs_f64() * 1000.0,
            opened.elapsed().as_secs_f64() * 1000.0
        ));
        card.log_content_notes();
        if let Some((host, message)) = reveal {
            card.request_reveal(host, message);
        }
        Ok(card)
    }

    /// Posts `message` (with the reveal token) to `host` once the compositor has the first frame, or after
    /// `sill::commit::WAIT_LIMIT`, so a completion that never comes can't leave the card hidden. The host's thread
    /// runs the card and a message loop that dispatches everything, which the limit's thread timer needs.
    fn request_reveal(&self, host: HWND, message: u32) {
        // The handle crosses to the compositor's callback as a number, since HWND isn't Send.
        let host = host.0 as isize;
        let token = self.reveal_token;
        let log = self.log;
        sill::commit::after(&self.tree.compositor, move |commit| {
            if let Some(note) = commit.note("card") {
                log(&note);
            }
            post_reveal(host, message, token);
        });
    }

    /// The input window: the card's own window for focus, ownership, and foreground checks.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// The file the card shows, if it shows one: the one stepped to while its content gets ready (`card/step.rs`).
    pub fn file(&self) -> Option<&std::path::Path> {
        self.next.as_ref().map_or(&self.subject, |next| &next.subject).file.as_deref()
    }

    /// The viewer knows only a wake callback. Window ownership and message dispatch stay in the card.
    pub(crate) fn start_loading(&mut self) {
        self.content.start_loading(wake_of(self.hwnd));
    }

    /// Keeps the card above `owner` (Scout's popup asking Peep for a preview).
    pub fn set_owner(&self, owner: HWND) -> Result<()> {
        window::set_owner(self.render, owner)
    }

    /// Makes the first show grow out of `icon` (screen pixels) instead of scaling up around its center.
    pub fn grow_from(&mut self, icon: Option<RECT>) {
        self.grow_from = icon;
    }

    /// Starts the close motion toward `to` (screen pixels) and returns when it ends.
    /// A card closed while it edits keeps its unsaved marks as `<stem> (markup).png` beside the file (`rescue_edit`).
    pub fn close(&mut self, to: Option<RECT>) -> Result<Instant> {
        self.remember_view();
        self.rescue_edit();
        self.pending_click = None;
        self.pressed = None;
        self.grab = None;
        self.forget_tip();
        self.fade_flash();
        window::clear_zones(self.hwnd);
        // Keys and clicks during the close motion go elsewhere: the keyboard back to the app under the card, clicks
        // to what is under it (a kept card, the host, the desktop).
        window::retire_input(self.hwnd);
        self.content.cancel_pointer();
        // A card closed while still cloaked plays its close unseen.
        self.cloaked_until_ready = None;
        self.next = None;
        let to = if self.full { None } else { to };
        let from = self.outline_now();
        // A dismissed wait must disappear within a frame; Windows may keep hydrating on the worker.
        let animate = self.animate && !self.content.pending();
        let running = motion::close(&self.tree, self.rect, self.desktop, from, to, animate)?;
        let end = Instant::now() + running.map_or(Duration::ZERO, |r| r.duration());
        self.moving = running;
        self.close_at = Some(end);
        Ok(end)
    }

    pub fn has_closed(&self) -> bool {
        self.close_at.is_some_and(|end| end <= Instant::now())
    }

    /// How long until the close motion ends, once it has started.
    pub fn close_wait(&self) -> Option<Duration> {
        self.close_at.map(|end| end.saturating_duration_since(Instant::now()))
    }

    /// Marks `running` as the motion under way (none: the card settled at once), so grabs wait for it to end and the
    /// next motion starts from it.
    fn settling(&mut self, running: Option<motion::Running>) {
        self.settle_at = running.map(|r| Instant::now() + r.duration() + motion::SETTLE);
        self.moving = running;
        self.publish_zones();
    }

    /// Where the card's outline is drawn now: partway through the motion under way, or at rest on `rect`.
    fn outline_now(&self) -> Outline {
        let now = Instant::now();
        match self.moving {
            Some(running) if running.runs_at(now) => running.at(now),
            _ => Outline::of(self.rect),
        }
    }

    /// Shows another subject in the same card: the content changes, and the card morphs to the size and place the
    /// new content wants.
    /// `layout` replaces the card's layout when the host window it sits beside has changed.
    pub fn set_content(
        &mut self,
        subject: Subject,
        tag: T,
        layout: Option<Layout>,
        make: impl FnOnce(&Gfx) -> Box<dyn Content>,
    ) -> Result<()> {
        if let Some(layout) = layout {
            self.layout = layout;
        }
        // The host's record moves on at once, so it doesn't ask again for the step it just made.
        self.tag = tag;
        let stamp = subject.watched().filter(|file| peep_viewer::needs_wait(file).is_none()).map(watch::stamp_of);
        let opening = Instant::now();
        let mut content = match self.take_ahead(subject.file.as_deref()) {
            Some(read) => {
                // As `peep_viewer::open` does: the cursor the last content set isn't this one's.
                peep_viewer::cursor::forget();
                read
            }
            None => make(&self.gfx),
        };
        let device = self.open_on_hardware_early(&mut content);
        if self.holds_step(content.as_mut()) {
            self.next = Some(step::Next { subject, content, stamp, since: opening, device });
            return Ok(());
        }
        self.next = None;
        self.use_device(device, &mut content, &subject);
        self.swap_in(subject, content, stamp, opening)
    }

    /// Puts stepped-to content in the card and lays it out, with the step's morph when the card is on screen.
    fn swap_in(
        &mut self,
        subject: Subject,
        content: Box<dyn Content>,
        stamp: Option<Option<watch::Stamp>>,
        opening: Instant,
    ) -> Result<()> {
        self.pending_click = None;
        self.pressed = None;
        self.finish_grab();
        self.using_draw_fallback = false;
        self.recovery_refit = false;
        self.remember_view();
        // A result tip belongs to the file it spoke of: it ends when the content changes.
        self.fade_flash();
        // The subject goes in first: `use_hardware_if_needed` logs and names late-loaded content from it, and the
        // title row still holds the previous file's name until `title.set` below.
        // The same file again (a host adopting a converted file's new name) keeps the card's saves.
        if subject.file != self.subject.file {
            self.saves.clear();
        }
        self.subject = subject;
        self.drop_info();
        self.trimming = None;
        self.reloaded = Default::default();
        // The stepped-to file is in: the next frame answers the arrow (`timed::STEP`).
        sill::latency::ready(crate::timed::STEP);
        self.content = content;
        self.recall_view();
        self.content.set_name(&self.subject.name);
        self.use_hardware_if_needed();
        self.start_loading();
        let opened = Instant::now();
        let grip = self.subject.drag.is_some();
        self.title.set(&self.gfx, &self.subject.name, self.subject.file.as_deref(), &self.subject.counter, grip);
        self.refresh_actions();
        self.watch = stamp.map(|stamp| Watch::new(stamp, opened));
        self.missing = false;
        self.name_window();
        let relaid = self.relayout_for(true);
        (self.log)(&format!(
            "card {}: open {:.0} ms, fit and draw {:.0} ms",
            self.title.name(),
            (opened - opening).as_secs_f64() * 1000.0,
            opened.elapsed().as_secs_f64() * 1000.0
        ));
        self.log_content_notes();
        relaid
    }

    /// Whether the pointer is dragging or resizing the card now. A host waits for the grab to end before it moves
    /// the window the card sits beside.
    pub fn grabbing(&self) -> bool {
        self.grab.is_some()
    }

    /// Where the card rests on screen, in pixels (Peep places a new card beside a kept one, `place::free_beside`).
    pub fn screen_rect(&self) -> RECT {
        self.rect.rect()
    }

    /// The card's width as laid out, in pixels. A host reads it to see how much room the content actually took.
    pub fn width_px(&self) -> i32 {
        self.rect.w
    }

    /// Moves the card to a new layout (the host window it sits beside moved) without reloading its content. The
    /// card keeps its size when the layout's room is the same, and morphs to its new place.
    pub fn set_layout(&mut self, layout: Layout) -> Result<()> {
        self.layout = layout;
        self.relayout()
    }

    /// Releases the card from its host's window (a kept card once the host has hidden): it moves by its title row,
    /// to any monitor, and resizes from every edge, from now on. The card stays exactly where it
    /// is, at its size (`Layout::freed`), and later layouts (a reload) keep to its middle as after a move by hand.
    /// Does nothing for a card that is free already (Peep's), and cannot be undone: a host's later `set_layout`
    /// would dock it again, so hosts call it only on kept cards.
    pub fn free_layout(&mut self) -> Result<()> {
        if self.layout.is_free() {
            return Ok(());
        }
        self.layout = self.layout.freed(self.rect.rect());
        self.anchor = Some(self.anchor_of(self.rect));
        // The resize zones around the card grow to every edge.
        self.place()
    }

    /// A persistent notice in the title row's left slot ("Copying", "Couldn't copy"): a failure stays until the next
    /// action, so it is never missed. It never shifts the name or content. Successes the card can't show pass as a
    /// tip instead (`flash`).
    pub fn set_notice(&mut self, notice: &str) -> Result<()> {
        self.title.notice = notice.to_owned();
        self.redraw()
    }

    /// F or a double-click: fills the monitor, or goes back. Does nothing on a card without full screen.
    pub fn toggle_full(&mut self) -> Result<()> {
        if !self.full_screen {
            return Ok(());
        }
        if self.fold.folded() {
            // A folded card unfolds first; full screen is one more F (or double-click) away.
            return self.toggle_fold();
        }
        self.finish_grab();
        let was_full = self.full;
        self.full = !was_full;
        let result = self.relayout();
        if result.is_err() {
            // `relayout` put the old rectangle back; the flag follows it. The place is best effort: the error
            // below is the one reported.
            self.full = was_full;
            let _ = self.place();
        }
        result
    }

    /// Writes the timing lines the content has collected (PDF and Markdown report their first content and their
    /// background work finishing), so the log shows what the first frame cost and when the rest arrived.
    pub(crate) fn log_content_notes(&mut self) {
        for line in self.content.take_log() {
            (self.log)(&format!("content {}: {line}", self.title.name()));
        }
    }

    /// The input window's title: "<name> - <app>" for screen readers and the host's smoke test.
    pub(crate) fn name_window(&self) {
        let Some(app) = self.app_name else { return };
        if let Err(error) = window::set_title(self.hwnd, &format!("{} - {app}", self.title.name())) {
            (self.log)(&format!("card: couldn't set the window title: {error}"));
        }
    }

    /// The content's room, in DIPs: the card less the title row, and less trim mode's strip while it is on.
    pub(crate) fn content_size(&self) -> Size {
        self.content_size_of(self.rect.w, self.rect.h)
    }

    /// The content's room, as `content_size`, in a card `w` by `h` pixels.
    pub(crate) fn content_size_of(&self, w: i32, h: i32) -> Size {
        let h = (h as f32 / self.layout.scale - style::HEADER_H - self.trim_strip_h()).max(1.0);
        Size { w: w as f32 / self.layout.scale, h }
    }

    pub(crate) fn bounds(&self) -> Px {
        Px::of(self.layout.bounds)
    }

    /// Puts the card at `rect`: the composition tree, the input window, and the resize zones.
    pub(crate) fn place(&self) -> Result<()> {
        self.tree.place(self.rect, self.desktop, self.full, self.layout.scale)?;
        self.receiver.home.set(self.home());
        let edges = self.resize_edges();
        window::place_input(self.hwnd, edges.grow(self.rect, frame::grab_out(self.layout.scale)))?;
        self.publish_zones();
        Ok(())
    }

    /// The edges the pointer may resize now: none in full screen.
    pub(crate) fn resize_edges(&self) -> Edges {
        if self.full || self.fold.folded() { Edges::NONE } else { self.layout.resize }
    }

    /// Tells the window procedure where the resize zones are. Call after anything that moves the card or changes
    /// whether it can be resized (a motion ending, full screen, a grab starting or ending).
    pub(crate) fn publish_zones(&self) {
        let grabbing = match self.grab {
            Some(Grab { kind: GrabKind::Resize(edges), .. }) => Some(edges),
            _ => None,
        };
        let settled = self.settle_at.is_none();
        let resize = if settled { self.resize_edges() } else { Edges::NONE };
        let icon = if settled { self.drag_handle() } else { None };
        window::publish_zones(Zones {
            hwnd: self.hwnd.0 as isize,
            card: self.rect,
            scale: self.layout.scale,
            resize,
            grabbing,
            icon,
        });
    }

    /// Where the pointer grabs the file to drag it out (the title icon and its grip dots), in screen pixels. None
    /// when the subject doesn't drag out.
    pub(crate) fn drag_handle(&self) -> Option<Px> {
        self.subject.drag.as_ref()?;
        let s = self.layout.scale;
        let (left, top, right, bottom) = self.title.layout(self.rect.w as f32 / s).icon_target()?;
        let px = |dips: f32| (dips * s).round() as i32;
        Some(Px { x: self.rect.x + px(left), y: self.rect.y + px(top), w: px(right) - px(left), h: px(bottom) - px(top) })
    }

    /// Called every turn of the host's loop (or on its timer): delivers a deferred click, follows a grab, ends a
    /// motion, looks at the file, and redraws content that changes by itself. Returns when it next needs a turn.
    pub fn tick(&mut self) -> Result<Option<Instant>> {
        let now = Instant::now();
        if self.close_at.is_none() {
            self.step_when_ready()?;
            self.reload_when_ready()?;
            self.finish_work()?;
            self.work_notice(now)?;
            self.follow_encoders()?;
            self.take_info()?;
            self.trim_tick()?;
            self.pdf_check_tick()?;
            self.move_when_device_lands()?;
            self.read_ahead_when_idle();
        }
        if self.close_at.is_none()
            && arrive::take_arrived(&mut self.content, &self.gfx, &self.subject.name, || wake_of(self.hwnd))
        {
            // A file that had to be waited for (cloud, network) can turn out to be a video.
            self.use_hardware_if_needed();
            // A watch already on the file (a slow SVG's) keeps its stamp, so a write during the load still shows up.
            if self.watch.is_none() {
                self.watch = self
                    .subject
                    .watched()
                    .filter(|file| peep_viewer::needs_wait(file) != Some(peep_viewer::Wait::Network))
                    .map(|file| Watch::new(watch::stamp_of(file), now));
            }
            let reopened = std::mem::take(&mut self.reloaded.loading);
            // A file that had to be waited for opens at the place it was left too (a reload keeps its own place).
            if !reopened {
                self.recall_view();
            }
            self.relayout_for(!reopened)?;
        }
        if let Some((point, at)) = self.pending_click
            && now >= at
        {
            self.pending_click = None;
            let size = self.content_size();
            if self.content.click(point.0, point.1, size) == peep_viewer::Click::Redraw {
                self.redraw()?;
            }
        }
        self.apply_grab()?;
        self.show_tip_if_due(now);
        self.drop_faded_flash(now);
        if self.fading_until.is_some_and(|at| now >= at) {
            self.fading_until = None;
            self.tree.release_outgoing()?;
        }
        if self.settle_at.is_some_and(|at| now >= at) {
            self.settle_at = None;
            self.publish_zones();
            self.finish_collapse()?;
        }
        // Looked at between drags, at most once a second, and not while editing or trimming (saves check stamps).
        if self.grab.is_none()
            && self.editing.is_none()
            && self.trimming.is_none()
            && !self.content.pending()
            && let Some(watch) = self.watch.as_mut()
            && let Some(file) = self.subject.file.as_deref()
        {
            match watch.poll(now, || watch::stamp_of(file)) {
                Change::None => {}
                // Someone else changed the file: the card's saves are no longer the newest steps in its journal.
                Change::Gone => {
                    self.forget_saves("the file is gone");
                    self.missing = true;
                    self.redraw()?;
                }
                Change::Reload => {
                    self.forget_saves("the file changed");
                    self.reload()?;
                }
            }
        }
        if let Some(by) = self.content.take_dock() {
            self.redock(by)?;
        } else if self.content.take_resize() {
            self.relayout()?;
        } else if self.edit_dirty() || self.content.due().is_some_and(|due| due <= Instant::now()) || self.held_done() {
            self.redraw()?;
        }
        let fading = self.fade_turn(now)?;
        self.log_content_notes();
        self.reveal_when_ready()?;
        let looks = self.watch.as_ref().filter(|_| self.grab.is_none() && !self.content.pending()).map(Watch::due);
        let turns = [
            self.settle_at,
            self.fading_until,
            self.content.due(),
            self.next.as_ref().and_then(|next| next.content.due()),
            self.reload_due(),
            self.pending_click.map(|(_, at)| at),
            looks,
            self.tip_due(),
            self.flash_due(),
            self.held_due(),
            self.ahead_due(),
            spare::warm_due(),
            self.work.as_ref().and_then(|work| work.notice_due()),
            self.info.as_ref().and_then(crate::info::Info::due),
            fading,
        ];
        Ok(turns.into_iter().flatten().min())
    }

    /// The facts for the title row: the content's own, or the news that its file is gone.
    fn facts_text(&self) -> Option<String> {
        if self.missing { Some(MISSING_FILE.to_owned()) } else { self.content.facts() }
    }

    /// Draws the card. A fact that arrives while the content draws (a video's length) is in the row at once: the
    /// card is drawn again when the facts changed.
    fn draw_current(&mut self) -> Result<()> {
        self.title.facts = self.facts_text();
        self.sync_page()?;
        self.draw_frame()?;
        // The content's glide stepped in that draw: the page goes where it is now. If it ended there, the page has
        // arrived, and the whole view is drawn in its place.
        if self.tree.sliding() {
            if self.content.slide().is_some() {
                self.place_page()?;
            } else {
                self.tree.end_page()?;
                self.draw_frame()?;
            }
        }
        let latest = self.facts_text();
        if latest != self.title.facts {
            self.title.facts = latest;
            self.draw_frame()?;
        }
        Ok(())
    }

    pub fn redraw(&mut self) -> Result<()> {
        // A large image asks for the GPU once it is zoomed.
        self.use_hardware_if_needed();
        let started = Instant::now();
        // Fold's collapse lays out the full card until its morph ends (`fold::Fold::drawn_rect`).
        let resting = self.fold.drawn_rect(self.rect).map(|drawn| std::mem::replace(&mut self.rect, drawn));
        let mut result = self.draw_current();
        if let Some(resting) = resting {
            self.rect = resting;
        }
        result = self.settle_move(result);
        let took = started.elapsed();
        if result.is_ok() {
            sill::latency::frame();
        }
        if took >= SLOW_FRAME && self.slow_frame_logged.is_none_or(|at| started >= at + SLOW_FRAME_LOG_GAP) {
            self.slow_frame_logged = Some(started);
            (self.log)(&format!(
                "card {}: slow frame, {:.0} ms ({:?} renderer)",
                self.title.name(),
                took.as_secs_f64() * 1000.0,
                self.gfx.renderer
            ));
        }
        if result.is_ok() && std::mem::take(&mut self.recovery_refit) {
            // The failed viewer may have been smaller than the icon card. EndDraw has completed, so it is now safe to
            // resize the surface and redraw.
            result = self.relayout();
        }
        if result.is_err() {
            // A failed composition or device must not be handed to the next card through the spare.
            self.reusable_gfx = false;
        }
        result
    }

    fn draw_frame(&mut self) -> Result<()> {
        // SAFETY: BeginDraw and EndDraw bracket the drawing on this thread; EndDraw runs even when drawing fails.
        unsafe {
            let interop: ICompositionDrawingSurfaceInterop = self.tree.surface().cast()?;
            let mut offset = POINT::default();
            let dc: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            let drawn = self.paint(&dc, offset);
            let ended = interop.EndDraw();
            drawn?;
            ended?;
        }
        self.tree.mark_drawn();
        Ok(())
    }

    fn paint(&mut self, dc: &ID2D1DeviceContext, offset: POINT) -> Result<()> {
        let s = self.layout.scale;
        let (w, h) = (self.rect.w as f32 / s, self.rect.h as f32 / s);
        let hairline = HAIRLINE_PIXELS / s;
        // SAFETY: drawing calls on the device context of the open drawing session.
        let base = crate::session::begin(dc, offset, s);
        unsafe {
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            if let Some(header) = self.look.header {
                dc.FillRectangle(&rect(0.0, 0.0, w, style::HEADER_H), &brush(dc, header)?);
            }
            dc.FillRectangle(&rect(0.0, style::HEADER_H - hairline, w, style::HEADER_H), &brush(dc, self.look.rim)?);
            if !self.paint_edit_row(dc, w)? && !self.paint_trim_row(dc, w)? {
                self.title.draw(&self.gfx, dc, w, s, self.log)?;
                self.strip.info_open = self.info.is_some();
                self.strip.draw(&self.gfx, dc, w)?;
            }
            let area = self.content_size();
            let content_transform = Matrix3x2::translation(0.0, style::HEADER_H) * base;
            dc.SetTransform(&content_transform);
            dc.PushAxisAlignedClip(&rect(0.0, 0.0, area.w, area.h), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            // While a page slides under this picture, only what stays put over it is drawn here.
            let content_drawn = if self.tree.sliding() {
                self.content.draw_overlay(&self.gfx, dc, area)
            } else {
                self.content.draw(&self.gfx, dc, area)
            };
            let drawn = match content_drawn {
                Ok(()) => Ok(()),
                // The first frame after a move to another device fails back to that move instead (`settle_move`).
                Err(error) if !self.using_draw_fallback && self.moved_from.is_none() && self.subject.file.is_some() => {
                    let file = self.subject.file.clone().unwrap_or_default();
                    (self.log)(&format!("draw {}: {error}; using the icon card", file.display()));
                    self.pressed = None;
                    self.pending_click = None;
                    self.content = peep_viewer::failed_draw(&self.gfx, &file, self.content.kind());
                    self.content.set_name(&self.subject.name);
                    self.using_draw_fallback = true;
                    // Replace any partial content already painted before the viewer failed (Clear keeps to the clip).
                    dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                    let recovered = self.content.draw(&self.gfx, dc, area);
                    self.recovery_refit = recovered.is_ok();
                    recovered
                }
                Err(error) => Err(error),
            };
            let drawn = drawn.and_then(|()| self.paint_held(dc, area)).and_then(|()| self.paint_marks(dc, &content_transform));
            dc.PopAxisAlignedClip();
            dc.SetTransform(&base);
            self.paint_trim_strip(dc, w, h)?;
            for info in self.info_closing.iter().chain(&self.info) {
                info.draw(dc, w, self.title.facts.as_deref())?;
            }
            self.paint_edit_flyout(dc, w)?;
            if !self.full {
                let half = hairline / 2.0;
                let radius = sill::shape::WINDOW_RADIUS;
                let edge = D2D1_ROUNDED_RECT {
                    rect: rect(half, half, w - half, h - half),
                    radiusX: radius - half,
                    radiusY: radius - half,
                };
                dc.DrawRoundedRectangle(&edge, &brush(dc, self.look.rim)?, hairline, None);
            }
            drawn
        }
    }
}
/// Posts the reveal `message` carrying `token` to the host window `host` (a raw handle).
fn post_reveal(host: isize, message: u32, token: u64) {
    // If the host is gone, the app is shutting down and never reveals this card.
    // SAFETY: posting to a window handle is safe even if the window has gone.
    let _ = unsafe { PostMessageW(Some(HWND(host as *mut _)), message, WPARAM(token as usize), LPARAM(0)) };
}

/// Wakes the loop that turns the card of window `hwnd`, from any thread.
fn wake_of(hwnd: HWND) -> arrive::Wake {
    let window = hwnd.0 as isize;
    Box::new(move || {
        // SAFETY: no pointers cross threads. Even a reused/destroyed HWND receives only a harmless wake;
        // the actual result remains in the waiting content's private, generation-tagged reply channel.
        let _ = unsafe { PostMessageW(Some(HWND(window as *mut _)), WM_NULL, WPARAM(0), LPARAM(0)) };
    })
}
