# Contributing

Bug reports are welcome on the [Issues page](https://github.com/dante32683/windowsill/issues). For a larger change, open
an issue before you start on it.

## Where things are

The repository is one Cargo workspace.

- `apps/` has the six apps. Each folder has its own README and scripts.
- `crates/` has the code they share. `sill` is the UI crate, and [docs/architecture.md](docs/architecture.md) says what
  is in it and in the others.
- `installer/` has the suite installer, and `scripts/` the checks and the install modules.
- `tools/` has the build recipes for ffmpeg and libheif.

## Building

You need Windows 11 24H2 or later, Rust, and the MSVC build tools. Build one app at a time. `--workspace` would
build Flip's codecs into its small Explorer extension.

```powershell
cargo build --release -p peep
cargo build --release -p flip-shell --no-default-features   # Flip's Explorer extension
```

[docs/install.md](docs/install.md) covers installing what you built.

## Checking a change

`scripts/check.ps1` runs the formatting check, Clippy, the tests, and a few checks specific to this project. It needs PowerShell 7,
Python 3, and Git.

```powershell
pwsh -NoProfile -File scripts/check.ps1 -Package peep   # one or more crates
pwsh -NoProfile -File scripts/check.ps1                 # everything (this uses a lot of memory)
```

Tests named `desktop_*` open real windows, so you have to be signed in for them. `-NoDesktop` skips them. The `smoke.ps1`
scripts use the real mouse and keyboard, so don't touch the PC while one is running.

If your change is visible, try it on screen too and say in the pull request what you checked.

## Code rules

- Each app has to install and work without the others. Put shared code in a crate, and don't start one app from another.
- `sill` can't depend on an app, a codec, or an SDK.
- The `windows` crates have one version, set in the root `Cargo.toml`. Members use `workspace = true`.
- Release builds keep `panic = "unwind"`, because Flip's Explorer extension catches panics.
- Keep `unsafe` in small wrappers with a `SAFETY` comment, and keep source files under 1,000 lines.
- Give constants a name, and say in a comment where the value came from.
- In a test, a timeout is only there to end a hang. Use the crate's `UNHURRIED` limit for that, and count work instead
  of timing it.

Some comments mention files that aren't here, like `docs/decisions.md`, `docs/performance.md`, and the apps'
`design.md`. Those are my working notes. If you need something from one, ask in an issue.

Contributions are licensed the same way as the project, under MIT or Apache-2.0.
