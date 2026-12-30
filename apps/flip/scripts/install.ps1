# Installs Flip for the current Windows user in %LOCALAPPDATA%\Programs\Flip\versions\<id> and registers its identity
# package (the Explorer menu's packaged COM server and verb) with that folder as its external location.
# Run from an elevated shell (the package is signed with a certificate the machine trusts); Developer Mode isn't
# needed. Run on the chosen build machine, or use -NoBuild (with -BinaryDirectory, or this checkout's target\release
# holding a copied build) to register existing output, as the other apps' install scripts do.
# The identity package (pkg\: the manifest and its assets) is packed with the Windows SDK's makeappx into
# target\release\DanteMartin.Flip.msix unless -IdentityPackage gives one (the suite installer's, built at release
# time), then signed with a throwaway certificate (scripts/identity-package.psm1).
[CmdletBinding()]
param(
    # -SkipBuild is the switch's earlier name, kept for older command lines.
    [Alias('SkipBuild')][switch]$NoBuild,
    [string]$BinaryDirectory,
    # The unsigned identity package. Unset: packed from pkg\ with makeappx.
    [string]$IdentityPackage,
    # The libheif bundle (libheif.dll, its codec DLLs, SHA256SUMS, and license notices), as
    # tools/libheif/build.sh writes it. Flip loads libheif.dll from beside flip.exe for HEIC and AVIF.
    # Unset: the pinned bundle from tools/bundles.json, through the cache (scripts/bundles.psm1).
    [string]$HeifDirectory,
    # The ffmpeg bundle (ffmpeg.exe, ffprobe.exe, SHA256SUMS, and license notices), as tools/ffmpeg/build.sh
    # writes it. Flip runs them from beside flip.exe for media. Unset: the pinned bundle, as for libheif.
    [string]$FfmpegDirectory
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$workspace = Split-Path (Split-Path $root)  # windowsill root: Cargo.lock and target\ live here
Import-Module (Join-Path $workspace 'scripts\bundles.psm1') -Force
Import-Module (Join-Path $workspace 'scripts\identity-package.psm1') -Force
Assert-IdentityElevated
$name = 'DanteMartin.Flip'
# Windows 11 24H2, the suite's minimum (docs/decisions.md, 2026-12-19).
if ([Environment]::OSVersion.Version.Build -lt 26100) { throw 'Flip needs Windows 11 24H2 or later.' }
if (-not $BinaryDirectory) { $BinaryDirectory = Join-Path $workspace 'target\release' }
$BinaryDirectory = [IO.Path]::GetFullPath($BinaryDirectory)

function Wait-ForBuildSlot {
    $reported = $false
    $buildWait = [Diagnostics.Stopwatch]::StartNew()
    $buildWaitLimit = [TimeSpan]::FromMinutes(10)
    while (@(Get-Process cargo, rustc, java -ErrorAction SilentlyContinue).Count) {
        if ($buildWait.Elapsed -ge $buildWaitLimit) {
            throw 'Waited ten minutes for a build slot. Let the other build finish, and rerun the installer.'
        }
        if (-not $reported) {
            Write-Host 'Waiting for the other Rust or Java build before building Flip.'
            $reported = $true
        }
        Start-Sleep -Seconds 2
    }
}
if (-not $NoBuild) {
    Wait-ForBuildSlot
    Push-Location $workspace
    try {
        # Separate invocations prevent workspace feature unification from pulling
        # the engine's codecs into the shell dependency build.
        & cargo build --release -p flip -p flip-window -j 4
        if ($LASTEXITCODE) { throw "Flip build failed ($LASTEXITCODE)." }
        Wait-ForBuildSlot
        & cargo build --release -p flip-shell --no-default-features -j 4
        if ($LASTEXITCODE) { throw "Shell build failed ($LASTEXITCODE)." }
    } finally { Pop-Location }
}
foreach ($file in 'flip.exe', 'flipw.exe', 'flip_shell.dll') {
    if (-not (Test-Path -LiteralPath (Join-Path $BinaryDirectory $file) -PathType Leaf)) {
        throw "Missing $file in $BinaryDirectory. Build the release workspace first."
    }
}
if (-not $IdentityPackage) {
    $IdentityPackage = New-IdentityPackage -Source (Join-Path $root 'pkg') -Destination (Join-Path $workspace "target\release\$name.msix")
}
if (-not (Test-Path -LiteralPath $IdentityPackage -PathType Leaf)) { throw "No identity package at $IdentityPackage." }
if (-not $HeifDirectory) { $HeifDirectory = Resolve-Bundle libheif }
if (-not $FfmpegDirectory) { $FfmpegDirectory = Resolve-Bundle ffmpeg }
$HeifDirectory = [IO.Path]::GetFullPath($HeifDirectory)
$FfmpegDirectory = [IO.Path]::GetFullPath($FfmpegDirectory)
$heifFiles = @(Get-CheckedBundleFiles $HeifDirectory '.dll' 'libheif.dll' ('DLL-LICENSES.md', 'licenses') 'libheif')
$ffmpegFiles = @(Get-CheckedFfmpeg $FfmpegDirectory)

# Stage a complete version before changing registration. A loaded old DLL can
# remain in use; neither staging nor rollback overwrites its files.
$installRoot = Join-Path $env:LOCALAPPDATA 'Programs\Flip'
$currentFile = Join-Path $installRoot 'current.json'
$existing = Get-AppxPackage -Name $name
$previous = $null
if ($existing) {
    if (Test-Path -LiteralPath $currentFile) {
        $previous = Get-Content -LiteralPath $currentFile -Raw | ConvertFrom-Json
    } else {
        # Compatibility with the original stable-directory installer.
        $previous = [pscustomobject]@{
            manifest = Join-Path $installRoot 'pkg\AppxManifest.xml'
            external = $installRoot
        }
    }
    # current.json names the signed package (`package`) since installs sign it, or the loose manifest (`manifest`)
    # of a Developer Mode install before that; a rollback registers whichever it is.
    $previousSource = if ($previous.PSObject.Properties['package']) { $previous.package } else { $previous.manifest }
    if (-not (Test-Path -LiteralPath $previousSource -PathType Leaf)) {
        throw "The current Flip package $previousSource is missing; registration was left unchanged."
    }
}
# Registers the previous version again, from its signed package or (a Developer Mode install) its loose manifest.
function Register-Previous {
    if ($previous.PSObject.Properties['package']) {
        Add-AppxPackage -Path $previous.package -ExternalLocation $previous.external
    } else {
        Add-AppxPackage -Register $previous.manifest -ExternalLocation $previous.external
    }
}
$versionRoot = Join-Path $installRoot (Join-Path 'versions' ([Guid]::NewGuid().ToString('N')))
$signedPackage = Join-Path $versionRoot 'identity.msix'
$thumbprint = $null
# Cleanup only this invocation's GUID stage, after it is proven unregistered.
function Remove-FlipStage {
    $checkedStage = [IO.Path]::GetFullPath($versionRoot)
    $expectedParent = [IO.Path]::GetFullPath((Join-Path $installRoot 'versions'))
    $stageId = [Guid]::Empty
    if ([IO.Path]::GetDirectoryName($checkedStage) -ne $expectedParent -or
        -not [Guid]::TryParseExact([IO.Path]::GetFileName($checkedStage), 'N', [ref]$stageId)) {
        throw "Unsafe staging cleanup path: $checkedStage"
    }
    if (Test-Path -LiteralPath $checkedStage) {
        $stage = Get-Item -LiteralPath $checkedStage
        if ($stage.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Refusing staging cleanup through a reparse point: $checkedStage"
        }
        Remove-Item -LiteralPath $checkedStage -Recurse -Force
    }
}
function Clear-FlipStage {
    try { Remove-FlipStage }
    catch { Write-Warning "Could not remove unregistered staging directory $versionRoot : $_" }
}
try {
    New-Item -ItemType Directory -Force -Path $versionRoot | Out-Null
    foreach ($file in 'flip.exe', 'flipw.exe', 'flip_shell.dll') {
        $source = Join-Path $BinaryDirectory $file
        $destination = Join-Path $versionRoot $file
        Copy-Item -LiteralPath $source -Destination $destination
        if ((Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
            throw "Staged $file did not match its source; registration was left unchanged."
        }
    }
    foreach ($binary in $heifFiles + $ffmpegFiles) {
        $destination = Join-Path $versionRoot (Split-Path -Leaf $binary)
        Copy-Item -LiteralPath $binary -Destination $destination
        if ((Get-FileHash -LiteralPath $binary).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) {
            throw "Staged $(Split-Path -Leaf $binary) did not match its source; registration was left unchanged."
        }
    }
    # Each bundle's notices, and SOURCE.txt (the link to its matching source asset) when it came from a release.
    $notices = Join-Path $versionRoot 'third-party'
    New-Item -ItemType Directory -Force -Path $notices | Out-Null
    Copy-Item -LiteralPath (Join-Path $HeifDirectory 'DLL-LICENSES.md') -Destination $notices
    Copy-Item -LiteralPath (Join-Path $HeifDirectory 'licenses') -Destination $notices -Recurse
    $heifSource = Join-Path $HeifDirectory 'SOURCE.txt'
    if (Test-Path -LiteralPath $heifSource) { Copy-Item -LiteralPath $heifSource -Destination (Join-Path $notices 'libheif-SOURCE.txt') }
    $ffmpegNotices = Join-Path $notices 'ffmpeg'
    New-Item -ItemType Directory -Force -Path $ffmpegNotices | Out-Null
    foreach ($notice in 'FFmpeg-COPYING.GPLv3.txt', 'licenses', 'SOURCE.txt') {
        $path = Join-Path $FfmpegDirectory $notice
        if (Test-Path -LiteralPath $path) { Copy-Item -LiteralPath $path -Destination $ffmpegNotices -Recurse }
    }
    # The manifest's logos, in the external location as well as in the package: Windows resolves them there
    # (Microsoft Learn, "Grant package identity by packaging with external location manually", Optional steps).
    Copy-Item -LiteralPath (Join-Path $root 'pkg\Assets') -Destination $versionRoot -Recurse
    [xml]$stagedManifest = Get-Content -LiteralPath (Join-Path $root 'pkg\AppxManifest.xml') -Raw
    if ($stagedManifest.Package.Identity.Name -ne $name) { throw 'Unexpected staged package identity.' }
    foreach ($logo in $stagedManifest.SelectNodes('//*[local-name()="Logo" or local-name()="VisualElements"]')) {
        $assets = if ($logo.LocalName -eq 'Logo') { @($logo.InnerText) } else {
            @($logo.Square150x150Logo, $logo.Square44x44Logo) | Where-Object { $_ }
        }
        foreach ($asset in $assets) {
            if (-not (Test-Path -LiteralPath (Join-Path $versionRoot $asset) -PathType Leaf)) {
                throw "Missing staged asset $asset; registration was left unchanged."
            }
        }
    }
    $thumbprint = Set-IdentityPackageSignature -App Flip -Unsigned $IdentityPackage -Destination $signedPackage
} catch {
    $stageError = $_
    Clear-FlipStage
    throw "Could not stage Flip; registration was left unchanged: $stageError"
}
try {
    # The registration there (an older signed one, or a loose-file one from Developer Mode) has the same version,
    # which blocks this one, so it goes first.
    if ($existing) { $existing | Remove-AppxPackage }
    Add-AppxPackage -Path $signedPackage -ExternalLocation $versionRoot
    $package = Get-AppxPackage -Name $name
    if (-not $package) { throw "$name was not registered." }
    $currentTemp = Join-Path $installRoot 'current.json.tmp'
    [pscustomobject]@{ package = $signedPackage; external = $versionRoot } |
        ConvertTo-Json | Set-Content -LiteralPath $currentTemp
    Move-Item -LiteralPath $currentTemp -Destination $currentFile -Force
} catch {
    $updateError = $_
    # The new certificate goes with the failed version; the previous version's stays trusted for the rollback.
    try { Remove-IdentityCertificate -App Flip -Only $thumbprint | Out-Null }
    catch { Write-Warning "Couldn't remove the new certificate $thumbprint : $_" }
    if ($previous) {
        try {
            $partial = Get-AppxPackage -Name $name
            if ($partial) { $partial | Remove-AppxPackage }
            Register-Previous
            if (-not (Get-AppxPackage -Name $name)) { throw 'Previous registration was not restored.' }
        } catch {
            throw "Flip update failed: $updateError Rollback also failed: $_ Previous files remain at $($previous.external)."
        }
        Clear-FlipStage
        throw "Flip update failed; previous registration restored: $updateError"
    }
    try {
        # Add-AppxPackage may have registered the stage before a later verification or pointer write failed.
        $partial = Get-AppxPackage -Name $name
        if ($partial) { $partial | Remove-AppxPackage }
        if (Get-AppxPackage -Name $name) { throw 'New registration remains.' }
    } catch {
        throw "Flip registration failed: $updateError Cleanup could not confirm unregistration: $_ Staged files remain at $versionRoot."
    }
    Clear-FlipStage
    throw "Flip registration failed; no registration remains: $updateError"
}
# Only the new registration's certificate stays trusted.
Remove-IdentityCertificate -App Flip -Except $thumbprint
# Retain the new registration and its rollback version. Explorer may still have
# older DLLs loaded; cleanup is best effort and retries on the next install.
$versionsRoot = [IO.Path]::GetFullPath((Join-Path $installRoot 'versions'))
$keepVersions = @([IO.Path]::GetFullPath($versionRoot))
if ($previous) { $keepVersions += [IO.Path]::GetFullPath($previous.external) }
try {
    foreach ($version in Get-ChildItem -LiteralPath $versionsRoot -Directory) {
        $candidate = [IO.Path]::GetFullPath($version.FullName)
        $versionId = [Guid]::Empty
        if ([IO.Path]::GetDirectoryName($candidate) -ne $versionsRoot -or
            -not [Guid]::TryParseExact($version.Name, 'N', [ref]$versionId) -or
            ($version.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $candidate -in $keepVersions) { continue }
        try {
            Remove-Item -LiteralPath $candidate -Recurse -Force -ErrorAction Stop
        } catch { Write-Warning "Leaving old Flip version $candidate for a later cleanup: $_" }
    }
} catch { Write-Warning "Could not inspect old Flip versions: $_" }
# Flip's two Start menu shortcuts. "Flip" opens the About card (`flipw about`: the log, diagnostics, and undo
# history); it is Windows' home for an app with no window, since a file's context menu is for that file (design.md,
# About Flip). "Flip settings" opens settings.json (`flipw settings`, which writes the defaults first; design.md,
# Flip settings). Both are rewritten on every install, as the exe moves to a new version folder; one with the same
# name that points anywhere else belongs to something else and is left alone. uninstall.ps1 removes the same list.
$flipw = Join-Path $versionRoot 'flipw.exe'
$startShortcuts = @(
    @{ Name = 'Flip.lnk'; Arguments = 'about'; Description = 'About Flip: its log, diagnostics, and undo history' },
    @{ Name = 'Flip settings.lnk'; Arguments = 'settings'; Description = "Edit Flip's settings file" }
)
foreach ($entry in $startShortcuts) {
    $startShortcut = Join-Path ([Environment]::GetFolderPath('Programs')) $entry.Name
    try {
        $shell = New-Object -ComObject WScript.Shell
        $owned = $true
        if (Test-Path -LiteralPath $startShortcut) {
            $target = $shell.CreateShortcut($startShortcut).TargetPath
            $owned = $target -and [IO.Path]::GetFullPath($target).StartsWith(
                [IO.Path]::GetFullPath($installRoot) + '\', [StringComparison]::OrdinalIgnoreCase)
        }
        if ($owned) {
            $link = $shell.CreateShortcut($startShortcut)
            $link.TargetPath = $flipw
            $link.Arguments = $entry.Arguments
            $link.IconLocation = "$flipw,0"
            $link.Description = $entry.Description
            $link.Save()
        } else {
            Write-Warning "Left $startShortcut alone: it opens $target, not Flip. It runs with ``flipw $($entry.Arguments)``."
        }
    } catch { Write-Warning "Couldn't write the Start menu shortcut $startShortcut : $_" }
}
$package | Format-List Name, PackageFullName, Status
Write-Host 'Flip is registered.'
Write-Host "Installed to $versionRoot."
