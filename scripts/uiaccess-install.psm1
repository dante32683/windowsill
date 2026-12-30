# Installs and removes the uiAccess copies of Stash, Glimpse, Peep, and Scout in %ProgramFiles%\<App>. Each app's
# scripts/install.ps1 imports this and calls Install-SillApp or Uninstall-SillApp; run them from an elevated shell.
#
# An install puts two copies of one build in the folder (crates/sill/src/uiaccess.rs explains why):
#   <app>.exe      the front copy, byte-identical to the build; what the Run value, terminals, and scripts start
#   <app>-uia.exe  the resident copy: the manifest's uiAccess attribute switched on by a same-length byte patch, then
#                  signed with a throwaway certificate whose public half goes in LocalMachine\Root and whose private
#                  key is destroyed straight after signing
# Windows starts a uiAccess exe only from a secure folder (Program Files) and with a signature that chains to a
# machine-trusted root. The reasoning: docs/decisions.md.
#
# Exports: Install-SillApp, Uninstall-SillApp, Stop-SillApp, Start-ViaExplorer, Get-SillToken, Get-SillProcess.
#
# It runs under Windows PowerShell 5.1 as well as PowerShell 7: the suite installer (installer/) has only the
# former on a clean Windows. Keep it to cmdlets both have, and to ASCII (5.1 reads a file without a BOM as ANSI).

Set-StrictMode -Version Latest
Import-Module (Join-Path $PSScriptRoot 'bundles.psm1')
Import-Module (Join-Path $PSScriptRoot 'start-menu.psm1')

# The exact manifest text the patch switches. Each app's startup.rs test checks its manifest holds it once.
$script:Marker = 'uiAccess="false"'
$script:Patched = 'uiAccess="true" '  # same length as the marker, so no PE offsets move
# Owner Administrators; SYSTEM and Administrators may change the folder and files, Users may read and run them
# (0x1200a9 is read, execute, and synchronize); protected, so nothing above can widen it. The same SDDL as
# apps/scout/index/src/os.rs (PROGRAM_FOLDER_DACL, PROGRAM_FILE_DACL), whose service shares Scout's folder.
$script:FolderSddl = 'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)'
$script:FileSddl = 'O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)'
# How long a quit gets before the processes are stopped.
$script:QuitSeconds = 10
# How long a start or a startup change gets to show up.
$script:StartSeconds = 15
$script:RunKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
# The top-level window each app's resident registers, which `<app> quit` posts WM_CLOSE to (Stash's, Glimpse's,
# and Peep's app::HOST_CLASS; Scout's ui::CLASS). The installer posts it itself rather than running an installed
# exe: elevated, running a copy a normal user could replace (the old %LOCALAPPDATA% install) would hand them admin.
# Banners' is its hidden controller window (apps/banners/src/platform/app.rs, CONTROLLER_CLASS).
$script:HostClass = @{
    stash = 'StashHost'; glimpse = 'GlimpseHost'; peep = 'PeepHost'; scout = 'ScoutPopup'
    banners = 'DanteMartin.Banners.Controller'
}
# Each app's Start menu shortcut's tooltip: the suite installer's component text (installer/windowsill.iss).
$script:Descriptions = @{
    Stash = 'Searchable clipboard history in place of Win+V'; Glimpse = 'Screenshots, screen recording, and markup'
    Peep = 'Press Space in Explorer to preview a file'; Scout = 'A file search popup'
}
# What an app's Start menu shortcut passes; the others' open with nothing. Scout's daemon takes the global key, which
# a bare scout.exe doesn't, and --show opens the popup, since Scout has no tray icon to show that it started
# (apps/scout/docs/design.md, Cohesion). A test in apps/scout/src/main.rs reads this line.
$script:ShortcutArguments = @{ Scout = 'daemon --show' }
# Where a bundle's notices go in an install folder: third-party\<bundle>\, holding its SHA256SUMS (which names the
# binaries installed beside the exe, so an uninstall knows what to remove), license texts, and SOURCE.txt. Flip's
# install uses the same layout.
$script:NoticesFolder = 'third-party'
# Rights that let a trustee change a file or folder, what it holds, or its security: FILE_WRITE_DATA (0x2),
# FILE_APPEND_DATA (0x4), FILE_WRITE_EA (0x10), FILE_DELETE_CHILD (0x40), FILE_WRITE_ATTRIBUTES (0x100), DELETE
# (0x10000), WRITE_DAC (0x40000), WRITE_OWNER (0x80000), GENERIC_ALL (0x10000000), GENERIC_WRITE (0x40000000).
$script:WriteRights = 0x2 -bor 0x4 -bor 0x10 -bor 0x40 -bor 0x100 -bor 0x10000 -bor 0x40000 -bor 0x80000 -bor 0x10000000 -bor 0x40000000
# Who may hold those rights on an existing install: SYSTEM, Administrators, TrustedInstaller (Program Files' own
# owner), and CREATOR OWNER, which never applies to the object that carries it, only to what is created inside.
$script:TrustedSids = @(
    'S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464', 'S-1-3-0'
)

if (-not ('SillTok' -as [type])) {
    # Token facts of another process, from the 2026-11-14 trial's test.ps1. Token information classes:
    # TokenElevationType = 18, TokenIntegrityLevel = 25, TokenUIAccess = 26; OpenProcess 0x1000 is
    # PROCESS_QUERY_LIMITED_INFORMATION and OpenProcessToken 8 is TOKEN_QUERY.
    Add-Type @'
using System; using System.Runtime.InteropServices;
public static class SillTok {
 [DllImport("kernel32")] static extern IntPtr OpenProcess(uint a, bool i, uint pid);
 [DllImport("kernel32")] static extern bool CloseHandle(IntPtr h);
 [DllImport("advapi32")] static extern bool OpenProcessToken(IntPtr p, uint a, out IntPtr t);
 [DllImport("advapi32")] static extern bool GetTokenInformation(IntPtr t, int c, IntPtr b, int l, out int n);
 [DllImport("advapi32")] static extern IntPtr GetSidSubAuthority(IntPtr s, uint i);
 [DllImport("advapi32")] static extern IntPtr GetSidSubAuthorityCount(IntPtr s);
 [DllImport("user32", CharSet = CharSet.Unicode)] static extern IntPtr FindWindowExW(IntPtr parent, IntPtr after, string cls, string title);
 [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
 [DllImport("user32")] static extern bool PostMessageW(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
 // Posts WM_CLOSE (0x10) to each top-level window of class cls that one of pids owns; returns how many.
 public static int CloseWindows(string cls, uint[] pids) {
  int closed = 0; IntPtr hwnd = IntPtr.Zero;
  while ((hwnd = FindWindowExW(IntPtr.Zero, hwnd, cls, null)) != IntPtr.Zero) {
   uint pid; GetWindowThreadProcessId(hwnd, out pid);
   if (Array.IndexOf(pids, pid) >= 0 && PostMessageW(hwnd, 0x10, IntPtr.Zero, IntPtr.Zero)) closed++;
  }
  return closed;
 }
 public static string Describe(uint pid) {
  IntPtr p = OpenProcess(0x1000, false, pid), t; if (p == IntPtr.Zero) return "can't open";
  if (!OpenProcessToken(p, 8, out t)) { CloseHandle(p); return "can't open token"; }
  IntPtr b = Marshal.AllocHGlobal(256); int n;
  GetTokenInformation(t, 26, b, 4, out n); int ui = Marshal.ReadInt32(b);
  GetTokenInformation(t, 18, b, 4, out n); int et = Marshal.ReadInt32(b);
  GetTokenInformation(t, 25, b, 256, out n); IntPtr sid = Marshal.ReadIntPtr(b);
  int count = Marshal.ReadByte(GetSidSubAuthorityCount(sid)); int rid = Marshal.ReadInt32(GetSidSubAuthority(sid, (uint)(count - 1)));
  Marshal.FreeHGlobal(b); CloseHandle(t); CloseHandle(p);
  string level = rid >= 0x3000 ? "high" : rid >= 0x2000 ? "medium" : "low";
  return "integrity " + level + " (0x" + rid.ToString("x") + "), UIAccess " + (ui != 0) + ", elevation type " + (et == 1 ? "default" : et == 2 ? "full (admin)" : et == 3 ? "limited" : et.ToString());
 }
}
'@
}

function Get-SillToken([int]$Id) { [SillTok]::Describe([uint32]$Id) }

function Assert-Elevated {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Run this from an elevated shell: it writes to Program Files and the machine certificate stores.'
    }
}

function Get-Subject([string]$Name) { "CN=$Name local UI access (windowsill)" }
function Get-InstallFolder([string]$Name) { Join-Path ([Environment]::GetFolderPath('ProgramFiles')) $Name }
# Where the apps lived before the switch (and where Banners still lives); still quit on install so the two never
# run at once.
function Get-OldFolder([string]$Name) { Join-Path $env:LOCALAPPDATA "Programs\$Name" }
function Get-ResidentName([string]$Exe) { [IO.Path]::GetFileNameWithoutExtension($Exe) + '-uia.exe' }

# The app's processes (front and resident) whose exe sits in the new or old install folder.
function Get-SillProcess([string]$Name, [string]$Exe) {
    $stem = [IO.Path]::GetFileNameWithoutExtension($Exe)
    $folders = @((Get-InstallFolder $Name), (Get-OldFolder $Name))
    Get-Process -Name $stem, "$stem-uia" -ErrorAction SilentlyContinue |
        Where-Object { $path = $_.Path; $path -and ($folders -contains (Split-Path $path)) }
}

# Counts the marker in the exe's bytes, read as Latin-1 so each byte is one character.
function Get-MarkerCount([byte[]]$Bytes, [string]$Text) {
    $latin = [Text.Encoding]::GetEncoding(28591).GetString($Bytes)
    $count = 0; $at = 0
    while (($at = $latin.IndexOf($Text, $at, [StringComparison]::Ordinal)) -ge 0) { $count++; $at += $Text.Length }
    $count
}

function Get-PatchedBytes([byte[]]$Bytes) {
    $latin = [Text.Encoding]::GetEncoding(28591)
    $at = $latin.GetString($Bytes).IndexOf($script:Marker, [StringComparison]::Ordinal)
    $patched = [byte[]]$Bytes.Clone()
    [Array]::Copy($latin.GetBytes($script:Patched), 0, $patched, $at, $script:Patched.Length)
    , $patched
}

function Set-Security([string]$Path, [string]$Sddl) {
    $acl = Get-Acl -LiteralPath $Path
    $acl.SetSecurityDescriptorSddlForm($Sddl)
    Set-Acl -LiteralPath $Path -AclObject $acl
}

# Starts a program from the desktop's Explorer, so it gets Explorer's normal-rights token and not this elevated
# shell's: a uiAccess exe started from an elevated process keeps the full admin token. The COM route is
# crates/sill/src/launch.rs's: CLSID_ShellWindows, FindWindowSW(SWC_DESKTOP = 8, SWFO_NEEDDISPATCH = 1), then the
# desktop's Shell.Application ShellExecute. Returns $false when there is no desktop Explorer (an SSH session).
function Start-ViaExplorer([string]$File, [string]$Arguments = '') {
    try {
        $windows = [Activator]::CreateInstance([Type]::GetTypeFromCLSID('9BA05972-F6A8-11CF-A442-00A0C90A8F39'))
        $hwnd = 0
        $desktop = $windows.FindWindowSW(0, $null, 8, [ref]$hwnd, 1)
        if (-not $desktop) { return $false }
        $desktop.Document.Application.ShellExecute($File, $Arguments, '', 'open', 1)
        return $true
    } catch {
        return $false
    }
}

# The SID of the user whose desktop Explorer runs in this shell's session (the one Start-ViaExplorer starts the apps
# as), or $null when the session has none (SSH, a service). It isn't this shell's user when a standard user's Setup
# runs elevated as an administrator (a UAC credential prompt).
function Get-DesktopUserSid {
    $session = (Get-Process -Id $PID).SessionId
    $explorer = Get-CimInstance Win32_Process -Filter "Name = 'explorer.exe'" | Where-Object SessionId -eq $session | Select-Object -First 1
    if ($explorer) { (Invoke-CimMethod -InputObject $explorer -MethodName GetOwnerSid).Sid }
}

# Whether this shell runs as the desktop's user, or there is no desktop: what installs into this shell's own
# profile (%LOCALAPPDATA%, HKCU, a per-user package) then lands in the account that will use it.
function Test-DesktopUserIsSelf {
    $sid = Get-DesktopUserSid
    (-not $sid) -or ($sid -eq [Security.Principal.WindowsIdentity]::GetCurrent().User.Value)
}

# The desktop user's Run key. When the shell has no desktop Explorer, use this shell's HKCU.
function Get-DesktopRunKey {
    $sid = Get-DesktopUserSid
    if ($sid -and (Test-Path -LiteralPath "Registry::HKEY_USERS\$sid")) { return "Registry::HKEY_USERS\$sid\Software\Microsoft\Windows\CurrentVersion\Run" }
    $script:RunKey
}

# Setup owns Stash's registration. Windows keeps the user's Startup apps switch separately from the Run value.
function Set-StashRunValue([string]$Front, [string]$RunKey = $script:RunKey) {
    if (-not (Test-Path -LiteralPath $RunKey)) { New-Item -Path $RunKey | Out-Null }
    New-ItemProperty -LiteralPath $RunKey -Name Stash -Value ('"{0}"' -f $Front) -PropertyType String -Force | Out-Null
}

# The Startup apps switch Windows keeps beside the Run value: Explorer\StartupApproved\Run, a REG_BINARY named like the
# Run value. 12 bytes: a flag DWORD whose low bit says disabled (0x03 disabled, 0x02 enabled; Windows also writes 0x06
# and 0x01), then the FILETIME of the change, left zero here. Microsoft doesn't document it; Settings > Apps > Startup
# and Task Manager write it this way (checked against the entries on a laptop: `03 00 00 00` plus a FILETIME
# for turned-off apps, `02` plus eight zero bytes for enabled ones). scripts/test-stash-startup.ps1 pins the bytes.
$script:StartupDisabledBytes = [byte[]](0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)

function Get-StartupApprovedKey([string]$RunKey) {
    (Split-Path $RunKey -Parent) + '\Explorer\StartupApproved\Run'
}

# Always writes the Run value, so Settings > Startup apps can switch Stash on later (the app's own menu item opens
# it). When startup was off before (an upgrade with no value and no old task) or setup was told not to start Stash on
# a first install, the switch is written off. An existing StartupApproved entry is the user's choice and stays.
function Update-StashRunValue([string]$Front, [string]$RunKey, [bool]$FirstInstall, [bool]$HadTask, [bool]$NoStart, [string]$ApprovedKey = (Get-StartupApprovedKey $RunKey)) {
    $registered = Get-ItemProperty -LiteralPath $RunKey -Name Stash -ErrorAction SilentlyContinue
    $optedOut = -not ($registered -or $HadTask -or $FirstInstall)
    Set-StashRunValue $Front $RunKey
    if (($optedOut -or ($FirstInstall -and $NoStart)) -and -not (Get-ItemProperty -LiteralPath $ApprovedKey -Name Stash -ErrorAction SilentlyContinue)) {
        if (-not (Test-Path -LiteralPath $ApprovedKey)) { New-Item -Path $ApprovedKey -Force | Out-Null }
        New-ItemProperty -LiteralPath $ApprovedKey -Name Stash -Value $script:StartupDisabledBytes -PropertyType Binary -Force | Out-Null
    }
}

# Registration from an already installed copy, for the account running the command. Uninstall removes only the desktop
# user's value, so a value written here for another account stays until that account removes it (Settings > Apps >
# Startup shows it; `reg delete HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v Stash`).
function Register-StashStartup {
    $front = Join-Path (Get-InstallFolder Stash) 'stash.exe'
    if (-not (Test-Path -LiteralPath $front -PathType Leaf)) { throw "Install Stash before registering it at sign-in." }
    Set-StashRunValue $front
}

function Wait-Until([scriptblock]$Test, [int]$Seconds) {
    $end = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $end) { if (& $Test) { return $true }; Start-Sleep -Milliseconds 100 }
    [bool](& $Test)
}

# Asks the running copy (new folder or old) to quit the way `<app> quit` does, by posting WM_CLOSE to its host
# window, then stops what is left. From an elevated shell the message reaches the resident whatever its integrity.
function Stop-SillApp([string]$Name, [string]$Exe) {
    $running = @(Get-SillProcess $Name $Exe)
    if ($running) {
        $class = $script:HostClass[[IO.Path]::GetFileNameWithoutExtension($Exe)]
        [SillTok]::CloseWindows($class, [uint32[]]@($running.Id)) | Out-Null
    }
    if (-not (Wait-Until { -not (Get-SillProcess $Name $Exe) } $script:QuitSeconds)) {
        Write-Warning "$Name didn't quit within $script:QuitSeconds s; stopping it"
        Get-SillProcess $Name $Exe | Stop-Process -Force
        if (-not (Wait-Until { -not (Get-SillProcess $Name $Exe) } 5)) { throw "$Name is still running" }
    }
}

# Throws when $Path exists and a normal user could change it or what it points to: a link or junction, an owner
# outside $script:TrustedSids, or an allow entry giving anyone else write rights. Repairing such a folder in place
# isn't enough, since a handle opened before the repair keeps its access, so the install refuses instead.
function Assert-AdminOnly([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    if (-not $item) { return }
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "$Path is a link or junction; remove it and run again" }
    $acl = Get-Acl -LiteralPath $Path
    $sid = [Security.Principal.SecurityIdentifier]
    if ($script:TrustedSids -notcontains $acl.GetOwner($sid).Value) {
        throw "$Path is owned by $($acl.Owner), not an administrator; remove it and run again"
    }
    $open = $acl.GetAccessRules($true, $true, $sid) | Where-Object {
        $_.AccessControlType -eq 'Allow' -and ([int64]$_.FileSystemRights -band $script:WriteRights) -and
            $script:TrustedSids -notcontains $_.IdentityReference.Value
    }
    if ($open) { throw "$Path lets $(@($open)[0].IdentityReference.Translate([Security.Principal.NTAccount])) change it; remove it and run again" }
}

# The install folder and everything in it, subfolders included (a bundle's notices), checked before the elevated
# install or uninstall touches any of it. Assert-AdminOnly refuses a link before the walk could enter it.
function Assert-AdminOnlyFolder([string]$Folder) {
    Assert-AdminOnly $Folder
    if (Test-Path -LiteralPath $Folder -PathType Container) {
        Get-ChildItem -LiteralPath $Folder -Force | ForEach-Object {
            if ($_.PSIsContainer) { Assert-AdminOnlyFolder $_.FullName } else { Assert-AdminOnly $_.FullName }
        }
    }
}

# Copies a folder tree into the install folder with each item secured like the rest (owner Administrators), so the
# next install's Assert-AdminOnlyFolder accepts it whoever ran this one.
function Copy-Secured([string]$From, [string]$To) {
    New-Item -ItemType Directory -Force -Path $To | Out-Null
    Set-Security $To $script:FolderSddl
    Get-ChildItem -LiteralPath $From -Force | ForEach-Object {
        $target = Join-Path $To $_.Name
        if ($_.PSIsContainer) {
            Copy-Secured $_.FullName $target
        } else {
            Copy-Item -LiteralPath $_.FullName -Destination $target -Force
            Set-Security $target $script:FileSddl
        }
    }
}

# The bundle binaries an install put beside the exe: the names each third-party\<bundle>\SHA256SUMS lists.
function Get-BundleBinaries([string]$Folder) {
    $notices = Join-Path $Folder $script:NoticesFolder
    if (-not (Test-Path -LiteralPath $notices)) { return }
    Get-ChildItem -LiteralPath $notices -Directory | ForEach-Object {
        $sums = Join-Path $_.FullName 'SHA256SUMS'
        if (Test-Path -LiteralPath $sums) {
            Get-Content -LiteralPath $sums | Where-Object { $_ -match '^[0-9a-fA-F]{64} \*?(.+)$' } |
                ForEach-Object { Split-Path -Leaf $Matches[1] }
        }
    }
}

# Deletes the root-folder sign-in task $Name from before the switch, if there is one; returns whether there was.
# The ScheduledTasks cmdlets rather than schtasks: under Windows PowerShell 5.1 a native command's stderr becomes
# a terminating error once $ErrorActionPreference is Stop, and schtasks /Query writes there for a missing task.
function Remove-OldTask([string]$Name) {
    $task = Get-ScheduledTask -TaskPath '\' -TaskName $Name -ErrorAction SilentlyContinue
    if (-not $task) { return $false }
    Unregister-ScheduledTask -TaskPath '\' -TaskName $Name -Confirm:$false
    $true
}

# Windows itself adds a copy of each signing certificate to LocalMachine\CA (Intermediate Certification Authorities,
# which grants no trust) when the exe is signed or its signature checked (seen in the VM, installer-stress lifecycle,
# 2026-11-17: two copies per app after a reinstall and uninstall), so
# cleanup clears CA along with Root. Found by subject, which is unique per app, so copies an earlier install left
# behind go too (the identity packages match by thumbprint instead: their subject is the shared publisher).
$script:PublicStores = @('Root', 'CA')

function Get-SubjectCerts([string]$Store, [string]$Subject) {
    Get-ChildItem "Cert:\LocalMachine\$Store" | Where-Object Subject -eq $Subject
}

function Remove-Cert($Cert, [switch]$DeleteKey) {
    if ($DeleteKey) { Remove-Item -LiteralPath $Cert.PSPath -DeleteKey } else { Remove-Item -LiteralPath $Cert.PSPath }
}

function Add-RootCert([Security.Cryptography.X509Certificates.X509Certificate2]$Cert) {
    $root = [Security.Cryptography.X509Certificates.X509Store]::new('Root', 'LocalMachine')
    $root.Open('ReadWrite')
    try {
        # The public half only: a certificate built from RawData carries no private key.
        $root.Add([Security.Cryptography.X509Certificates.X509Certificate2]::new($Cert.RawData))
    } finally {
        $root.Close()
    }
}

# Signs $Path with a new throwaway certificate (decision 2): created in LocalMachine\My with a non-exportable key,
# its public half added to Root (before signing: signing first returned UnknownError on one test PC), used once, and
# its key destroyed. Returns the new thumbprint; on failure removes everything it made and rethrows.
function Set-ThrowawaySignature([string]$Path, [string]$Subject) {
    $made = $null
    try {
        $made = New-SelfSignedCertificate -Type CodeSigningCert -Subject $Subject -KeyAlgorithm RSA -KeyLength 2048 `
            -HashAlgorithm SHA256 -KeyExportPolicy NonExportable -KeyUsage DigitalSignature `
            -TextExtension @('2.5.29.19={critical}{text}ca=false') -CertStoreLocation Cert:\LocalMachine\My `
            -NotAfter (Get-Date).AddYears(100)
        # Re-read through the provider so signing gets the store's own X509Certificate2 with its key.
        $cert = Get-Item -LiteralPath "Cert:\LocalMachine\My\$($made.Thumbprint)"
        Add-RootCert $cert
        $signed = Set-AuthenticodeSignature -FilePath $Path -Certificate $cert -HashAlgorithm SHA256
        if ($signed.Status -ne 'Valid') { throw "signing $Path returned $($signed.Status): $($signed.StatusMessage)" }
        Remove-Cert $cert -DeleteKey
        $check = Get-AuthenticodeSignature -FilePath $Path
        if ($check.Status -ne 'Valid') { throw "the signature on $Path checks as $($check.Status) after the key went" }
        $made.Thumbprint
    } catch {
        if ($made) {
            Get-ChildItem Cert:\LocalMachine\My, Cert:\LocalMachine\Root, Cert:\LocalMachine\CA |
                Where-Object Thumbprint -eq $made.Thumbprint |
                ForEach-Object { Remove-Item -LiteralPath $_.PSPath -DeleteKey -ErrorAction SilentlyContinue }
        }
        throw
    }
}

function Install-SillApp {
    <#
    .SYNOPSIS
    Installs one app's front and uiAccess resident copies in %ProgramFiles%\<Name>, writes its all-users Start menu
    shortcut, and starts it.
    .PARAMETER Extra
    More files to install beside the front copy, as installed name = source name in -Source (Scout: scout.com =
    scout-cli.exe).
    .PARAMETER RunArguments
    What the sign-in start passes (Scout: daemon); the install starts the app with the same arguments.
    .PARAMETER Ffmpeg
    A folder holding the ffmpeg bundle (tools/bundles.json; Resolve-Bundle ffmpeg returns one): ffmpeg.exe and
    ffprobe.exe go beside the exe, where the preview card's Convert and Trim look first (flip::media::tool), and
    its notices in third-party\ffmpeg. Checked against its SHA256SUMS first. Unset: nothing is added, and the app
    uses an ffmpeg on PATH as before.
    #>
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$Exe,
        [Parameter(Mandatory)][string]$Source,
        [hashtable]$Extra = @{},
        [string[]]$RunArguments = @(),
        [string]$Ffmpeg,
        [switch]$NoStart
    )
    $ErrorActionPreference = 'Stop'
    # 1. Elevated, and the build carries the marker exactly once, before anything changes.
    Assert-Elevated
    $sourceExe = Join-Path $Source $Exe
    $bytes = [IO.File]::ReadAllBytes($sourceExe)
    $count = Get-MarkerCount $bytes $script:Marker
    if ($count -ne 1) { throw "$sourceExe holds the manifest marker $count times, not once; is it a current build?" }
    foreach ($from in $Extra.Values) {
        if (-not (Test-Path -LiteralPath (Join-Path $Source $from))) { throw "$Source has no $from" }
    }
    $ffmpegFiles = @()
    if ($Ffmpeg) { $ffmpegFiles = @(Get-CheckedFfmpeg $Ffmpeg) }
    $folder = Get-InstallFolder $Name
    $front = Join-Path $folder $Exe
    $resident = Join-Path $folder (Get-ResidentName $Exe)
    $subject = Get-Subject $Name
    $firstInstall = -not (Test-Path -LiteralPath $front)

    # 2. An existing folder must already be admin-only, files and all, so nothing a normal user planted gets
    # written through or signed. Checked before the quit, so a refused install leaves the app running.
    Assert-AdminOnlyFolder $folder

    # 3. Quit the running copy, new or old.
    Stop-SillApp $Name $Exe

    # 4. The folder: admin-write only, owner Administrators, set explicitly (from Git Bash the creating user would
    # be the owner, and an owner can rewrite the DACL). Never delete files this module didn't write.
    New-Item -ItemType Directory -Force -Path $folder | Out-Null
    Set-Security $folder $script:FolderSddl

    # 5. Everything goes in as .new files first, so a failure before the moves below leaves the previous install
    # working (a failure during them can leave a mix of old and new files; running the install again fixes it).
    $pending = [ordered]@{ $front = $sourceExe }
    foreach ($to in $Extra.Keys) { $pending[(Join-Path $folder $to)] = Join-Path $Source $Extra[$to] }
    foreach ($binary in $ffmpegFiles) { $pending[(Join-Path $folder (Split-Path -Leaf $binary))] = $binary }
    $written = @()
    try {
        foreach ($to in $pending.Keys) {
            Copy-Item -LiteralPath $pending[$to] -Destination "$to.new" -Force
            $written += "$to.new"
        }
        [IO.File]::WriteAllBytes("$resident.new", (Get-PatchedBytes $bytes))
        $written += "$resident.new"
        foreach ($file in $written) { Set-Security $file $script:FileSddl }

        # 6. Sign the resident copy with a fresh throwaway certificate.
        $thumbprint = Set-ThrowawaySignature "$resident.new" $subject
    } catch {
        $written | ForEach-Object { Remove-Item -LiteralPath $_ -Force -ErrorAction SilentlyContinue }
        throw
    }
    # One backup of the front copy, replacing the previous one.
    # Secured like the rest, or its owner (the creating user, from Git Bash) would fail the next install's check.
    if (Test-Path -LiteralPath $front) {
        Copy-Item -LiteralPath $front -Destination "$front.bak" -Force
        Set-Security "$front.bak" $script:FileSddl
    }
    foreach ($file in $written) { Move-Item -LiteralPath $file -Destination ($file -replace '\.new$', '') -Force }
    # The old copy's certificates go once the new copy is in place; a leftover key in My (a run that died) too.
    foreach ($store in $script:PublicStores) {
        Get-SubjectCerts $store $subject | Where-Object Thumbprint -ne $thumbprint | ForEach-Object { Remove-Cert $_ }
    }
    Get-SubjectCerts My $subject | ForEach-Object { Remove-Cert $_ -DeleteKey }
    if ($Ffmpeg) {
        # Its notices: the GPL text, the licenses folder, SHA256SUMS, and SOURCE.txt (the source link) when the
        # bundle came from a release. The previous install's notices go first, as their binaries just did.
        $notices = Join-Path $folder "$script:NoticesFolder\ffmpeg"
        if (Test-Path -LiteralPath $notices) { Remove-Item -LiteralPath $notices -Recurse -Force }
        foreach ($dir in (Join-Path $folder $script:NoticesFolder), $notices) {
            New-Item -ItemType Directory -Force -Path $dir | Out-Null
            Set-Security $dir $script:FolderSddl
        }
        Get-ChildItem -LiteralPath $Ffmpeg -Force | Where-Object { $_.Extension -notin '.exe', '.dll' } | ForEach-Object {
            $target = Join-Path $notices $_.Name
            if ($_.PSIsContainer) { Copy-Secured $_.FullName $target }
            else { Copy-Item -LiteralPath $_.FullName -Destination $target -Force; Set-Security $target $script:FileSddl }
        }
        "Installed ffmpeg beside $Exe, with its notices in $notices."
    }
    $signature = Get-AuthenticodeSignature -FilePath $resident
    "Installed $front and $resident (signature $($signature.Status), certificate $thumbprint)."

    # 7. The sign-in task from before the switch: remember that startup was on, then delete it.
    $hadTask = [bool](Remove-OldTask $Name)
    if ($hadTask) { "Deleted the old $Name sign-in task; Start with Windows moves to the Run value." }

    # 7b. The exes and their backups from before the switch, in %LOCALAPPDATA%\Programs\<Name>: nothing starts them
    # now (the processes were quit above), and a stale scout.com there could shadow the new one. Anything else in the
    # folder stays, and the folder goes only once it's empty.
    $old = Get-OldFolder $Name
    if (Test-Path -LiteralPath $old) {
        Get-ChildItem -LiteralPath $old -File -Force |
            Where-Object { $_.Name -match '\.(exe|com)(\.bak.*)?$' } |
            Remove-Item -Force -ErrorAction SilentlyContinue
        if (-not (Get-ChildItem -LiteralPath $old -Force)) { Remove-Item -LiteralPath $old }
        "Removed the old copies in $old."
    }

    # 7c. The all-users Start menu shortcut (scripts/start-menu.psm1). It brings back an app quit from its menu.
    Set-StartShortcut -Name $Name -Target $front -Arguments "$($script:ShortcutArguments[$Name])" -Description $script:Descriptions[$Name] -AllUsers

    # 8. Register startup for a first install or old task. Stash setup writes it before Explorer starts the app.
    $arguments = $RunArguments -join ' '
    $enable = $firstInstall -or $hadTask
    if ($Name -eq 'Stash') {
        Update-StashRunValue $front (Get-DesktopRunKey) $firstInstall $hadTask $NoStart.IsPresent
        $enable = $false
    }
    if ($NoStart) {
        # The arguments matter: a bare scout.exe opens Scout's popup, as a shortcut key does; daemon stays hidden.
        "Not started (-NoStart). Start it with: Start-Process '$front'$(if ($arguments) { " -ArgumentList '$arguments'" })"
        if ($enable) { "Turn on Start with Windows with: & '$front' enable-startup" }
        if ($Name -eq 'Stash') { "Stash is registered for sign-in; switch it under Settings > Apps > Startup." }
        return
    }
    if (-not (Start-ViaExplorer $front $arguments)) {
        "No desktop Explorer here (an SSH session?). Run these at the desktop:"
        "  & '$front' $arguments"
        if ($enable) { "  & '$front' enable-startup" }
        return
    }
    if ($enable) {
        if (-not (Start-ViaExplorer $front 'enable-startup')) { throw 'Explorer refused enable-startup' }
        $runKey = Get-DesktopRunKey
        if (-not (Wait-Until { Get-ItemProperty -Path $runKey -Name $Name -ErrorAction SilentlyContinue } $script:StartSeconds)) {
            Write-Warning "The $Name Run value didn't appear; run '$front' enable-startup"
        }
    }
    # 9. The resident's token facts.
    $stem = [IO.Path]::GetFileNameWithoutExtension($Exe)
    if (-not (Wait-Until { Get-Process "$stem-uia" -ErrorAction SilentlyContinue | Where-Object Path -eq $resident } $script:StartSeconds)) {
        throw "$resident didn't start; see %LOCALAPPDATA%\$Name\$stem.log"
    }
    Get-Process "$stem-uia" | Where-Object Path -eq $resident | ForEach-Object { "Running: pid $($_.Id), $(Get-SillToken $_.Id)" }
    if (Get-Process $stem -ErrorAction SilentlyContinue | Where-Object Path -eq $front) {
        Write-Warning "the front copy is still running after the hand-off"
    }
}

function Uninstall-SillApp {
    <#
    .SYNOPSIS
    Quits the app, turns off Start with Windows, and removes the files, certificates, and Start menu shortcut
    Install-SillApp made, bundle binaries and notices included. Settings (%APPDATA%) and data (%LOCALAPPDATA%\<Name>)
    stay.
    #>
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$Exe,
        [string[]]$Extra = @()
    )
    $ErrorActionPreference = 'Stop'
    Assert-Elevated
    $folder = Get-InstallFolder $Name
    $front = Join-Path $folder $Exe
    $resident = Join-Path $folder (Get-ResidentName $Exe)
    Assert-AdminOnlyFolder $folder
    Stop-SillApp $Name $Exe
    $runKey = Get-DesktopRunKey
    if (Get-ItemProperty -Path $runKey -Name $Name -ErrorAction SilentlyContinue) {
        # Through Explorer so the change lands in the user's own registry view, not a packaged shell's.
        if ($Name -ne 'Stash' -and (Test-Path -LiteralPath $front) -and (Start-ViaExplorer $front 'disable-startup')) {
            Wait-Until { -not (Get-ItemProperty -Path $runKey -Name $Name -ErrorAction SilentlyContinue) } $script:StartSeconds | Out-Null
        }
        Remove-ItemProperty -Path $runKey -Name $Name -ErrorAction SilentlyContinue
        if (Get-ItemProperty -Path $runKey -Name $Name -ErrorAction SilentlyContinue) { throw "the $Name Run value is still there" }
        "Removed the $Name Run value."
    }
    if (Remove-OldTask $Name) { "Deleted the old $Name task." }
    Remove-StartShortcut -Name $Name -Folder $folder -AllUsers
    $bundled = @(Get-BundleBinaries $folder)
    $files = @($front, $resident, "$front.bak") + (@($Extra) + $bundled | ForEach-Object { Join-Path $folder $_ })
    foreach ($file in $files) {
        foreach ($path in @($file, "$file.new")) {
            if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Force; "Removed $path" }
        }
    }
    $notices = Join-Path $folder $script:NoticesFolder
    if (Test-Path -LiteralPath $notices) { Remove-Item -LiteralPath $notices -Recurse -Force; "Removed $notices" }
    if ((Test-Path -LiteralPath $folder) -and -not (Get-ChildItem -LiteralPath $folder -Force)) {
        Remove-Item -LiteralPath $folder; "Removed $folder"
    }
    $subject = Get-Subject $Name
    foreach ($store in $script:PublicStores) {
        Get-SubjectCerts $store $subject | ForEach-Object { Remove-Cert $_; "Removed certificate $($_.Thumbprint) from $store" }
    }
    Get-SubjectCerts My $subject | ForEach-Object { Remove-Cert $_ -DeleteKey; "Removed certificate $($_.Thumbprint) from My" }
}

Export-ModuleMember -Function Install-SillApp, Uninstall-SillApp, Stop-SillApp, Start-ViaExplorer, Get-SillToken, Get-SillProcess, Get-DesktopUserSid, Test-DesktopUserIsSelf, Register-StashStartup
