//! Drives one preview card through its motions on a timer, so a 60 fps screen recording can be checked with
//! a frame checker without a host app, injected input, or an install: open, step to a larger file, step
//! back to the smaller one, wheel-scroll a long file (single notches, then a fast run), and close.
//! Record the screen around a run to check its frames.
//!
//! Usage: `motion_bench <steps.jsonl> <small file> <large file> <long scrolling file> [--glass]`
//!
//! It covers the monitor with a plain backdrop so nothing else on the desktop moves in the recording, and writes
//! one JSON line per step: its name, when it began (milliseconds since the Unix epoch), and the card's rectangle.
//! `--glass` draws Scout's and Stash's glass look instead of Peep's solid card.

use preview_card::{Card, CardInput, Config, Look, Subject, place, sizes::CardSizes};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{CreateSolidBrush, HBRUSH},
        System::{
            LibraryLoader::GetModuleHandleW,
            WinRT::{CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions},
        },
        UI::{HiDpi::*, WindowsAndMessaging::*},
    },
    core::{Result, w},
};

/// How long each motion gets before the next step: longer than the open motion and its settle.
const STEP_GAP: Duration = Duration::from_millis(1300);
/// Slow wheel notches come this far apart, each one a glide of its own.
const SLOW_NOTCH_GAP: Duration = Duration::from_millis(450);
/// Fast wheel notches arrive about as a flicked wheel sends them.
const FAST_NOTCH_GAP: Duration = Duration::from_millis(35);
const SLOW_NOTCHES: usize = 3;
const FAST_NOTCHES: usize = 10;
/// The backdrop's gray (a COLORREF, 0x00BBGGRR): mid-dark, so the card's edge and shadow both show.
const BACKDROP_COLOR: u32 = 0x0050_4840;
/// The square the card grows out of and closes into, in pixels from the work area's corner (an icon's size).
const SOURCE_AT: i32 = 120;
const SOURCE_SIZE: i32 = 48;

thread_local! {
    static INPUT: RefCell<VecDeque<CardInput>> = const { RefCell::new(VecDeque::new()) };
}

fn log(line: &str) {
    eprintln!("{line}");
}

enum Action {
    Show(usize),
    Wheel(f32),
    Close,
    Quit,
}

/// One scripted moment: what to do, how long after the previous one, and the step name it starts (if any).
struct Beat {
    after: Duration,
    step: Option<&'static str>,
    action: Action,
}

fn script() -> Vec<Beat> {
    let beat = |after, step, action| Beat { after, step, action };
    let mut beats = vec![
        beat(Duration::from_millis(600), Some("open"), Action::Show(0)),
        beat(STEP_GAP, Some("step-grow"), Action::Show(1)),
        beat(STEP_GAP, Some("step-shrink"), Action::Show(0)),
        beat(STEP_GAP, Some("step-to-text"), Action::Show(2)),
    ];
    for i in 0..SLOW_NOTCHES {
        beats.push(beat(if i == 0 { STEP_GAP } else { SLOW_NOTCH_GAP }, (i == 0).then_some("wheel-slow"), Action::Wheel(-1.0)));
    }
    for i in 0..FAST_NOTCHES {
        beats.push(beat(if i == 0 { STEP_GAP } else { FAST_NOTCH_GAP }, (i == 0).then_some("wheel-fast"), Action::Wheel(-1.0)));
    }
    beats.push(beat(STEP_GAP, Some("close"), Action::Close));
    beats.push(beat(STEP_GAP, Some("end"), Action::Quit));
    beats
}

unsafe extern "system" fn backdrop_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // A click on the backdrop must not raise it over the card (one did, and the rest of that recording was blank).
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATEANDEAT as isize);
    }
    // SAFETY: the default procedure for this window's own message.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// A plain window over `monitor`, below the card (which is topmost), that never takes the keyboard.
fn backdrop(monitor: RECT) -> Result<HWND> {
    // SAFETY: plain Win32 class registration and window creation on this thread.
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(backdrop_proc),
            hInstance: module.into(),
            lpszClassName: w!("CardMotionBenchBackdrop"),
            hbrBackground: HBRUSH(CreateSolidBrush(windows::Win32::Foundation::COLORREF(BACKDROP_COLOR)).0),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            class.lpszClassName,
            w!("card motion bench"),
            WS_POPUP,
            monitor.left,
            monitor.top,
            monitor.right - monitor.left,
            monitor.bottom - monitor.top,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

fn config(glass: bool) -> Config {
    let look = if glass {
        // Stash's and Scout's glass, with a neutral tint (theirs follows the accent color).
        Look::glass(sill::palette::Rgba { r: 0x20, g: 0x20, b: 0x20, a: 0.6 }, sill::palette::Rgba::white(0.14))
    } else {
        Look::solid()
    };
    Config {
        reveal: None,
        look,
        activates: false,
        full_screen: true,
        app_name: Some("Bench"),
        sizes: CardSizes::default(),
        sized: Box::new(|_, _| {}),
        around_drag: Box::new(|_| {}),
        keep_device: None,
        input: Box::new(|input| INPUT.with_borrow_mut(|queue| queue.push_back(input))),
        actions: preview_card::ActionSet::NONE,
        log,
    }
}

fn unix_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

fn pump() -> bool {
    let mut msg = MSG::default();
    // SAFETY: a plain message pump on this thread.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn run(steps: &Path, files: &[PathBuf], glass: bool) -> Result<()> {
    // SAFETY: process and thread setup before any window exists; the controller lives for the whole run.
    let _queue = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // As each host does at startup: the card's shell icons and file drags need OLE on this thread.
        windows::Win32::System::Ole::OleInitialize(None)?;
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?
    };
    peep_viewer::warm_up();
    let monitor = place::Monitor::near(None);
    let _backdrop = backdrop(monitor.monitor)?;
    let source = RECT {
        left: monitor.work.left + SOURCE_AT,
        top: monitor.work.top + SOURCE_AT,
        right: monitor.work.left + SOURCE_AT + SOURCE_SIZE,
        bottom: monitor.work.top + SOURCE_AT + SOURCE_SIZE,
    };
    let mut out = std::fs::File::create(steps)?;
    let mut card: Option<Card<()>> = None;
    let mut closing: Option<Card<()>> = None;
    let mut beats = script().into_iter().peekable();
    let mut next_beat = Instant::now() + beats.peek().map_or(Duration::ZERO, |beat| beat.after);
    // Redraws the card asked for by returning a deadline already due, counted per step for the log.
    let (mut frames, mut step_name, mut step_began) = (0u32, "", Instant::now());
    loop {
        if !pump() {
            break;
        }
        while let Some(input) = INPUT.with_borrow_mut(VecDeque::pop_front) {
            if let Some(card) = card.as_mut() {
                card.input(input)?;
            }
        }
        let now = Instant::now();
        if now >= next_beat
            && let Some(beat) = beats.next()
        {
            if let Some(step) = beat.step {
                if !step_name.is_empty() {
                    log(&format!(
                        "bench {step_name}: {frames} card turns in {:.0} ms",
                        step_began.elapsed().as_secs_f64() * 1000.0
                    ));
                }
                (frames, step_name, step_began) = (0, step, now);
                let _ = writeln!(out, r#"{{"step":"{step}","unix_ms":{}}}"#, unix_ms());
            }
            match beat.action {
                Action::Show(index) => {
                    let path = files[index].clone();
                    let subject = Subject::file(&path);
                    match card.as_mut() {
                        Some(card) => card.set_content(subject, (), None, |gfx| peep_viewer::open(gfx, &path))?,
                        None => {
                            let layout = place::free(monitor);
                            let mut new = Card::open(config(glass), layout, subject, (), |gfx| peep_viewer::open(gfx, &path))?;
                            new.grow_from(Some(source));
                            new.show()?;
                            card = Some(new);
                        }
                    }
                }
                Action::Wheel(notches) => {
                    if let Some(card) = card.as_mut() {
                        card.input(CardInput::Wheel(notches))?;
                    }
                }
                Action::Close => {
                    if let Some(mut old) = card.take() {
                        old.close(Some(source))?;
                        closing = Some(old);
                    }
                }
                Action::Quit => break,
            }
            next_beat = now + beats.peek().map_or(Duration::ZERO, |beat| beat.after);
        }
        let mut due = Some(next_beat);
        if let Some(card) = card.as_mut() {
            let next = card.tick()?;
            if preview_card::frame_due(next) {
                frames += 1;
            }
            due = due.into_iter().chain(next).min();
        }
        if closing.as_ref().is_some_and(Card::has_closed) {
            closing = None;
        }
        // As the hosts wait: the display's next refresh for a frame due now, else input or the next deadline.
        if due.is_none() || preview_card::frame_due(due) {
            sill::motion::wait_for_refresh();
        } else {
            let wait = due.map_or(Duration::ZERO, |at| at.saturating_duration_since(Instant::now()));
            // SAFETY: a plain wait on this thread for input or the next deadline.
            unsafe {
                MsgWaitForMultipleObjects(None, false, wait.as_millis() as u32, QS_ALLINPUT);
            }
        }
    }
    drop(card);
    drop(closing);
    preview_card::shutdown();
    Ok(())
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let glass = args.iter().any(|arg| arg == "--glass");
    args.retain(|arg| arg != "--glass");
    if args.len() != 4 {
        eprintln!("usage: motion_bench <steps.jsonl> <small file> <large file> <long scrolling file> [--glass]");
        std::process::exit(2);
    }
    let files: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();
    if let Err(error) = run(Path::new(&args[0]), &files, glass) {
        eprintln!("motion_bench: {error}");
        std::process::exit(1);
    }
}
