# Resolves the native bundles that tools/bundles.json pins (libheif's DLLs, the minimal ffmpeg) into one per-user
# cache, %LOCALAPPDATA%\windowsill\bundles\<name>-<version>, and returns the folder. docs/install.md, Native
# bundles, explains the scheme. A cached folder is used only while every binary in it matches the manifest's
# hash; otherwise the release asset is downloaded with `gh release download` (the repo is private, so gh's sign-in
# reaches it), its zip hash checked before anything is unpacked, and every unpacked binary checked again before
# the folder replaces the cached one. Nothing unverified is returned.
#   Import-Module scripts\bundles.psm1; $heif = Resolve-Bundle libheif

$script:Manifest = Join-Path (Split-Path $PSScriptRoot) 'tools\bundles.json'
$script:DefaultCache = Join-Path $env:LOCALAPPDATA 'windowsill\bundles'
# The binaries a bundle may hold; any of these the manifest doesn't list makes a folder fail verification.
$script:BinaryExtensions = '.dll', '.exe'

function Get-BundleEntry([string]$Name) {
    $bundles = (Get-Content -LiteralPath $script:Manifest -Raw | ConvertFrom-Json).bundles
    $entry = $bundles.$Name
    if (-not $entry) { throw "tools/bundles.json has no bundle named $Name." }
    $entry
}

# Whether $Folder holds exactly the manifest's binaries, each with its pinned hash.
function Test-BundleFolder([string]$Folder, $Entry) {
    if (-not (Test-Path -LiteralPath $Folder -PathType Container)) { return $false }
    $expected = @($Entry.files.PSObject.Properties.Name)
    $present = @(Get-ChildItem -LiteralPath $Folder -File | Where-Object Extension -in $script:BinaryExtensions |
        ForEach-Object Name)
    if ($present.Count -ne $expected.Count -or (Compare-Object $expected $present)) { return $false }
    foreach ($file in $Entry.files.PSObject.Properties) {
        if ((Get-FileHash -LiteralPath (Join-Path $Folder $file.Name)).Hash -ne $file.Value.ToUpper()) { return $false }
    }
    $true
}

# Removes a folder this module made inside the cache, refusing anything outside it or behind a link.
function Remove-CacheFolder([string]$Folder, [string]$Cache) {
    $full = [IO.Path]::GetFullPath($Folder)
    if ([IO.Path]::GetDirectoryName($full) -ne [IO.Path]::GetFullPath($Cache)) { throw "Refusing to remove $full outside $Cache." }
    if (-not (Test-Path -LiteralPath $full)) { return }
    if ((Get-Item -LiteralPath $full -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing to remove $full, a link or junction; remove it by hand."
    }
    Remove-Item -LiteralPath $full -Recurse -Force
}

# Every binary in a bundle must match the hash its build recorded, so a partial or stale bundle can't ship.
# Returns the full paths of the bundle's binaries (files with $Extension), checked against its SHA256SUMS;
# $Required are binaries it must hold, and $Notices the license files and folders the staging copies.
function Get-CheckedBundleFiles([string]$Directory, [string]$Extension, [string[]]$Required, [string[]]$Notices, [string]$Bundle) {
    $sums = Join-Path $Directory 'SHA256SUMS'
    foreach ($leaf in @($Required) + $Notices + 'SHA256SUMS') {
        if (-not (Test-Path -LiteralPath (Join-Path $Directory $leaf))) {
            throw "Missing $leaf of the $Bundle bundle in $Directory. Build it with tools/$Bundle/build.sh, or check the folder you passed."
        }
    }
    $listed = @{}
    foreach ($line in Get-Content -LiteralPath $sums) {
        if (-not $line.Trim()) { continue }
        if ($line -notmatch '^([0-9a-f]{64}) \*?(.+)$') { throw "Unreadable line in $sums : $line" }
        $leaf = Split-Path -Leaf $Matches[2]
        if ($listed.ContainsKey($leaf)) { throw "$sums lists $leaf twice; rebuild the $Bundle bundle." }
        $listed[$leaf] = $Matches[1].ToUpper()
    }
    # The list must name exactly the bundle's binaries, the required ones included, so none ships unchecked or
    # goes missing.
    $present = @(Get-ChildItem -LiteralPath $Directory -Filter "*$Extension" | ForEach-Object Name)
    $mismatch = Compare-Object @($listed.Keys) $present
    if ($mismatch -or @($Required | Where-Object { -not $listed.ContainsKey($_) })) {
        throw "SHA256SUMS doesn't list exactly the $Extension files in $Directory; rebuild the $Bundle bundle."
    }
    foreach ($leaf in $listed.Keys) {
        $file = Join-Path $Directory $leaf
        if ((Get-FileHash -LiteralPath $file).Hash -ne $listed[$leaf]) {
            throw "$file doesn't match the bundle's SHA256SUMS; rebuild the $Bundle bundle."
        }
        $file
    }
}
# The ffmpeg bundle's binaries (ffmpeg.exe and ffprobe.exe), checked as above with its GPL notice and licenses.
# Flip's install and every Install-SillApp -Ffmpeg caller check through this one list.
function Get-CheckedFfmpeg([string]$Directory) {
    Get-CheckedBundleFiles $Directory '.exe' ('ffmpeg.exe', 'ffprobe.exe') ('FFmpeg-COPYING.GPLv3.txt', 'licenses') 'ffmpeg'
}

function Resolve-Bundle {
    <#
    .SYNOPSIS
    Returns the verified cache folder of one bundle from tools/bundles.json, downloading it when needed.
    .PARAMETER Cache
    The cache root; the default is %LOCALAPPDATA%\windowsill\bundles. Tests pass an empty temporary folder.
    #>
    param(
        [Parameter(Mandatory)][string]$Name,
        [string]$Cache = $script:DefaultCache
    )
    $ErrorActionPreference = 'Stop'
    $entry = Get-BundleEntry $Name
    $Cache = [IO.Path]::GetFullPath($Cache)
    $folder = Join-Path $Cache "$Name-$($entry.version)"
    if (Test-BundleFolder $folder $entry) { return $folder }

    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        throw "The $Name bundle isn't cached and GitHub CLI (gh) isn't installed. Install gh and run gh auth login, or pass the bundle's folder to the install script."
    }
    New-Item -ItemType Directory -Force -Path $Cache | Out-Null
    $work = Join-Path $Cache ".download-$([Guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        $repo = (Get-Content -LiteralPath $script:Manifest -Raw | ConvertFrom-Json).repo
        Write-Host "Downloading $($entry.asset) from $repo release $($entry.tag)."
        & gh release download $entry.tag --repo $repo --pattern $entry.asset --dir $work
        if ($LASTEXITCODE) { throw "gh release download failed ($LASTEXITCODE) for $($entry.asset); is gh signed in (gh auth status)?" }
        $zip = Join-Path $work $entry.asset
        if (-not (Test-Path -LiteralPath $zip -PathType Leaf)) { throw "gh didn't write $($entry.asset)." }
        $hash = (Get-FileHash -LiteralPath $zip).Hash
        if ($hash -ne $entry.sha256.ToUpper()) {
            throw "$($entry.asset) has SHA-256 $hash, not the $($entry.sha256) tools/bundles.json pins; it was not unpacked."
        }
        $unpacked = Join-Path $work 'unpacked'
        Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
        if (-not (Test-BundleFolder $unpacked $entry)) {
            throw "$($entry.asset) unpacked to binaries that don't match tools/bundles.json."
        }
        Remove-CacheFolder $folder $Cache
        Move-Item -LiteralPath $unpacked -Destination $folder
    } finally {
        Remove-CacheFolder $work $Cache
    }
    if (-not (Test-BundleFolder $folder $entry)) { throw "The cached $Name bundle in $folder failed verification after unpacking." }
    $folder
}

Export-ModuleMember -Function Resolve-Bundle, Get-CheckedBundleFiles, Get-CheckedFfmpeg
