//! Reading a popup's code back into memory in one batch when its hotkey arrives, instead of a page at a time.
//!
//! A resident app that sat hidden has had its code pages trimmed, and on a loaded machine Windows reuses them, so
//! the next open faults each page back in from disk, one read at a time behind whatever else the disk is doing. In
//! the VM under build+disk (2026-11-18, WPR's disk I/O, `docs/performance.md`, Popups under load) a traced cold
//! Scout open faulted about 30 pages of the graphics stack in a row (Direct3D's software rasterizer, Direct2D,
//! DirectWrite, CoreMessaging, DXGI), and single page reads in the same load took up to 370 ms, which fits the cold
//! opens of 0.87 s and 3.6 s that weren't traced. [`popup_code`] asks Windows for all of those images at once
//! (`PrefetchVirtualMemory`, which issues "large, concurrent I/O requests where possible", Microsoft Learn) on a
//! short-lived thread, so the window thread's own faults find the pages already read or in flight.
//!
//! Memory: the pages are file-backed and shared. Windows caches them without adding them to the working set and
//! drops them first under pressure, so this adds no private memory. When the pages are still resident, which is
//! nearly always, the call reads nothing.

use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::Instant,
};

use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        System::{
            LibraryLoader::GetModuleHandleExW,
            Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY},
            ProcessStatus::{GetModuleInformation, MODULEINFO},
            Threading::GetCurrentProcess,
        },
    },
    core::PCWSTR,
    core::w,
};

/// The images a popup's first frame runs through, from the hard faults of cold opens under load (above). Only
/// images already loaded are read; none is loaded for this.
const POPUP_IMAGES: [PCWSTR; 8] = [
    w!("d3d10warp.dll"),
    w!("d3d11.dll"),
    w!("dxgi.dll"),
    w!("d2d1.dll"),
    w!("DWrite.dll"),
    w!("CoreMessaging.dll"),
    w!("CoreUIComponents.dll"),
    w!("dwmapi.dll"),
];

/// A prefetch slower than this is worth a log line: it means the disk was the wait.
const SLOW_MS: f64 = 50.0;

/// Which of [`POPUP_IMAGES`] the last logged prefetch found loaded (bit i for image i), or `NOT_LOGGED`. An app that
/// released its graphics while idle may have unloaded some of them, and then a cold open's prefetch reads only what
/// is left; a line each time the set changes says which (open work: what the prefetch saves).
static FOUND: AtomicU32 = AtomicU32::new(NOT_LOGGED);
const NOT_LOGGED: u32 = u32::MAX;

/// Starts reading the app's own image and [`POPUP_IMAGES`] back into memory, on a thread of its own; returns at once.
/// Call it as a popup's hotkey arrives, before the window thread builds or draws anything.
pub fn popup_code() {
    // A refused thread (no memory for its stack) only loses the hint.
    let _ = std::thread::Builder::new()
        .name("prefetch".into())
        .spawn(read_images);
}

fn read_images() {
    let started = Instant::now();
    let mut held: Vec<HMODULE> = Vec::with_capacity(POPUP_IMAGES.len() + 1);
    let mut ranges: Vec<WIN32_MEMORY_RANGE_ENTRY> = Vec::with_capacity(POPUP_IMAGES.len() + 1);
    let mut found = 0u32;
    for (index, name) in [PCWSTR::null()].into_iter().chain(POPUP_IMAGES).enumerate() {
        let mut module = HMODULE::default();
        // SAFETY: looks up an already loaded image (null: the exe) and takes a reference, so it can't unload while
        // it is read; released below.
        if unsafe { GetModuleHandleExW(0, name, &mut module) }.is_err() {
            continue;
        }
        if index > 0 {
            found |= 1 << (index - 1);
        }
        held.push(module);
        let mut info = MODULEINFO::default();
        // SAFETY: fills `info` for a module this process holds.
        if unsafe {
            GetModuleInformation(
                GetCurrentProcess(),
                module,
                &mut info,
                size_of::<MODULEINFO>() as u32,
            )
        }
        .is_ok()
        {
            ranges.push(WIN32_MEMORY_RANGE_ENTRY {
                VirtualAddress: info.lpBaseOfDll,
                NumberOfBytes: info.SizeOfImage as usize,
            });
        }
    }
    // SAFETY: every range is a whole image this process holds a reference to. A hint: a refusal (low memory) changes
    // nothing but the speed.
    let _ = unsafe { PrefetchVirtualMemory(GetCurrentProcess(), &ranges, 0) };
    for module in held {
        // SAFETY: the reference taken above.
        let _ = unsafe { FreeLibrary(module) };
    }
    note_found(found);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    if ms > SLOW_MS {
        let mib = ranges
            .iter()
            .map(|range| range.NumberOfBytes)
            .sum::<usize>() as f64
            / (1024.0 * 1024.0);
        crate::log::note(&format!(
            "prefetch: {} images, {mib:.1} MiB, in {ms:.0} ms",
            ranges.len()
        ));
    }
}

/// Logs which images the prefetch found loaded, the first time and whenever that set changes.
fn note_found(found: u32) {
    if FOUND.swap(found, Ordering::Relaxed) == found {
        return;
    }
    let missing: Vec<String> = POPUP_IMAGES
        .iter()
        .enumerate()
        .filter(|(index, _)| found & (1 << index) == 0)
        // SAFETY: each name is a `w!` literal, nul-terminated and static.
        .map(|(_, name)| unsafe { name.to_string() }.unwrap_or_default())
        .collect();
    let loaded = POPUP_IMAGES.len() - missing.len();
    let line = if missing.is_empty() {
        format!("prefetch: the exe and all {loaded} graphics images are loaded")
    } else {
        format!(
            "prefetch: the exe and {loaded} graphics images are loaded; not loaded: {}",
            missing.join(", ")
        )
    };
    crate::log::note(&line);
}
