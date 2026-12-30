//! Opens and dismisses the dropdown many times and prints this process's memory after each, to see whether a closed
//! menu leaves anything behind: `cargo run --release -p sill --example dropdown_memory [count] [variant]`.
//! Variants: `menu` (the real `dropdown::show`), `device` (only a compositor and its software device), `compositor`.
use sill::dropdown::{Row, show};
use std::time::{Duration, Instant};
use windows::{
    UI::Composition::Compositor,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const ESC_TIMER: usize = 1;

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER && wp.0 == ESC_TIMER {
        unsafe {
            let _ = KillTimer(Some(hwnd), ESC_TIMER);
            let _ = PostMessageW(
                Some(hwnd),
                WM_KEYDOWN,
                WPARAM(VK_ESCAPE.0 as usize),
                LPARAM(0),
            );
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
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
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn mib(bytes: u64) -> f64 {
    (bytes as f64 / 1048576.0 * 10.0).round() / 10.0
}

fn report(i: usize) {
    let private = sill::memory::usage().map_or(0, |u| u.private_bytes);
    let heap = sill::memory::heap_usage();
    sill::memory::release_free_heap();
    let after = sill::memory::usage().map_or(0, |u| u.private_bytes);
    println!(
        "{i:3}: private {} MiB, heap live {} committed {} MiB, after heap release {} MiB",
        mib(private),
        mib(heap.allocated_bytes),
        mib(heap.committed_bytes),
        mib(after)
    );
}

fn main() {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let count: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let variant = std::env::args().nth(2).unwrap_or_else(|| "menu".into());
    let owner = unsafe {
        let module = GetModuleHandleW(None).unwrap();
        let class = w!("DropdownMemoryOwner");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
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
    unsafe {
        let _ = SetForegroundWindow(owner);
    }
    // A dispatcher queue for the compositor variants, as the apps have.
    let _queue = unsafe {
        windows::Win32::System::WinRT::CreateDispatcherQueueController(
            windows::Win32::System::WinRT::DispatcherQueueOptions {
                dwSize: size_of::<windows::Win32::System::WinRT::DispatcherQueueOptions>() as u32,
                threadType: windows::Win32::System::WinRT::DQTYPE_THREAD_CURRENT,
                apartmentType: windows::Win32::System::WinRT::DQTAT_COM_NONE,
            },
        )
    }
    .unwrap();
    // The app's own compositor and software device, as Scout's popup holds them.
    let app = Compositor::new().unwrap();
    let _app_device = sill::gfx::composition_device(&app, sill::gfx::Renderer::Software).unwrap();
    pump(500);
    println!("variant {variant}");
    report(0);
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
    for i in 1..=count {
        match variant.as_str() {
            "menu" => {
                unsafe { SetTimer(Some(owner), ESC_TIMER, 300, None) };
                let picked = show(owner, (400, 300), &rows);
                assert!(matches!(picked, Ok(None)), "{picked:?}");
            }
            "device" => {
                let c = Compositor::new().unwrap();
                let d = sill::gfx::composition_device(&c, sill::gfx::Renderer::Software).unwrap();
                pump(50);
                drop(d);
                drop(c);
            }
            _ => {
                let c = Compositor::new().unwrap();
                pump(50);
                drop(c);
            }
        }
        pump(400);
        report(i);
    }
}
