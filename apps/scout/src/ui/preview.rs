//! Scout's side of the preview card: its spacing beside the popup and how a file becomes a card. The card itself
//! (windows, motion, drawing, input, and the beside-the-host placement) is the shared `preview-card` crate, which
//! Peep and Stash use too.

use super::{
    host::{Event, WindowState},
    style::Palette,
};
use peep_viewer::Size;
use preview_card::{
    ActionSet, Card, Config, Look, Subject,
    place::{Beside, Layout, Spacing},
    sizes::{self, CardSizes},
};
use std::path::{Path, PathBuf};
use windows::{
    Win32::Foundation::{HWND, RECT},
    core::Result,
};

/// Scout's card, tagged with the file it shows.
pub type Preview = Card<PathBuf>;

/// The title row's actions Scout offers (`preview-card/docs/actions.md`): every one the card has.
pub const ACTIONS: ActionSet = ActionSet::FILE;

/// Scout's spacing around the card, in DIPs: 12 from the popup and the screen's sides, 40 from its top and bottom
/// (Stash's margin), at most 900 by 800, and not worth showing narrower than 240.
pub const SPACING: Spacing = Spacing {
    gap: 12.0,
    side_margin: 12.0,
    vertical_margin: 40.0,
    max_room: Size { w: 900.0, h: 800.0 },
    min_width: 240.0,
};

/// The card beside the popup at `popup` (physical pixels on the monitor `monitor` with work area `work`).
pub fn beside(monitor: RECT, work: RECT, popup: RECT, scale: f32) -> Beside {
    Beside {
        monitor,
        work,
        host: popup,
        scale,
        spacing: SPACING,
        chosen: None,
    }
}

/// The settings key holding the card sizes, camelCase like the rest of Scout's file.
const CARD_SIZES: &str = "cardSizes";

/// The card sizes the user gave each kind of file, from Scout's settings file.
fn card_sizes() -> CardSizes {
    crate::config::settings_path()
        .map(|path| sizes::read(&path, CARD_SIZES))
        .unwrap_or_default()
}

/// Builds the card for `path`, hidden, and posts `reveal` (with the card's token) to `host` once its first frame has
/// committed.
pub fn open(
    queue: &WindowState,
    host: HWND,
    reveal: u32,
    path: &Path,
    palette: &Palette,
    layout: Layout,
) -> Result<Preview> {
    // The popup drops its cards before its window state, so this pointer outlives every card and so every window
    // that calls the sink.
    let queue: *const WindowState = queue;
    let config = Config {
        reveal: Some((host, reveal)),
        look: Look::glass(palette.tint, palette.rim),
        activates: false,
        full_screen: false,
        app_name: Some("Scout"),
        sizes: card_sizes(),
        sized: Box::new(|slot, size| {
            let saved = crate::config::settings_path()
                .ok_or_else(|| std::io::Error::other("APPDATA is not set"))
                .and_then(|path| sizes::save(&path, CARD_SIZES, slot, size));
            if let Err(error) = saved {
                super::log(&format!("preview: couldn't save the card size: {error}"));
            }
        }),
        around_drag: Box::new(|_| {}),
        keep_device: None,
        // SAFETY: see above.
        input: Box::new(move |input| unsafe { (*queue).push(Event::Card(input)) }),
        actions: ACTIONS,
        log: super::log,
    };
    Card::open(
        config,
        layout,
        Subject::file(path),
        path.to_path_buf(),
        |gfx| peep_viewer::open(gfx, path),
    )
}

/// Shows `path` in the open card, morphing it to the new file's size; `layout` is where the popup is now.
pub fn step(card: &mut Preview, path: &Path, layout: Layout) -> Result<()> {
    card.set_content(
        Subject::file(path),
        path.to_path_buf(),
        Some(layout),
        |gfx| peep_viewer::open(gfx, path),
    )
}

/// Run: `cargo test -p scout --bin scout -- --ignored --nocapture preview_memory_probe`.
#[cfg(test)]
mod memory_probe {
    use super::*;
    use crate::ui::{host::WindowState, style};
    use peep_viewer::Gfx;
    use std::time::Duration;
    use windows::Win32::System::{
        Ole::OleInitialize,
        ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        Threading::GetCurrentProcess,
        WinRT::{
            CreateDispatcherQueueController, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
            DispatcherQueueOptions,
        },
    };
    use windows::Win32::UI::WindowsAndMessaging::WM_APP;

    const MIB: f64 = 1024.0 * 1024.0;
    const BMP_WIDTH: u32 = 1600;
    const BMP_HEIGHT: u32 = 1000;

    fn mib(label: &str) {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        // PROCESS_MEMORY_COUNTERS_EX starts with a PROCESS_MEMORY_COUNTERS, which is what the call is declared to fill.
        unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                counters.cb,
            )
            .unwrap();
        }
        eprintln!(
            "{label:<28} private {:6.1} MiB   working set {:6.1} MiB",
            counters.PrivateUsage as f64 / MIB,
            counters.WorkingSetSize as f64 / MIB
        );
    }

    /// An uncompressed 24-bit BMP with a gradient, which WIC decodes like any photo.
    fn bmp() -> Vec<u8> {
        let row = (BMP_WIDTH * 3).next_multiple_of(4);
        let pixels = row * BMP_HEIGHT;
        let mut out = Vec::new();
        out.extend(b"BM");
        out.extend((54 + pixels).to_le_bytes());
        out.extend([0; 4]);
        out.extend(54u32.to_le_bytes());
        out.extend(40u32.to_le_bytes());
        out.extend(BMP_WIDTH.to_le_bytes());
        out.extend(BMP_HEIGHT.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(24u16.to_le_bytes());
        out.extend([0; 24]);
        for y in 0..BMP_HEIGHT {
            for x in 0..BMP_WIDTH {
                out.extend([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
            }
            out.extend(vec![0; (row - BMP_WIDTH * 3) as usize]);
        }
        out
    }

    /// A one-page PDF with a line of text, written by hand (the cross-reference table is rebuilt by readers).
    const PDF: &str = "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
        3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n\
        4 0 obj<</Length 44>>stream\nBT /F1 24 Tf 72 700 Td (Scout memory probe) Tj ET\nendstream endobj\n\
        5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\ntrailer<</Root 1 0 R/Size 6>>\n%%EOF\n";

    #[test]
    #[ignore = "reports memory; opens hidden cards and never shows one"]
    fn preview_memory_probe() {
        unsafe { OleInitialize(None).unwrap() };
        let _queue = unsafe {
            CreateDispatcherQueueController(DispatcherQueueOptions {
                dwSize: size_of::<DispatcherQueueOptions>() as u32,
                threadType: DQTYPE_THREAD_CURRENT,
                apartmentType: DQTAT_COM_NONE,
            })
            .unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        let notepad = std::path::Path::new(&std::env::var_os("SystemRoot").unwrap())
            .join("System32\\notepad.exe");
        let files = [
            ("image", dir.path().join("probe.bmp"), bmp()),
            ("pdf", dir.path().join("probe.pdf"), PDF.as_bytes().to_vec()),
            (
                "text",
                dir.path().join("probe.txt"),
                "line of text\n".repeat(400).into_bytes(),
            ),
            // The hex card, and the details card (a program: version, signature, imports).
            (
                "hex",
                dir.path().join("probe.bin"),
                (0..=255u8).cycle().take(64 * 1024).collect(),
            ),
            (
                "program",
                dir.path().join("probe.exe"),
                std::fs::read(notepad).unwrap(),
            ),
        ];
        for (_, path, bytes) in &files {
            std::fs::write(path, bytes).unwrap();
        }
        let palette = style::Palette::from(&sill::palette::read_accent_ladder().unwrap());
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let popup = RECT {
            left: 620,
            top: 275,
            right: 1300,
            bottom: 805,
        };
        let beside = beside(work, work, popup, 1.0);
        let queue = WindowState::new();

        mib("before any graphics");
        // What the popup itself loads (device and driver), so the card's own cost reads against it.
        let popup_like = crate::ui::graphics::Graphics::new(HWND::default());
        drop(popup_like);
        eprintln!("{}", sill::memory::finish_idle_release());
        mib("after popup graphics");
        let gfx = Gfx::new().unwrap();
        mib("viewer Gfx created");
        std::thread::sleep(Duration::from_secs(3));
        mib("... after font warm-up");
        drop(gfx);
        mib("viewer Gfx dropped");
        for (kind, path, _) in &files {
            let layout = beside.layout().unwrap_or_else(|| panic!("{kind}: no room"));
            let card = open(&queue, HWND::default(), WM_APP, path, &palette, layout)
                .unwrap_or_else(|e| panic!("{kind}: {e}"));
            mib(&format!("{kind} card open"));
            drop(card);
            mib(&format!("{kind} card dropped"));
        }
        eprintln!("{}", sill::memory::finish_idle_release());
        mib("after the idle release");
    }
}
