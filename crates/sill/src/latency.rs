//! How long an interaction takes to reach the screen: from the input (a key, a click, a hover, a hotkey) to the
//! frame that shows its result, one log line each, so a person's log and the perf runner (`scripts/perf/`) read the
//! same numbers on an idle machine and a loaded one (`docs/performance.md`, Interaction latency).
//!
//! An app notes an input as it dispatches it and ends the measure where it finishes drawing the frame that shows
//! the result:
//!
//! - [`begin`] in a window procedure for an input whose very next frame is its answer (a press, a key, a wheel
//!   notch); [`stamp`] there and [`expect`] later where the app learns the input changed something (a hover that
//!   lit a new row), when the handling is queued away from the window procedure. Both take the message and its
//!   `lparam`, which tells an auto-repeated key from a press.
//! - [`wait`] (or [`begin_hooked`] from a keyboard hook) for an answer that comes later (a stepped file decoding,
//!   a content search), then [`ready`] once the answer is in place; [`mark`] names a stage on the way (a debounce).
//! - [`frame`] right after the app's `EndDraw` (or [`finish`] where the result is a window being shown, its frame
//!   already drawn): every measure that was due ends there.
//!
//! What it measures: the start is the input's queue time (`GetMessageTime`, or the hook's `time`), which has the
//! system tick's resolution (10 to 16 ms), so a lone line can read a tick early; the runner gets an exact start by
//! putting the low bits of its `QueryPerformanceCounter` in the injected input's `dwExtraInfo` under [`INJECT_TAG`],
//! which this module reads back with `GetMessageExtraInfo` (or the hook's `dwExtraInfo`). A character starts at
//! the key that typed it ([`stamp_char`]). The end is when the app handed
//! the frame to the compositor (`EndDraw` returned; Windows.UI.Composition commits it at the end of that pass of
//! the message loop), not the scanout: the apps draw composition surfaces with no swap chain, so there are no
//! present statistics to read. Each line adds `vsync_ms`, the wait from that hand-off to the next vertical blank
//! by `DwmGetCompositionTimingInfo`: the earliest the frame can be on the glass. DWM's own composition and the
//! display's latency are not seen. Composition animations (Peep's card, tooltips, menus) run in DWM after their
//! first frame and can't be paced from here; app-thread motions (Scout's popup, Stash's panel) use [`Motion`].
//!
//! Lines (one per interaction; `rapid` kinds such as wheel notches and typing log a summary per
//! `SUMMARY_EVERY` instead, unless the input carried the runner's tag; an auto-repeated key (a held arrow) is
//! summarized the same way, so only the first press of a held key logs its own line):
//!
//! ```text
//! latency kind=card.step ms=41.2 src=inject vsync_ms=6.1 refresh_ms=16.7 qpc=123456789 coalesced=0
//! latency kind=scout.content ms=212.0 src=queue debounce_ms=151.3 vsync_ms=2.0 refresh_ms=6.5 qpc=... coalesced=3
//! latency kind=card.wheel n=32 mean_ms=9.1 p95_ms=14 max_ms=22.4 over_refresh=2 refresh_ms=16.7
//! ```
//!
//! `ms` runs from the start to the hand-off; `qpc` is the hand-off's `QueryPerformanceCounter`, so a runner that
//! stamped its own injection can compute inject-to-present across processes. Cost: nothing at all until [`init`];
//! after it, a counter read and an uncontended lock per noted input, no allocation per event, and one formatted
//! line per interaction (a summary per `SUMMARY_EVERY` for rapid kinds).

mod motion;

pub use motion::Motion;

use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
};

use windows::Win32::{
    Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo},
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        SystemInformation::GetTickCount,
    },
    UI::WindowsAndMessaging::{GetMessageExtraInfo, GetMessageTime, WM_KEYDOWN, WM_SYSKEYDOWN},
};

/// The top six of the low 32 bits of an injected input's `dwExtraInfo` that mark the 26 below them as the
/// injector's `QueryPerformanceCounter` at injection, modulo 2^26; the app restores the rest from its own counter.
/// 32 bits because mouse input keeps no more of `dwExtraInfo` (the VM baseline's hovers and wheel notches arrived
/// without a 64-bit tag's high half), and 26 bits of a 10 MHz counter cover 6.7 s from injection to dispatch. No
/// other tag looks like it: the apps' own are four ASCII letters (top byte under 0x80) and Windows' pen and touch
/// signature is 0xFF5157xx. A driver's arbitrary value matches the tag 1 time in 64, and then still has to read
/// as under `MAX_INJECT_AGE_MS` old, which most values do not.
pub const INJECT_TAG: usize = 0x2A << INJECT_SHIFT;
const INJECT_SHIFT: u32 = 26;
const INJECT_MASK: usize = (1 << INJECT_SHIFT) - 1;
/// An injected stamp that reads as older than this is not the runner's (its inputs are dispatched within
/// milliseconds, a loaded machine's within a second or two): the input counts from its queue time instead.
const MAX_INJECT_AGE_MS: f64 = 3_000.0;
/// A queued input older than this is a clock oddity, not a delay: it counts from its dispatch instead.
const MAX_QUEUE_AGE_MS: u32 = 10_000;
/// A measure still open this long after its input is dropped with a line saying so, armed or not: its frame never
/// came (a step that failed, an expectation on a frame that wasn't drawn, a fade that draws no frame). Without the
/// age check first, such a measure would end at the next frame an hour later.
const STALE_MS: f64 = 10_000.0;
/// How long the display's refresh period is reused for summaries, which don't need DWM's timing per frame; a
/// display change shows up within this.
const REFRESH_CACHE_MS: f64 = 5_000.0;
/// Measures open at once: one per kind, and a window has only a few kinds in flight.
const SLOTS: usize = 8;
/// A summary line per this many rapid inputs: a few seconds of scrolling or a sentence of typing.
const SUMMARY_EVERY: u32 = 32;
/// The summary's histogram has one bucket per millisecond up to this, and one for everything slower.
const HISTOGRAM_MS: usize = 128;
/// Used when DWM gives no timing (no composition, a remote session): a 60 Hz display.
const FALLBACK_REFRESH_MS: f64 = 1000.0 / 60.0;

/// One kind of interaction, named `<surface>.<what>` (`card.step`, `scout.hotkey`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    pub name: &'static str,
    /// Comes many times a second (wheel notches, typing, hover): a summary line per `SUMMARY_EVERY`.
    pub rapid: bool,
    /// A new input restarts the measure (a debounced search counts from the last keystroke; a hover from the
    /// latest move). Otherwise the oldest unanswered input is kept, as a key typed before the frame still waits.
    pub newest: bool,
}

impl Kind {
    /// A press, key, or hotkey: one line each, from the oldest unanswered input.
    pub const fn press(name: &'static str) -> Self {
        Self::with_flags(name, false, false)
    }
    /// Wheel notches, typing, and drawing strokes: summarized, from the oldest unanswered input.
    pub const fn rapid(name: &'static str) -> Self {
        Self::with_flags(name, true, false)
    }
    /// Hover: summarized, from the latest move.
    pub const fn hover(name: &'static str) -> Self {
        Self::with_flags(name, true, true)
    }
    /// A debounced search: one line each, from the last keystroke.
    pub const fn search(name: &'static str) -> Self {
        Self::with_flags(name, false, true)
    }
    /// A hotkey or click that opens a window: one line each, from the latest press, so a press that closed the
    /// window or changed nothing leaves no old start behind for the next open (it is dropped as stale meanwhile).
    pub const fn open(name: &'static str) -> Self {
        Self::search(name)
    }

    const fn with_flags(name: &'static str, rapid: bool, newest: bool) -> Self {
        Self {
            name,
            rapid,
            newest,
        }
    }
}

/// When an input happened, in `QueryPerformanceCounter` ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start {
    qpc: i64,
    source: Source,
    /// An auto-repeated key (a held one): summarized, not logged per press.
    repeat: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// The runner's own stamp, carried in `dwExtraInfo`.
    Inject,
    /// The message's queue time (tick resolution).
    Queue,
    /// When the app saw it, for input with no queue time.
    Dispatch,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Inject => "inject",
            Source::Queue => "queue",
            Source::Dispatch => "dispatch",
        }
    }
}

impl Start {
    /// The message being dispatched on this thread (`GetMessageTime`, `GetMessageExtraInfo`).
    pub fn from_message() -> Self {
        // SAFETY: plain reads of the clock and of this thread's last retrieved message.
        let (time, extra) = unsafe { (GetMessageTime() as u32, GetMessageExtraInfo().0 as usize) };
        Self::from_input(time, extra)
    }

    /// A keyboard hook's `KBDLLHOOKSTRUCT` `time` and `dwExtraInfo`.
    pub fn from_hook(time: u32, extra: usize) -> Self {
        Self::from_input(time, extra)
    }

    fn from_input(time: u32, extra: usize) -> Self {
        let now = qpc_now();
        if let Some(qpc) = injected(extra, now) {
            return Self::at(qpc, Source::Inject);
        }
        // SAFETY: a plain read of the system tick.
        let age = unsafe { GetTickCount() }.wrapping_sub(time);
        if age > MAX_QUEUE_AGE_MS {
            return Self::at(now, Source::Dispatch);
        }
        Self::at(now - ms_to_qpc(f64::from(age)), Source::Queue)
    }

    /// Now, for input that has no message (a command from another process).
    pub fn now() -> Self {
        Self::at(qpc_now(), Source::Dispatch)
    }

    fn at(qpc: i64, source: Source) -> Self {
        Self {
            qpc,
            source,
            repeat: false,
        }
    }
}

/// Whether the message being dispatched is an auto-repeated key: `WM_KEYDOWN`'s `lparam` bit 30 is the key's
/// previous state (winuser.h, WM_KEYDOWN remarks).
fn is_repeat(msg: u32, lparam: isize) -> bool {
    const KEY_WAS_DOWN: isize = 1 << 30;
    matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) && lparam & KEY_WAS_DOWN != 0
}

/// The start of the message being dispatched, from its `msg` and `lparam` for the repeat flag.
fn message_start(msg: u32, lparam: isize) -> Start {
    Start {
        repeat: is_repeat(msg, lparam),
        ..Start::from_message()
    }
}

/// The injector's stamp in `extra`, if it carries [`INJECT_TAG`] and reads as recent, as the latest counter value
/// at or before `now` with those low bits.
fn injected(extra: usize, now: i64) -> Option<i64> {
    if extra & !INJECT_MASK != INJECT_TAG {
        return None;
    }
    let period = INJECT_MASK as i64 + 1;
    let age = (now - (extra & INJECT_MASK) as i64).rem_euclid(period);
    (qpc_to_ms(age) <= MAX_INJECT_AGE_MS).then_some(now - age)
}

#[derive(Clone, Copy)]
struct Slot {
    kind: Kind,
    start: Start,
    /// The answer is in place: the next frame ends the measure.
    armed: bool,
    /// One named stage on the way (a debounce), as a counter value.
    mark: Option<(&'static str, i64)>,
    /// Inputs folded into this measure after the first.
    coalesced: u32,
}

#[derive(Clone, Copy)]
struct Summary {
    name: &'static str,
    n: u32,
    sum_ms: f64,
    max_ms: f64,
    over_refresh: u32,
    refresh_ms: f64,
    histogram: [u16; HISTOGRAM_MS + 1],
}

impl Summary {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            n: 0,
            sum_ms: 0.0,
            max_ms: 0.0,
            over_refresh: 0,
            refresh_ms: 0.0,
            histogram: [0; HISTOGRAM_MS + 1],
        }
    }

    fn add(&mut self, ms: f64, refresh_ms: f64) {
        self.n += 1;
        self.sum_ms += ms;
        self.max_ms = self.max_ms.max(ms);
        self.refresh_ms = refresh_ms;
        if ms > refresh_ms {
            self.over_refresh += 1;
        }
        let bucket = (ms.max(0.0) as usize).min(HISTOGRAM_MS);
        self.histogram[bucket] = self.histogram[bucket].saturating_add(1);
    }

    /// The bucket (whole ms) at or under which 95% of the inputs fall; `HISTOGRAM_MS` means slower than that.
    fn p95_ms(&self) -> usize {
        let need = (u64::from(self.n) * 95).div_ceil(100);
        let mut seen = 0u64;
        for (ms, count) in self.histogram.iter().enumerate() {
            seen += u64::from(*count);
            if seen >= need {
                return ms;
            }
        }
        HISTOGRAM_MS
    }

    fn line(&self) -> String {
        format!(
            "latency kind={} n={} mean_ms={:.1} p95_ms={} max_ms={:.1} over_refresh={} refresh_ms={:.1}",
            self.name,
            self.n,
            self.sum_ms / f64::from(self.n.max(1)),
            self.p95_ms(),
            self.max_ms,
            self.over_refresh,
            self.refresh_ms,
        )
    }
}

struct State {
    slots: [Option<Slot>; SLOTS],
    summaries: [Option<Summary>; SLOTS],
    /// The input the window procedure stamped last, for [`expect`], with its message time.
    last: Option<Start>,
    last_time: u32,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static LOG: OnceLock<fn(&str)> = OnceLock::new();
static STATE: Mutex<State> = Mutex::new(State {
    slots: [None; SLOTS],
    summaries: [None; SLOTS],
    last: None,
    last_time: 0,
});
static FREQUENCY: AtomicI64 = AtomicI64::new(0);

/// Turns measuring on and sends its lines to `log` (the app's own log). Until this runs, every call here returns at
/// once, so a test, an example, or a tool that embeds a window measures nothing.
pub fn init(log: fn(&str)) {
    crate::log::set_app_log(log);
    if LOG.set(log).is_ok() {
        ENABLED.store(true, Ordering::Release);
    }
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

fn state() -> std::sync::MutexGuard<'static, State> {
    // A panic while holding the lock leaves only counters behind, which are safe to keep using.
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Notes the message being dispatched (`msg`, `lparam` as the window procedure got them) as the latest input, for
/// a later [`expect`]. Call it in the window procedure for input whose handling is queued.
pub fn stamp(msg: u32, lparam: isize) {
    if enabled() {
        let mut state = state();
        state.last = Some(message_start(msg, lparam));
        state.last_time = message_time();
    }
}

/// As [`stamp`], for `WM_CHAR`: a character starts at the key that typed it. `TranslateMessage` gives the
/// character its key's message time but not its `dwExtraInfo`, so when the last stamp has the same time it stays.
pub fn stamp_char() {
    if enabled() {
        let time = message_time();
        let mut state = state();
        if state.last.is_none() || state.last_time != time {
            state.last = Some(Start::from_message());
            state.last_time = time;
        }
    }
}

fn message_time() -> u32 {
    // SAFETY: a plain read of this thread's last retrieved message.
    unsafe { GetMessageTime() as u32 }
}

/// Starts a measure for the message being dispatched now (`msg`, `lparam` as for [`stamp`]); the next [`frame`]
/// ends it.
pub fn begin(kind: Kind, msg: u32, lparam: isize) {
    begin_message(kind, msg, lparam, true);
}

fn begin_message(kind: Kind, msg: u32, lparam: isize, armed: bool) {
    if enabled() {
        let start = message_start(msg, lparam);
        let mut state = state();
        state.last = Some(start);
        open(&mut state, kind, start, armed);
    }
}

/// Starts a measure from a keyboard hook's input, ended by [`finish`] or by [`ready`] and the next frame. Safe in a
/// hook callback: no I/O, no allocation.
pub fn begin_hooked(kind: Kind, time: u32, extra: usize) {
    if enabled() {
        open(&mut state(), kind, Start::from_hook(time, extra), false);
    }
}

/// As [`stamp`], for a key a keyboard hook passes on to the app's window (Stash's panel keys): its `time` and
/// `dwExtraInfo`. Safe in a hook callback.
pub fn stamp_hooked(time: u32, extra: usize) {
    if enabled() {
        let mut state = state();
        state.last = Some(Start::from_hook(time, extra));
        state.last_time = time;
    }
}

/// Starts a measure from `start` whose answer comes later: [`ready`] and the next frame, or [`finish`], end it.
pub fn begin_at(kind: Kind, start: Start) {
    if enabled() {
        open(&mut state(), kind, start, false);
    }
}

/// Starts a measure for the message being dispatched now whose answer comes later ([`ready`], or [`finish`]).
pub fn wait(kind: Kind, msg: u32, lparam: isize) {
    begin_message(kind, msg, lparam, false);
}

/// Starts a measure from the input [`stamp`] noted last (or now, when none was): the next frame ends it. For the
/// place where the app learns an input changed what it shows (a hover that lit another row).
pub fn expect(kind: Kind) {
    expect_noted(kind, true);
}

/// As [`expect`], but the answer comes later ([`ready`]): a keystroke that starts a debounced search.
pub fn expect_later(kind: Kind) {
    expect_noted(kind, false);
}

fn expect_noted(kind: Kind, armed: bool) {
    if enabled() {
        let mut state = state();
        let start = state.last.unwrap_or_else(Start::now);
        open(&mut state, kind, start, armed);
    }
}

fn open(state: &mut State, kind: Kind, start: Start, armed: bool) {
    if let Some(slot) = state
        .slots
        .iter_mut()
        .flatten()
        .find(|slot| slot.kind.name == kind.name)
    {
        slot.coalesced += 1;
        if kind.newest {
            slot.start = start;
            slot.armed = armed;
            slot.mark = None;
        } else {
            slot.armed |= armed;
        }
        return;
    }
    let slot = Slot {
        kind,
        start,
        armed,
        mark: None,
        coalesced: 0,
    };
    match state.slots.iter_mut().find(|slot| slot.is_none()) {
        Some(free) => *free = Some(slot),
        // Every slot busy means kinds left open by a bug; slot 0 gives way (the table isn't age-ordered, but
        // every open measure is one that should have ended by now).
        None => state.slots[0] = Some(slot),
    }
}

/// The answer to `kind`'s input is in place: the next [`frame`] ends its measure.
pub fn ready(kind: Kind) {
    if enabled()
        && let Some(slot) = state()
            .slots
            .iter_mut()
            .flatten()
            .find(|slot| slot.kind.name == kind.name)
    {
        slot.armed = true;
    }
}

/// Names a stage of `kind`'s open measure now (`debounce`): its line adds `<label>_ms` from the start.
pub fn mark(kind: Kind, label: &'static str) {
    if enabled()
        && let Some(slot) = state()
            .slots
            .iter_mut()
            .flatten()
            .find(|slot| slot.kind.name == kind.name)
    {
        slot.mark = Some((label, qpc_now()));
    }
}

/// Drops `kind`'s open measure without a line: the input turned out to change nothing (a hotkey that closed).
pub fn cancel(kind: Kind) {
    if enabled() {
        let mut state = state();
        for slot in &mut state.slots {
            if slot.is_some_and(|slot| slot.kind.name == kind.name) {
                *slot = None;
            }
        }
    }
}

/// Drops every open measure without a line: the window hid, so no frame of its will answer them (an Esc that
/// closed it, a hover in flight).
pub fn cancel_all() {
    if enabled() {
        state().slots = [None; SLOTS];
    }
}

/// Ends `kind`'s measure now, whether or not it was armed: the result is a window shown whose frame was already
/// drawn (a popup's reveal).
pub fn finish(kind: Kind) {
    if enabled() {
        end(|slot| slot.kind.name == kind.name);
    }
}

/// A frame was drawn and handed to the compositor: every armed measure ends here. Call it right after `EndDraw`.
pub fn frame() {
    if enabled() {
        end(|slot| slot.armed);
    }
}

/// Logs the summaries of rapid kinds that have samples, and starts them over: when a window closes, so a short
/// burst is not held until the next one.
pub fn flush() {
    if !enabled() {
        return;
    }
    let mut lines: [Option<Summary>; SLOTS] = [None; SLOTS];
    {
        let mut state = state();
        for (out, summary) in lines.iter_mut().zip(state.summaries.iter_mut()) {
            if summary.is_some_and(|summary| summary.n > 0) {
                *out = summary.take();
            }
        }
    }
    for summary in lines.iter().flatten() {
        write(&summary.line());
    }
}

/// Slots taken out of the table by [`take`].
type Taken = [Option<Slot>; SLOTS];

/// Removes from `slots` the measures that end now (`due`) and the ones that went stale, as `(ended, stale)`. The
/// age is checked first: a measure whose frame never came is dropped even when it is armed and due.
fn take(
    slots: &mut [Option<Slot>; SLOTS],
    now: i64,
    due: impl Fn(&Slot) -> bool,
) -> (Taken, Taken) {
    let mut ended: Taken = [None; SLOTS];
    let mut stale: Taken = [None; SLOTS];
    for (i, slot) in slots.iter_mut().enumerate() {
        let Some(open) = slot else { continue };
        if qpc_to_ms(now - open.start.qpc) > STALE_MS {
            stale[i] = slot.take();
        } else if due(open) {
            ended[i] = slot.take();
        }
    }
    (ended, stale)
}

/// Whether an ended measure goes into a summary line instead of a line of its own: a rapid kind's input, or a
/// held key's auto-repeat. The runner's tagged input of a rapid kind keeps its own line, which the runner reads.
fn summarized(slot: &Slot) -> bool {
    slot.start.repeat || (slot.kind.rapid && slot.start.source != Source::Inject)
}

/// Adds a sample to `name`'s summary, returning it once it has `SUMMARY_EVERY` samples. When every summary slot
/// belongs to another kind the sample is dropped: summaries are statistics, and evicting another kind's partial
/// one would lose more than it gains.
fn summarize(
    summaries: &mut [Option<Summary>; SLOTS],
    name: &'static str,
    ms: f64,
    refresh_ms: f64,
) -> Option<Summary> {
    let index = summaries
        .iter()
        .position(|s| s.is_some_and(|s| s.name == name))
        .or_else(|| summaries.iter().position(Option::is_none))?;
    let summary = summaries[index].get_or_insert(Summary::new(name));
    summary.add(ms, refresh_ms);
    if summary.n >= SUMMARY_EVERY {
        return summaries[index].take();
    }
    None
}

fn end(due: impl Fn(&Slot) -> bool) {
    let now = qpc_now();
    let (ended, stale) = take(&mut state().slots, now, due);
    if ended.iter().all(Option::is_none) && stale.iter().all(Option::is_none) {
        return;
    }
    // DWM's timing is read for the lines that carry vsync; summaries reuse a recent refresh period.
    let timing = ended
        .iter()
        .flatten()
        .any(|slot| !summarized(slot))
        .then(|| Timing::read(now));
    for slot in ended.iter().flatten() {
        let ms = qpc_to_ms(now - slot.start.qpc);
        match &timing {
            Some(timing) if !summarized(slot) => write(&line(slot, ms, now, timing)),
            _ => {
                let full = summarize(
                    &mut state().summaries,
                    slot.kind.name,
                    ms,
                    cached_refresh_ms(now),
                );
                if let Some(summary) = full {
                    write(&summary.line());
                }
            }
        }
    }
    for slot in stale.iter().flatten() {
        write(&format!(
            "latency kind={} dropped after {:.0} ms without its frame",
            slot.kind.name,
            qpc_to_ms(now - slot.start.qpc)
        ));
    }
}

fn line(slot: &Slot, ms: f64, now: i64, timing: &Timing) -> String {
    use std::fmt::Write;
    let mut line = format!(
        "latency kind={} ms={ms:.1} src={}",
        slot.kind.name,
        slot.start.source.name()
    );
    if let Some((label, at)) = slot.mark {
        let _ = write!(line, " {label}_ms={:.1}", qpc_to_ms(at - slot.start.qpc));
    }
    if let Some(vsync) = timing.vsync_ms {
        let _ = write!(line, " vsync_ms={vsync:.1}");
    }
    let _ = write!(
        line,
        " refresh_ms={:.1} qpc={now} coalesced={}",
        timing.refresh_ms, slot.coalesced
    );
    line
}

fn write(line: &str) {
    if let Some(log) = LOG.get() {
        log(line);
    }
}

/// The display's timing at a hand-off, from DWM.
pub(crate) struct Timing {
    /// From the hand-off to the next vertical blank; None when DWM gave no timing.
    pub vsync_ms: Option<f64>,
    pub refresh_ms: f64,
}

impl Timing {
    pub(crate) fn read(now: i64) -> Self {
        let mut info = DWM_TIMING_INFO {
            cbSize: size_of::<DWM_TIMING_INFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a live, sized DWM_TIMING_INFO; a null window asks for the whole desktop's timing.
        let read = unsafe { DwmGetCompositionTimingInfo(Default::default(), &mut info) };
        let period = info.qpcRefreshPeriod as i64;
        if read.is_err() || period <= 0 {
            return Self {
                vsync_ms: None,
                refresh_ms: FALLBACK_REFRESH_MS,
            };
        }
        let since = (now - info.qpcVBlank as i64).rem_euclid(period);
        Self {
            vsync_ms: Some(qpc_to_ms(period - since)),
            refresh_ms: qpc_to_ms(period),
        }
    }
}

/// The time to the display's next vertical blank on DWM's clock, or one refresh when DWM gives no timing. DWM keeps
/// the clock whether or not it presented anything, so this never waits on other windows (`motion::wait_for_refresh`).
pub(crate) fn until_next_vblank() -> std::time::Duration {
    let timing = Timing::read(qpc_now());
    std::time::Duration::from_secs_f64(timing.vsync_ms.unwrap_or(timing.refresh_ms) / 1000.0)
}

static REFRESH_BITS: AtomicU64 = AtomicU64::new(0);
static REFRESH_AT: AtomicI64 = AtomicI64::new(0);

/// The display's refresh period, read from DWM at most once per `REFRESH_CACHE_MS`.
pub(crate) fn cached_refresh_ms(now: i64) -> f64 {
    let at = REFRESH_AT.load(Ordering::Relaxed);
    if at != 0 && qpc_to_ms(now - at) < REFRESH_CACHE_MS {
        return f64::from_bits(REFRESH_BITS.load(Ordering::Relaxed));
    }
    let refresh_ms = Timing::read(now).refresh_ms;
    REFRESH_BITS.store(refresh_ms.to_bits(), Ordering::Relaxed);
    REFRESH_AT.store(now, Ordering::Relaxed);
    refresh_ms
}

pub(crate) fn qpc_now() -> i64 {
    let mut t = 0;
    // SAFETY: writes the counter into `t`; it can't fail on supported Windows versions.
    let _ = unsafe { QueryPerformanceCounter(&mut t) };
    t
}

fn frequency() -> i64 {
    let cached = FREQUENCY.load(Ordering::Relaxed);
    if cached > 0 {
        return cached;
    }
    let mut f = 0;
    // SAFETY: writes the frequency into `f`; it can't fail on supported Windows versions.
    let _ = unsafe { QueryPerformanceFrequency(&mut f) };
    let f = f.max(1);
    FREQUENCY.store(f, Ordering::Relaxed);
    f
}

pub(crate) fn qpc_to_ms(ticks: i64) -> f64 {
    ticks as f64 * 1000.0 / frequency() as f64
}

fn ms_to_qpc(ms: f64) -> i64 {
    (ms * frequency() as f64 / 1000.0) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Kind = Kind::press("test.step");
    const SEARCH: Kind = Kind::search("test.search");

    fn fresh() -> State {
        State {
            slots: [None; SLOTS],
            summaries: [None; SLOTS],
            last: None,
            last_time: 0,
        }
    }

    #[test]
    fn an_injected_stamp_is_read_back_and_other_tags_are_not() {
        let now = 5 * (INJECT_MASK as i64 + 1) + 1_000;
        assert_eq!(injected(INJECT_TAG | 900, now), Some(now - 100));
        // Injected just before the low bits wrapped, dispatched just after.
        let wrapped = INJECT_TAG | (INJECT_MASK - 49);
        assert_eq!(injected(wrapped, now), Some(now - 1_050));
        assert_eq!(
            injected(0x5354_4153, now),
            None,
            "an app's own four-letter tag"
        );
        assert_eq!(
            injected(0xFF51_5700, now),
            None,
            "Windows' pen and touch signature"
        );
        assert_eq!(injected(0, now), None);
        // The tag's bits with a stamp from seconds before: a tool's arbitrary value, not the runner's.
        let old = INJECT_TAG | (INJECT_MASK / 2);
        assert_eq!(injected(old, now + 1_000), None);
    }

    fn slot(kind: Kind, qpc: i64, repeat: bool, source: Source, armed: bool) -> Slot {
        Slot {
            kind,
            start: Start {
                qpc,
                source,
                repeat,
            },
            armed,
            mark: None,
            coalesced: 0,
        }
    }

    #[test]
    fn a_ready_measure_past_the_age_limit_is_dropped_not_logged() {
        let now = ms_to_qpc(3_600_000.0);
        let mut slots: [Option<Slot>; SLOTS] = [None; SLOTS];
        slots[0] = Some(slot(STEP, 0, false, Source::Queue, true));
        slots[1] = Some(slot(
            SEARCH,
            now - ms_to_qpc(5.0),
            false,
            Source::Queue,
            true,
        ));
        let (ended, stale) = take(&mut slots, now, |slot| slot.armed);
        assert_eq!(stale[0].unwrap().kind, STEP);
        assert!(ended[0].is_none());
        assert_eq!(ended[1].unwrap().kind, SEARCH);
        assert!(slots.iter().all(Option::is_none));
    }

    #[test]
    fn an_auto_repeated_key_is_summarized_and_the_first_press_is_not() {
        const WM_KEY: u32 = 0x0100;
        const FIRST: isize = 1;
        const REPEAT: isize = (1 << 30) | 1;
        assert!(!is_repeat(WM_KEY, FIRST));
        assert!(is_repeat(WM_KEY, REPEAT));
        assert!(
            !is_repeat(0x0200, REPEAT),
            "bit 30 means something else on a mouse move"
        );
        let held = slot(STEP, 0, true, Source::Queue, true);
        let pressed = slot(STEP, 0, false, Source::Queue, true);
        assert!(summarized(&held));
        assert!(!summarized(&pressed));
        // The runner's tagged rapid input keeps its own line; untagged rapid input is summarized.
        let wheel = Kind::rapid("test.wheel");
        assert!(!summarized(&slot(wheel, 0, false, Source::Inject, true)));
        assert!(summarized(&slot(wheel, 0, false, Source::Queue, true)));
    }

    #[test]
    fn a_summary_with_no_free_slot_drops_the_sample() {
        let mut summaries: [Option<Summary>; SLOTS] = [None; SLOTS];
        const NAMES: [&str; SLOTS] = ["a", "b", "c", "d", "e", "f", "g", "h"];
        for name in NAMES {
            assert!(summarize(&mut summaries, name, 1.0, 16.7).is_none());
        }
        assert!(summarize(&mut summaries, "z", 1.0, 16.7).is_none());
        assert!(
            summaries
                .iter()
                .flatten()
                .all(|s| s.name != "z" && s.n == 1)
        );
        // A kind that has a summary still adds to it, and its 32nd sample comes out.
        for _ in 1..SUMMARY_EVERY - 1 {
            assert!(summarize(&mut summaries, "a", 1.0, 16.7).is_none());
        }
        assert_eq!(
            summarize(&mut summaries, "a", 1.0, 16.7).unwrap().n,
            SUMMARY_EVERY
        );
    }

    #[test]
    fn a_press_keeps_its_oldest_input_and_a_search_its_newest() {
        let mut state = fresh();
        let first = Start {
            qpc: 100,
            source: Source::Queue,
            repeat: false,
        };
        let second = Start {
            qpc: 200,
            source: Source::Queue,
            repeat: false,
        };
        open(&mut state, STEP, first, true);
        open(&mut state, STEP, second, true);
        open(&mut state, SEARCH, first, false);
        open(&mut state, SEARCH, second, false);
        let step = state
            .slots
            .iter()
            .flatten()
            .find(|s| s.kind == STEP)
            .unwrap();
        assert_eq!((step.start.qpc, step.coalesced), (100, 1));
        let search = state
            .slots
            .iter()
            .flatten()
            .find(|s| s.kind == SEARCH)
            .unwrap();
        assert_eq!((search.start.qpc, search.armed), (200, false));
    }

    #[test]
    fn every_slot_busy_gives_the_oldest_slot_away() {
        let mut state = fresh();
        const NAMES: [&str; SLOTS + 1] = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
        for name in NAMES {
            open(&mut state, Kind::press(name), Start::now(), true);
        }
        assert_eq!(state.slots[0].unwrap().kind.name, "i");
    }

    #[test]
    fn a_summary_reports_its_spread() {
        let mut summary = Summary::new("test.wheel");
        for ms in 0..20 {
            summary.add(f64::from(ms), 16.7);
        }
        summary.add(500.0, 16.7);
        let line = summary.line();
        assert!(line.contains("n=21 "), "{line}");
        assert!(line.contains("p95_ms=19 "), "{line}");
        assert!(line.contains("max_ms=500.0 "), "{line}");
        assert!(line.contains("over_refresh=4 "), "{line}");
    }

    #[test]
    fn a_line_names_its_stage_and_source() {
        let slot = Slot {
            kind: SEARCH,
            start: Start {
                qpc: 0,
                source: Source::Inject,
                repeat: false,
            },
            armed: true,
            mark: Some(("debounce", ms_to_qpc(150.0))),
            coalesced: 2,
        };
        let timing = Timing {
            vsync_ms: Some(3.0),
            refresh_ms: 16.7,
        };
        let line = line(&slot, 200.0, 99, &timing);
        assert_eq!(
            line,
            "latency kind=test.search ms=200.0 src=inject debounce_ms=150.0 vsync_ms=3.0 refresh_ms=16.7 qpc=99 coalesced=2"
        );
    }

    #[test]
    fn nothing_is_noted_before_init() {
        // Tests in this crate never call init: the calls return without touching the state.
        begin(STEP, 0, 0);
        frame();
        assert!(state().slots.iter().all(Option::is_none));
    }
}
