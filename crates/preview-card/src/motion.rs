//! The card's motions, all on the composition tree's root: it grows out of the row or file it belongs to and
//! shrinks back into it (the root's scale), and it morphs from its old rectangle to its new one when its content or
//! full-screen state changes (the root's size, width and height each on their own, while the old picture fades out
//! over the new one). Timings are `sill::motion`'s user tier (the user opens, steps, and closes the card) and the
//! curve is its card curve; with Windows' animations off,
//! everything settles at once.
//!
//! Every motion starts from an explicit pose or outline. The compositor can't be asked where a running animation has
//! the card, so each motion returns a `Running` that follows it on the clock; a motion that cuts another short (a
//! step during a morph, a close during the opening) starts from where that one has the card on screen, so the card
//! never jumps.

use crate::{
    geometry::{self, Outline, Pose, Px},
    tree::{self, Tree},
};
use peep_viewer::Kind;
use sill::motion;
use std::time::{Duration, Instant};
use windows::{
    Foundation::TimeSpan,
    UI::Composition::{CompositionEasingFunction, Compositor},
    Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW},
    },
    core::{HSTRING, Interface, Result},
};
use windows_numerics::{Vector2, Vector3};

/// Windows Composition TimeSpan units are 100 ns (10,000 per millisecond).
const TICKS_PER_MS: f32 = 10_000.0;
/// The card opens in the user tier: Space, a popup's preview key, or a click opened it.
const OPEN_MS: f32 = motion::USER_OPEN_MS as f32;
/// The card closes in the user tier.
const CLOSE_MS: f32 = motion::USER_CLOSE_MS as f32;
/// A morph (stepping to the next file, or Peep's full-screen toggle) is the user tier's step.
pub const MORPH_MS: f32 = motion::USER_STEP_MS as f32;
/// `Change::Fade`: the old picture is gone at this share of the morph, a quick crossfade at the start of the motion
/// (chosen 2026-11-15, variant 3 of the morph mock). A share, so it scales with the morph: 80 ms of the 240 ms morph
/// it was chosen on, 50 ms of today's 150. A late fade that held the old picture while the frame stretched was tried
/// and dropped: the two pictures overlapping late in the motion looked wrong.
const FADE_END: f32 = 80.0 / 240.0;

/// How the old picture gives way to the new one on a step to new content (the same content laid out again at a new
/// size, or reloaded, only swaps: `Card::relayout_for`). Two pictures (photos, SVGs, video frames)
/// crossfade quickly; anything with text (code, Markdown, folders, tables, PDFs, the facts cards) swaps at the start,
/// because two sets of letters blending read as one smeared word (seen 2026-11-15: ".system" and ".scipy" showed
/// as ".systpn").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// The old picture fades out over the first `FADE_END` of the morph, at a steady rate.
    Fade,
    /// The new content shows from the first frame; the card keeps no old picture.
    Swap,
}

impl Change {
    /// The change from a picture of kind `old` to one of kind `new`.
    pub fn between(old: Kind, new: Kind) -> Change {
        if is_picture(old) && is_picture(new) { Change::Fade } else { Change::Swap }
    }

    /// Whether the old picture has to be kept and faded out.
    pub fn needs_old(self) -> bool {
        matches!(self, Change::Fade)
    }

    /// When the old picture starts and stops going, as shares of the morph's time.
    fn span(self) -> (f32, f32) {
        match self {
            Change::Fade => (0.0, FADE_END),
            Change::Swap => (0.0, 0.0),
        }
    }

    /// How long after the morph starts the old picture is gone.
    pub fn ends_after(self) -> Duration {
        Duration::from_secs_f32(self.span().1 * MORPH_MS / 1000.0)
    }
}

/// Kinds drawn as a picture with no text over it, which blend cleanly into one another.
fn is_picture(kind: Kind) -> bool {
    matches!(kind, Kind::Image | Kind::Svg | Kind::Media)
}

/// After a motion ends, this long before the card takes grabs again (Peep's `MOTION_SETTLE_MS`).
pub const SETTLE: Duration = Duration::from_millis(peep_viewer::style::MOTION_SETTLE_MS);
/// Bisection steps when solving the easing curve for its time parameter: each halves the error, and 24 leave about
/// 6e-8 of the motion, far below a pixel.
const EASE_STEPS: u32 = 24;

/// How far along a motion eased by `curve` is after the fraction `time` of its duration. `curve` is a cubic Bézier
/// from (0, 0) to (1, 1) with control points (x1, y1) and (x2, y2), CSS's `cubic-bezier`, which is the curve Windows
/// Composition's CubicBezierEasingFunction draws. Its x runs from 0 to 1 without turning back when x1 and x2 are in
/// 0..=1, so bisection finds the parameter for `time`.
fn eased(curve: (f32, f32, f32, f32), time: f32) -> f32 {
    let (x1, y1, x2, y2) = curve;
    let time = time.clamp(0.0, 1.0);
    // One coordinate of the curve at parameter t, with control coordinates a and b.
    let bezier = |a: f32, b: f32, t: f32| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..EASE_STEPS {
        let mid = (low + high) / 2.0;
        if bezier(x1, x2, mid) < time {
            low = mid;
        } else {
            high = mid;
        }
    }
    bezier(y1, y2, (low + high) / 2.0)
}

/// A motion the compositor is running on the root, followed on the clock: its properties all ease alike, so the
/// card's outline goes straight from `from` to `to` along the card curve.
#[derive(Clone, Copy, Debug)]
pub struct Running {
    from: Outline,
    to: Outline,
    began: Instant,
    duration: Duration,
}

impl Running {
    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// Whether the motion is still under way at `now`.
    pub fn runs_at(&self, now: Instant) -> bool {
        now < self.began + self.duration
    }

    /// Where the card's outline is at `now`.
    pub fn at(&self, now: Instant) -> Outline {
        let time = now.saturating_duration_since(self.began).as_secs_f32() / self.duration.as_secs_f32();
        self.from.toward(self.to, eased(motion::CARD_EASE, time))
    }
}

/// Windows' "Animation effects" setting. Defaults to on if the query fails.
pub fn animations_enabled() -> bool {
    let mut on = windows::core::BOOL(1);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to this stack variable.
    let read = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&raw mut on as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    read.is_err() || on.as_bool()
}

const REST: Pose = Pose { dx: 0.0, dy: 0.0, sx: 1.0, sy: 1.0 };

enum Fade {
    In,
    Out,
}

/// The pose of a card at `card` that sits on `icon`, or that sits a little smaller on its own center.
fn toward(icon: Option<RECT>, card: Px) -> Pose {
    match icon {
        Some(icon) => geometry::start_from(icon, card),
        None => Pose { sx: motion::CARD_UNANCHORED_SCALE, sy: motion::CARD_UNANCHORED_SCALE, ..REST },
    }
}

fn time_span(ms: f32) -> TimeSpan {
    TimeSpan { Duration: (ms * TICKS_PER_MS) as i64 }
}

/// The card curve, for the compositor.
fn card_ease(c: &Compositor) -> Result<CompositionEasingFunction> {
    let (x1, y1, x2, y2) = motion::CARD_EASE;
    c.CreateCubicBezierEasingFunction(Vector2 { X: x1, Y: y1 }, Vector2 { X: x2, Y: y2 })?.cast()
}

/// Animates the root of a card resting on `card` from the pose `start` to `end` over `ms`, fading as `fade` says:
/// the open and close motions, which scale the whole card.
fn run(tree: &Tree, card: Px, desktop: RECT, start: Pose, end: Pose, ms: f32, fade: Fade) -> Result<Running> {
    let c = &tree.compositor;
    let (duration, ease) = (time_span(ms), card_ease(c)?);
    let (ox, oy) = geometry::rest_offset(card, desktop);
    let offset_of = |p: Pose| Vector3 { X: ox + p.dx, Y: oy + p.dy, Z: 0.0 };
    let scale_of = |p: Pose| Vector3 { X: p.sx, Y: p.sy, Z: 1.0 };
    let offset = c.CreateVector3KeyFrameAnimation()?;
    let scale = c.CreateVector3KeyFrameAnimation()?;
    offset.InsertKeyFrame(0.0, offset_of(start))?;
    scale.InsertKeyFrame(0.0, scale_of(start))?;
    offset.InsertKeyFrameWithEasingFunction(1.0, offset_of(end), &ease)?;
    scale.InsertKeyFrameWithEasingFunction(1.0, scale_of(end), &ease)?;
    offset.SetDuration(duration)?;
    scale.SetDuration(duration)?;
    // A morph cut short was animating the size; the scale takes over from the outline it had reached (`start`).
    rest_size(tree, card)?;
    tree.root.SetCenterPoint(Vector3 { X: card.w as f32 / 2.0, Y: card.h as f32 / 2.0, Z: 0.0 })?;
    tree.root.StartAnimation(&HSTRING::from(tree::OFFSET), &offset)?;
    tree.root.StartAnimation(&HSTRING::from(tree::SCALE), &scale)?;
    let alpha = c.CreateScalarKeyFrameAnimation()?;
    match fade {
        Fade::Out => {
            alpha.InsertKeyFrame(motion::CARD_CLOSE_FADE_START, 1.0)?;
            alpha.InsertKeyFrame(1.0, 0.0)?;
        }
        Fade::In => {
            alpha.InsertKeyFrame(0.0, 0.0)?;
            alpha.InsertKeyFrame(motion::CARD_OPEN_FADE_END, 1.0)?;
            alpha.InsertKeyFrame(1.0, 1.0)?;
        }
    }
    alpha.SetDuration(duration)?;
    tree.root.StartAnimation(&HSTRING::from(tree::OPACITY), &alpha)?;
    let outline = |p: Pose| Outline::posed(card, p);
    Ok(Running { from: outline(start), to: outline(end), began: Instant::now(), duration: Duration::from_secs_f32(ms / 1000.0) })
}

/// Ends any size animation and gives the root and its clip the resting card's size.
fn rest_size(tree: &Tree, card: Px) -> Result<()> {
    let size = Vector2 { X: card.w as f32, Y: card.h as f32 };
    let name = HSTRING::from(tree::SIZE);
    tree.root.StopAnimation(&name)?;
    tree.card_shape.StopAnimation(&name)?;
    tree.shadow.StopAnimation(&HSTRING::from(tree::SCALE))?;
    tree.shadow.SetScale(Vector3 { X: 1.0, Y: 1.0, Z: 1.0 })?;
    tree.root.SetSize(size)?;
    tree.card_shape.SetSize(size)
}

/// Ends any scale animation and puts the root at full size.
fn rest_scale(tree: &Tree) -> Result<()> {
    tree.root.StopAnimation(&HSTRING::from(tree::SCALE))?;
    tree.root.SetScale(Vector3 { X: 1.0, Y: 1.0, Z: 1.0 })
}

/// Settles the root at rest, fully visible or gone.
fn settle(tree: &Tree, visible: bool) -> Result<()> {
    rest_scale(tree)?;
    tree.root.StopAnimation(&HSTRING::from(tree::OPACITY))?;
    tree.root.SetOpacity(if visible { 1.0 } else { 0.0 })
}

/// Grows the card at `card` out of `icon` (screen pixels), or up from a little smaller around its center. None when
/// animations are off and it settled at once.
pub fn open(tree: &Tree, card: Px, desktop: RECT, icon: Option<RECT>, animate: bool) -> Result<Option<Running>> {
    if !animate {
        settle(tree, true)?;
        return Ok(None);
    }
    run(tree, card, desktop, toward(icon, card), REST, OPEN_MS, Fade::In).map(Some)
}

/// Shrinks the card resting on `card` from where it is drawn now (`from`) into `icon`, or a little around its
/// center, fading out. None when animations are off and it went at once.
pub fn close(tree: &Tree, card: Px, desktop: RECT, from: Outline, icon: Option<RECT>, animate: bool) -> Result<Option<Running>> {
    if !animate {
        settle(tree, false)?;
        return Ok(None);
    }
    let start = geometry::pose_of(from, card);
    run(tree, card, desktop, start, toward(icon, card), CLOSE_MS, Fade::Out).map(Some)
}

/// Morphs the card that now rests on `card` from the outline `from`: where the old card rested, or where a motion
/// still running has it. Width and height each go straight from the old one to the new one, and the pictures
/// stretch with the frame. None when nothing changed (or animations are off). The opacity is left alone: a settled
/// card is fully visible, and one still opening keeps fading in.
pub fn morph(tree: &Tree, card: Px, desktop: RECT, from: Outline, animate: bool) -> Result<Option<Running>> {
    let to = Outline::of(card);
    if !animate || from == to || from.w <= 0.0 || from.h <= 0.0 {
        return Ok(None);
    }
    let c = &tree.compositor;
    let (duration, ease) = (time_span(MORPH_MS), card_ease(c)?);
    let offset_of = |o: Outline| Vector3 { X: o.x - desktop.left as f32, Y: o.y - desktop.top as f32, Z: 0.0 };
    let size_of = |o: Outline| Vector2 { X: o.w, Y: o.h };
    let offset = c.CreateVector3KeyFrameAnimation()?;
    let size = c.CreateVector2KeyFrameAnimation()?;
    offset.InsertKeyFrame(0.0, offset_of(from))?;
    size.InsertKeyFrame(0.0, size_of(from))?;
    offset.InsertKeyFrameWithEasingFunction(1.0, offset_of(to), &ease)?;
    size.InsertKeyFrameWithEasingFunction(1.0, size_of(to), &ease)?;
    offset.SetDuration(duration)?;
    size.SetDuration(duration)?;
    // An opening cut short was animating the scale; the size takes over from the outline it had reached (`from`).
    rest_scale(tree)?;
    tree.root.StartAnimation(&HSTRING::from(tree::OFFSET), &offset)?;
    tree.root.StartAnimation(&HSTRING::from(tree::SIZE), &size)?;
    tree.card_shape.StartAnimation(&HSTRING::from(tree::SIZE), &size)?;
    // The shadow is the resting card's, scaled from its top-left corner onto the frame: the same outline as the
    // size animation's, since both run straight between the same ends on the same curve.
    let shadow = c.CreateVector3KeyFrameAnimation()?;
    shadow.InsertKeyFrame(0.0, Vector3 { X: from.w / to.w, Y: from.h / to.h, Z: 1.0 })?;
    shadow.InsertKeyFrameWithEasingFunction(1.0, Vector3 { X: 1.0, Y: 1.0, Z: 1.0 }, &ease)?;
    shadow.SetDuration(duration)?;
    tree.shadow.StartAnimation(&HSTRING::from(tree::SCALE), &shadow)?;
    Ok(Some(Running { from, to, began: Instant::now(), duration: Duration::from_secs_f32(MORPH_MS / 1000.0) }))
}

/// Crossfades from the picture `Tree::begin_crossfade` kept to the new one, when and as fast as `change` says: the
/// mix's share of the old picture runs from 1 to 0 and the new one's from 0 to 1, so every frame lies between the
/// two pictures (`tree::blend`).
pub fn fade_out(tree: &Tree, change: Change) -> Result<()> {
    let c = &tree.compositor;
    let linear = c.CreateLinearEasingFunction()?;
    let (start, end) = change.span();
    for (name, from) in [(tree::blend::OLD_SHARE, 1.0), (tree::blend::NEW_SHARE, 0.0)] {
        let share = c.CreateScalarKeyFrameAnimation()?;
        share.InsertKeyFrame(0.0, from)?;
        if start > 0.0 {
            share.InsertKeyFrameWithEasingFunction(start, from, &linear)?;
        }
        share.InsertKeyFrameWithEasingFunction(end, 1.0 - from, &linear)?;
        share.SetDuration(time_span(MORPH_MS))?;
        tree.fade().StartAnimation(&HSTRING::from(name), &share)?;
    }
    Ok(())
}

/// The alignment ratios (0 at the left or top edge, 1 at the right or bottom) at which content laid out for `to`
/// stays put on screen while the frame morphs from `from` to `to` (`Tree::pin_front`). The morph moves the frame's
/// edges along straight lines on one curve, so the point at ratio `r` is still when `from.x + r * from.w` equals
/// `to.x + r * to.w`. A side that doesn't change size has no such point and pins to its start edge; a ratio outside
/// the frame (the card moving more than it resizes) is held to the nearer edge.
pub fn still_point(from: Outline, to: Outline) -> (f32, f32) {
    // Below half a pixel of change in size, the side counts as unchanged.
    const SAME_SIZE: f32 = 0.5;
    let axis = |from_at: f32, from_len: f32, to_at: f32, to_len: f32| {
        let shrink = from_len - to_len;
        if shrink.abs() < SAME_SIZE { 0.0 } else { ((to_at - from_at) / shrink).clamp(0.0, 1.0) }
    };
    (axis(from.x, from.w, to.x, to.w), axis(from.y, from.h, to.y, to.h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_holds_still_where_the_frame_grows_or_shrinks_around_it() {
        let at = |x: f32, y: f32, w: f32, h: f32| Outline { x, y, w, h };
        // Trim's strip: the top stays, the bottom grows; an audio card also widens about its middle.
        assert_eq!(still_point(at(100.0, 50.0, 640.0, 400.0), at(100.0, 50.0, 640.0, 460.0)), (0.0, 0.0));
        assert_eq!(still_point(at(100.0, 50.0, 448.0, 200.0), at(-40.0, 50.0, 728.0, 260.0)), (0.5, 0.0));
        // Full screen from a card at (300, 200) on a 1920 x 1080 monitor, and back.
        let (card, monitor) = (at(300.0, 200.0, 640.0, 360.0), at(0.0, 0.0, 1920.0, 1080.0));
        let (x, y) = still_point(card, monitor);
        assert!((card.x + x * card.w - x * monitor.w).abs() < 1e-3 && (card.y + y * card.h - y * monitor.h).abs() < 1e-3);
        let (x, _) = still_point(monitor, card);
        assert!((monitor.x + x * monitor.w - (card.x + x * card.w)).abs() < 1e-3);
    }

    #[test]
    fn the_fade_is_gone_at_a_third_of_the_morph() {
        // 150 ms morph: the old picture is gone at 50 ms.
        assert!((Change::Fade.ends_after().as_secs_f32() - MORPH_MS / 3000.0).abs() < 1e-4);
        assert!(Change::Fade.ends_after() < Duration::from_secs_f32(MORPH_MS / 1000.0));
        assert_eq!(Change::Swap.ends_after(), Duration::ZERO);
    }

    #[test]
    fn pictures_fade_into_pictures_and_anything_with_text_swaps() {
        assert_eq!(Change::between(Kind::Image, Kind::Media), Change::Fade);
        assert_eq!(Change::between(Kind::Svg, Kind::Image), Change::Fade);
        for (old, new) in [(Kind::Folder, Kind::Folder), (Kind::Text, Kind::Markdown), (Kind::Image, Kind::Pdf)] {
            assert_eq!(Change::between(old, new), Change::Swap, "{old:?} to {new:?}");
        }
        // A swap keeps no old picture, at the same size or across a resize.
        assert!(!Change::Swap.needs_old());
        assert!(Change::Fade.needs_old());
    }

    #[test]
    fn the_card_curve_starts_and_ends_in_place_and_is_past_halfway_at_half_time() {
        let curve = motion::CARD_EASE;
        let near = |a: f32, b: f32| (a - b).abs() < 1e-5;
        assert!(near(eased(curve, 0.0), 0.0));
        assert!(near(eased(curve, 1.0), 1.0));
        assert!(eased(curve, 0.5) > 0.5, "the card curve decelerates");
        // Out of range clamps.
        assert!(near(eased(curve, -1.0), 0.0));
        assert!(near(eased(curve, 2.0), 1.0));
    }

    #[test]
    fn a_linear_curve_is_the_time_itself_and_the_curve_never_turns_back() {
        let linear = (0.25, 0.25, 0.75, 0.75);
        for i in 0..=10 {
            let t = i as f32 / 10.0;
            assert!((eased(linear, t) - t).abs() < 1e-5, "{t}");
        }
        let mut last = 0.0;
        for i in 0..=100 {
            let now = eased(motion::CARD_EASE, i as f32 / 100.0);
            assert!(now >= last);
            last = now;
        }
    }

    #[test]
    fn a_running_motion_is_at_its_start_then_its_end() {
        let began = Instant::now();
        let from = Outline { x: 0.0, y: 0.0, w: 100.0, h: 100.0 };
        let to = Outline { x: 50.0, y: 50.0, w: 300.0, h: 200.0 };
        let running = Running { from, to, began, duration: Duration::from_millis(200) };
        let start = running.at(began);
        assert!((start.x - from.x).abs() < 1e-3 && (start.w - from.w).abs() < 1e-3);
        assert!(running.runs_at(began + Duration::from_millis(199)));
        assert!(!running.runs_at(began + Duration::from_millis(200)));
        let end = running.at(began + Duration::from_millis(400));
        assert!((end.x - to.x).abs() < 1e-3 && (end.w - to.w).abs() < 1e-3);
    }

    /// The motions lean on three things the compositor does: stopping an animation that isn't running is not an
    /// error (`Tree::place` and `rest_size` stop before they set), a clip geometry's size animates like a visual's,
    /// and a child can be moved under its sibling (`Tree::begin_crossfade`). Checked on a real compositor, with no
    /// window.
    #[test]
    fn desktop_the_compositor_accepts_what_the_morph_and_crossfade_ask_of_it() -> Result<()> {
        use windows::Win32::System::WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
        };
        // SAFETY: a dispatcher queue for this test's thread, which a compositor needs; it lives until the test ends.
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })?
        };
        let c = Compositor::new()?;
        let root = c.CreateContainerVisual()?;
        let shape = c.CreateRoundedRectangleGeometry()?;
        for property in [tree::OFFSET, tree::SIZE, tree::SCALE, tree::OPACITY] {
            root.StopAnimation(&HSTRING::from(property))?;
        }
        shape.StopAnimation(&HSTRING::from(tree::SIZE))?;
        let size = c.CreateVector2KeyFrameAnimation()?;
        size.InsertKeyFrame(0.0, Vector2 { X: 1.0, Y: 2.0 })?;
        size.InsertKeyFrameWithEasingFunction(1.0, Vector2 { X: 3.0, Y: 4.0 }, &card_ease(&c)?)?;
        size.SetDuration(time_span(MORPH_MS))?;
        root.StartAnimation(&HSTRING::from(tree::SIZE), &size)?;
        shape.StartAnimation(&HSTRING::from(tree::SIZE), &size)?;
        root.StopAnimation(&HSTRING::from(tree::SIZE))?;
        shape.StopAnimation(&HSTRING::from(tree::SIZE))?;
        let (lower, upper) = (c.CreateSpriteVisual()?, c.CreateSpriteVisual()?);
        let children = root.Children()?;
        children.InsertAtTop(&lower)?;
        children.InsertAtTop(&upper)?;
        children.Remove(&upper)?;
        children.InsertBelow(&upper, &lower)?;
        assert_eq!(children.Count()?, 2);
        Ok(())
    }
}
