# windowsill architecture

The crates in the workspace and what each one is for.

## Apps

- `apps/banners`: notification banners (`banners`).
- `apps/flip`: file converter. `flip` is the engine and CLI, `gui/` is `flip-window` (`flipw.exe`), and `shell/` is
  `flip-shell`, the Explorer DLL.
- `apps/glimpse`: screenshots and screen recording (`glimpse`).
- `apps/peep`: Space-to-preview (`peep`); `viewer/` is `peep-viewer`, which the preview card draws with.
- `apps/scout`: file search (`scout`); `index/` is `scout-index`, its default index (a SYSTEM service).
- `apps/stash`: clipboard history (`stash`).

## Shared crates

- `crates/markup`: OCR and the windowless markup canvas (`Layer`, `Painter`, `ViewMap`) the preview card edits with.
- `crates/trim`: Trim's core; `crates/trim-win`: its cutters (ffmpeg, `MediaComposition`) and `trim_file`.
- `crates/preview-card`: the one preview card Peep, Scout, and Stash share (window, title row, motion, resize,
  drag-out, placement), drawing through `peep-viewer`. Interface: its `src/lib.rs`.
- `crates/sill`: the shared UI crate. It depends on no app, `peep-viewer`, codec, or SDK. Its modules:
  - `about`: the menus' Open log, Copy diagnostics, and version line.
  - `clipboard`: copying text, plainly or marked private (out of clipboard history and cloud sync).
  - `backdrop`, `glass`, `shadow` (the popups' own theme shadow), `shape`, `palette`.
  - `button`: every button's hover and press fills. `chips`, `close_chip`, `tip`.
  - `commit`: waits a short time for a window's first frame before showing it.
  - `dropdown`: the suite's own menu (More, row, and card menus). `menu`: dark Windows menus, for tray menus.
  - `event_loop`, `message`, `pointer`, `scroll`, `motion`.
  - `file`: `write_atomic`.
  - `hook`: the keyboard-hook thread, reinstalled after a pause; `hook::mask`, the Start-menu mask.
  - `hotkey`: settable keys and chords (parsing, matching, `RegisterHotKey`).
  - `job`: child processes in or joined to a Job Object (piped output, a memory limit, a lowered token from
    `low_rights`, killed with the host).
  - `gfx`: a window's Direct3D device (software for popups).
  - `latency`: input-to-frame timing and motion pacing, logged for `scripts/perf/`.
  - `launch`, `memory`, `prefetch`, `priority`, `smoke`.
  - `log`: every app's stamped, rotating log.
  - `recycle`: quiet restart once idle after GPU use.
  - `shortcuts`: the shortcut card.
  - `single`: which window is the running copy (the host window's process image, not a mutex name), and the claim a copy holds.
  - `startup`: the Run value.
  - `supervise`: crash and recycle restart for the resident apps.
  - `uiaccess`: front-to-resident hand-off.
  - `update`: the daily notify-only release check and `SUITE_VERSION`.

## Other folders

- `installer/`: the suite installer (Inno Setup) and its build script; `docs/install.md`, The suite installer.
- `scripts/`: the checks and the install modules.
