# Contributing

Bug reports are welcome on the [Issues page](https://github.com/dante32683/windowsill/issues). For a larger change, open
an issue before you start on it. I may have notes on it already, or be working on it.

## Sending a pull request

1. Fork the repository on GitHub, clone your fork, and make a branch for your change.
2. Make the change. Keep it to one feature or fix, and leave out unrelated cleanup and reformatting.
3. Add tests for the parts that can be tested, and update the app's README or [docs/settings.md](docs/settings.md) if
   what they say has changed.
4. Run [the checks](#checking-a-change) for each crate you changed, then [install your build](docs/install.md) and try
   it.
5. Push the branch to your fork and open a pull request into `main` here. Say what changed and why, and what you
   tested it on (for Scout, include the kinds of drives). Add a screenshot if it looks different.

It's fine to open a draft early if you want an opinion before you finish. Using AI is fine too, since most of this code
was written that way. Have it read this file first, and read and test what it wrote before you send it.

I'll review it and merge it on GitHub, so the commits stay under your name. It reaches everyone else in the next release.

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

## Code rules

- Each app has to install and work without the others. Put shared code in a crate, and don't start one app from another.
- Scout's index service runs as SYSTEM, so it can see everyone's files. Search results can only include files the person
  searching is allowed to see.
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
