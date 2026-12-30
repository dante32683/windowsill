//! Shows the shortcut card with Glimpse's default keys for a few seconds, to look at it without an app:
//! `cargo run -p sill --example shortcut_card [seconds]`.
use sill::shortcuts::{Shortcut, show};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// How long the card stays when no time is given.
const DEFAULT_SECONDS: u64 = 4;

fn main() {
    // The apps' manifests make them per-monitor aware; an example has no manifest.
    // SAFETY: a process-wide setting made before any window exists.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let seconds = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SECONDS);
    show(
        "Glimpse",
        vec![
            Shortcut::new("Screenshot", "Win+Shift+S"),
            Shortcut::new("Screenshot", "Print Screen"),
            Shortcut::new("Capture in 3 s", "Ctrl+Print Screen"),
            Shortcut::new("Record the screen", "Win+Shift+R"),
            Shortcut::new("Pick a color", "Alt+Shift+C"),
        ],
        |line| eprintln!("{line}"),
    );
    std::thread::sleep(std::time::Duration::from_secs(seconds));
}
