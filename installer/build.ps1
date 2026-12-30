# Builds the suite installer, installer\out\windowsill-<version>-setup.exe, from a release build. Run it on a PC with
# the Windows SDK and Inno Setup 6 (docs/install.md, "The suite installer"):
#   pwsh -NoProfile -File installer/build.ps1 [-NoBuild] [-BundleCache <folder>]
# -NoBuild takes target\release as it is. -BundleCache is where Resolve-Bundle finds the native bundles (default
# %LOCALAPPDATA%\windowsill\bundles; pass a folder of verified copies on a PC without gh). The version comes from
# sill::update::SUITE_VERSION, the one home of the release version.
# -VcRedist is the Visual C++ runtime installer to bundle (default: the newest vc_redist.x64.exe of the build
# machine's Visual Studio, which matches the toolset the exes link against). A clean Windows lacks the runtime,
# and every exe here links it dynamically (docs/testing.md, Testing in the VM).
param([switch]$NoBuild, [string]$BundleCache, [string]$VcRedist)
$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot
$out = Join-Path $PSScriptRoot 'out'
$stage = Join-Path $out 'stage'
Import-Module (Join-Path $repo 'scripts\bundles.psm1') -Force

# One build per package, as AGENTS.md has it: never --workspace, and flip-shell on its own without default
# features so Flip's codecs don't unify into it.
$builds = @(
    @('-p', 'peep'), @('-p', 'glimpse'), @('-p', 'stash'), @('-p', 'scout'), @('-p', 'scout-index-service'),
    @('-p', 'banners'), @('-p', 'flip', '-p', 'flip-window'), @('-p', 'flip-shell', '--no-default-features')
)
$binaries = 'peep.exe', 'glimpse.exe', 'stash.exe', 'scout.exe', 'scout-cli.exe', 'scout-index.exe', 'banners.exe',
    'flip.exe', 'flipw.exe', 'flip_shell.dll'
# Repo files the payload carries, in the repo's layout so each script finds its siblings (installer/setup.ps1).
$files = @(
    'scripts\uiaccess-install.psm1', 'scripts\identity-package.psm1', 'scripts\bundles.psm1', 'scripts\start-menu.psm1',
    'tools\bundles.json',
    'installer\setup.ps1', 'installer\remove.ps1',
    'apps\peep\scripts\install.ps1', 'apps\glimpse\scripts\install.ps1', 'apps\stash\scripts\install.ps1',
    'apps\scout\scripts\install.ps1', 'apps\scout\scripts\install-index.ps1', 'apps\scout\scripts\defender-exclusion.ps1',
    'apps\banners\scripts\install.ps1', 'apps\banners\scripts\native-settings.psm1', 'apps\flip\scripts\install.ps1', 'apps\flip\scripts\uninstall.ps1',
    'LICENSE-MIT', 'LICENSE-APACHE', 'THIRD-PARTY-NOTICES.md'
)
$folders = 'apps\banners\pkg', 'apps\banners\assets\themes', 'apps\flip\pkg'
# Banners' and Flip's identity packages, packed here with the SDK's makeappx (a clean Windows has none) and shipped
# unsigned beside the exes; each install signs its copy with a throwaway certificate (scripts/identity-package.psm1).
$identityPackages = [ordered]@{ 'DanteMartin.Banners.msix' = 'apps\banners\pkg'; 'DanteMartin.Flip.msix' = 'apps\flip\pkg' }
Import-Module (Join-Path $repo 'scripts\identity-package.psm1') -Force

$source = Get-Content -Raw -LiteralPath (Join-Path $repo 'crates\sill\src\update.rs')
if ($source -notmatch 'pub const SUITE_VERSION: &str = "([^"]+)";') { throw 'crates/sill/src/update.rs has no SUITE_VERSION.' }
$version = $Matches[1]
# Windows file versions are four numbers (docs/decisions.md, 2026-11-16: 1.0.0-beta.1 is 1.0.0.0).
if ($version -notmatch '^(\d+)\.(\d+)\.(\d+)') { throw "SUITE_VERSION $version doesn't start with three numbers." }
$fileVersion = "$($Matches[1]).$($Matches[2]).$($Matches[3]).0"

$iscc = @(
    (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
    (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $iscc) { $iscc = (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source }
if (-not $iscc) { throw 'Inno Setup 6 is not installed: winget install --id JRSoftware.InnoSetup -e' }

# Panic messages carry source paths, which on a build machine include the account's folder name. The public exes name
# only the crate, the toolchain, or the repo.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$sourceNames = [ordered]@{ $cargoHome = 'cargo'; "$(rustc --print sysroot)" = 'rust'; "$repo" = 'windowsill' }

if (-not $NoBuild) {
    Push-Location $repo
    $flagsBefore = $env:CARGO_ENCODED_RUSTFLAGS
    # Cargo splits this variable on the unit separator, so a path may hold spaces.
    $env:CARGO_ENCODED_RUSTFLAGS = @($sourceNames.Keys | ForEach-Object { "--remap-path-prefix=$_=$($sourceNames[$_])" }) -join [char]0x1f
    try {
        foreach ($arguments in $builds) {
            "cargo build --release $($arguments -join ' ')"
            & cargo build --release @arguments
            if ($LASTEXITCODE) { throw "cargo build --release $($arguments -join ' ') failed" }
        }
    } finally {
        $env:CARGO_ENCODED_RUSTFLAGS = $flagsBefore
        Pop-Location
    }
}
foreach ($name in $binaries) {
    $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes((Join-Path $repo "target\release\$name")))
    if ($text.Contains($env:USERPROFILE, [StringComparison]::OrdinalIgnoreCase)) { throw "$name names this account's folder; build it without -NoBuild." }
}

if (-not $VcRedist) {
    $VcRedist = Get-ChildItem 'C:\Program Files*\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\vc_redist.x64.exe' -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.VersionInfo.ProductVersion } | Select-Object -Last 1 -ExpandProperty FullName
}
if (-not $VcRedist -or -not (Test-Path -LiteralPath $VcRedist)) { throw 'No vc_redist.x64.exe found; install Visual Studio''s C++ tools or pass -VcRedist.' }
# The runtime's version, so Setup runs it only on a machine whose runtime is older (its registry Major, Minor, Bld).
$vcVersion = [version](Get-Item -LiteralPath $VcRedist).VersionInfo.ProductVersion

$cache = @{}
if ($BundleCache) { $cache.Cache = $BundleCache }
$bundles = [ordered]@{ ffmpeg = (Resolve-Bundle ffmpeg @cache); libheif = (Resolve-Bundle libheif @cache) }

if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
foreach ($binary in $binaries) {
    $from = Join-Path $repo "target\release\$binary"
    if (-not (Test-Path -LiteralPath $from)) { throw "target\release has no $binary; build without -NoBuild." }
    New-Item -ItemType Directory -Force -Path (Join-Path $stage 'target\release') | Out-Null
    Copy-Item -LiteralPath $from -Destination (Join-Path $stage 'target\release')
}
foreach ($package in $identityPackages.Keys) {
    New-IdentityPackage -Source (Join-Path $repo $identityPackages[$package]) -Destination (Join-Path $stage "target\release\$package") | Out-Null
}
foreach ($file in $files) {
    $to = Join-Path $stage $file
    New-Item -ItemType Directory -Force -Path (Split-Path $to) | Out-Null
    Copy-Item -LiteralPath (Join-Path $repo $file) -Destination $to
}
foreach ($folder in $folders) {
    $to = Join-Path $stage $folder
    New-Item -ItemType Directory -Force -Path (Split-Path $to) | Out-Null
    Copy-Item -LiteralPath (Join-Path $repo $folder) -Destination $to -Recurse
}
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'vcredist') | Out-Null
Copy-Item -LiteralPath $VcRedist -Destination (Join-Path $stage 'vcredist\vc_redist.x64.exe')
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'bundles') | Out-Null
foreach ($name in $bundles.Keys) {
    Copy-Item -LiteralPath $bundles[$name] -Destination (Join-Path $stage "bundles\$name") -Recurse
}

$commit = (git -C $repo rev-parse --short HEAD)
"Compiling windowsill $version (file version $fileVersion) from $commit"
"Bundling the Visual C++ runtime $vcVersion from $VcRedist"
& $iscc /Qp "/DStage=$stage" "/DAppVersion=$version" "/DFileVersion=$fileVersion" "/DVcMinor=$($vcVersion.Minor)" "/DVcBuild=$($vcVersion.Build)" (Join-Path $PSScriptRoot 'windowsill.iss')
if ($LASTEXITCODE) { throw "ISCC failed ($LASTEXITCODE)" }
$setup = Join-Path $out "windowsill-$version-setup.exe"
if (-not (Test-Path -LiteralPath $setup)) { throw "ISCC didn't write $setup" }
"Built $setup ($([math]::Round((Get-Item $setup).Length / 1MB, 1)) MB), SHA-256 $((Get-FileHash -LiteralPath $setup).Hash)"
