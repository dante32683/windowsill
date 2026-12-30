//! Times the dropdown from `show` to its window appearing (the first composed frame is in, so `WM_REVEAL` has
//! shown it), over many opens, and prints the median, the 90th percentile, and the mean in milliseconds:
//! `cargo run --release -p sill --example dropdown_open_time [count]`. Needs a signed-in desktop (the compositor
//! commits no frame over SSH). Compare two builds with the same count on the same machine; the open includes
//! waiting for the compositor's next frame, so single opens vary by up to a frame and only the median means much.
use sill::dropdown::{Row, show};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

/// Opens measured when no count is given, after `WARMUP` unmeasured ones.
const DEFAULT_COUNT: usize = 40;
const WARMUP: usize = 5;
/// Time between opens, so each close motion is over and the next open starts from rest.
const REST_MS: u64 = 400;
/// The menu's window class (`sill::dropdown`'s `CLASS`).
const MENU_CLASS: &str = "SillDropdown";
/// A menu that hasn't shown by then (no desktop, say) is closed and counted as not shown.
const GIVE_UP_TIMER: usize = 1;
const GIVE_UP_MS: u32 = 2000;

thread_local! {
    static OWNER: Cell<isize> = const { Cell::new(0) };
    static STARTED: Cell<Option<Instant>> = const { Cell::new(None) };
    static SHOWN: Cell<Option<Duration>> = const { Cell::new(None) };
}

unsafe extern "system" fn owner_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER && wp.0 == GIVE_UP_TIMER {
        unsafe {
            let _ = KillTimer(Some(hwnd), GIVE_UP_TIMER);
        }
        close_menu();
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Esc, which the menu's loop reads from any window of its thread.
fn close_menu() {
    let owner = HWND(OWNER.get() as *mut _);
    let _ = unsafe {
        PostMessageW(
            Some(owner),
            WM_KEYDOWN,
            WPARAM(VK_ESCAPE.0 as usize),
            LPARAM(0),
        )
    };
}

/// The menu window appeared: note the time and close it.
unsafe extern "system" fn shown(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW.0 || SHOWN.get().is_some() {
        return;
    }
    let mut class = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    if String::from_utf16_lossy(&class[..len]) != MENU_CLASS {
        return;
    }
    if let Some(started) = STARTED.get() {
        SHOWN.set(Some(started.elapsed()));
    }
    close_menu();
}

fn pump(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < end {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn main() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_COUNT);
    let owner = unsafe {
        let module = GetModuleHandleW(None).unwrap();
        let class = w!("DropdownOpenTimeOwner");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(owner_proc),
            hInstance: module.into(),
            lpszClassName: class,
            ..Default::default()
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("owner"),
            WS_POPUP | WS_VISIBLE,
            100,
            100,
            300,
            200,
            None,
            None,
            Some(module.into()),
            None,
        )
        .unwrap()
    };
    OWNER.set(owner.0 as isize);
    unsafe {
        let _ = SetForegroundWindow(owner);
    }
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(shown),
            std::process::id(),
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    pump(500);
    let version = "Scout 0.1.0".to_string();
    let rows = [
        Row::item("Start with Windows").checked(true),
        Row::item(sill::about::EDIT_SETTINGS),
        Row::item("Keyboard shortcuts"),
        Row::item("Open log"),
        Row::item("Copy diagnostics"),
        Row::disabled(&version),
        Row::Separator,
        Row::item("Quit Scout"),
    ];
    let mut times = Vec::with_capacity(count);
    for i in 0..WARMUP + count {
        SHOWN.set(None);
        unsafe { SetTimer(Some(owner), GIVE_UP_TIMER, GIVE_UP_MS, None) };
        STARTED.set(Some(Instant::now()));
        let picked = show(owner, (400, 300), &rows);
        unsafe {
            let _ = KillTimer(Some(owner), GIVE_UP_TIMER);
        }
        assert!(matches!(picked, Ok(None)), "{picked:?}");
        match SHOWN.get() {
            Some(open) if i >= WARMUP => times.push(open.as_secs_f64() * 1000.0),
            Some(_) => {}
            None => eprintln!("open {i}: closed before it showed"),
        }
        pump(REST_MS);
    }
    let _ = unsafe { UnhookWinEvent(hook) };
    times.sort_by(f64::total_cmp);
    if times.is_empty() {
        eprintln!("no open was timed");
        std::process::exit(1);
    }
    let at = |q: f64| times[((times.len() - 1) as f64 * q).round() as usize];
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    println!(
        "dropdown open, {} opens: median {:.2} ms, p90 {:.2} ms, mean {:.2} ms, min {:.2} ms, max {:.2} ms",
        times.len(),
        at(0.5),
        at(0.9),
        mean,
        times[0],
        times[times.len() - 1]
    );
}
