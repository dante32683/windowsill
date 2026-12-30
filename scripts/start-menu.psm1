# The Start menu shortcuts the suite's install scripts write and remove (docs/decisions.md, 2026-11-21: Setup adds a
# Start menu shortcut for every app, so an app quit from its menu is easy to reopen). Stash, Glimpse, Peep, and
# Scout are per-machine, so theirs go in the all-users Start menu (Install-SillApp); Banners is per-user, so its
# goes in the installing user's (apps/banners/scripts/install.ps1). Flip's install writes its own two, "Flip" (About) and "Flip
# settings" (apps/flip/scripts/install.ps1), since Set-StartShortcut's folder test would treat each update's new
# version folder as another app's; its uninstall removes them with Remove-StartShortcut. Same ownership rule.
#
# A shortcut is the app's own only while it opens a file inside the app's install folder: one with the same name that
# opens anything else belongs to something else and is left alone, both when writing and when removing.
#
# Runs under Windows PowerShell 5.1 as well as PowerShell 7 (the suite installer has only the former): keep it to
# cmdlets both have, and to ASCII.

Set-StrictMode -Version Latest

# The Start menu's Programs folder: the all-users one (%ProgramData%\Microsoft\Windows\Start Menu\Programs) or the
# current user's (%APPDATA%\...).
function Get-StartMenuFolder([switch]$AllUsers) {
    if ($AllUsers) { [Environment]::GetFolderPath('CommonPrograms') } else { [Environment]::GetFolderPath('Programs') }
}

function Get-StartShortcutPath([string]$Name, [switch]$AllUsers) {
    Join-Path (Get-StartMenuFolder -AllUsers:$AllUsers) "$Name.lnk"
}

# Whether the shortcut at $Path opens a file inside $Folder (compared as full paths, case-insensitively).
function Test-OwnedShortcut([string]$Path, [string]$Folder) {
    $target = (New-Object -ComObject WScript.Shell).CreateShortcut($Path).TargetPath
    $root = [IO.Path]::GetFullPath($Folder).TrimEnd('\') + '\'
    [bool]($target -and [IO.Path]::GetFullPath($target).StartsWith($root, [StringComparison]::OrdinalIgnoreCase))
}

function Set-StartShortcut {
    <#
    .SYNOPSIS
    Writes the Start menu shortcut <Name>.lnk opening $Target with $Arguments, unless a shortcut of that name opens
    something outside $Target's folder. Rewritten on every install, so a moved exe or new arguments take effect.
    #>
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$Target,
        [string]$Arguments = '',
        [string]$Description = '',
        [switch]$AllUsers
    )
    $path = Get-StartShortcutPath $Name -AllUsers:$AllUsers
    $folder = Split-Path $Target
    if ((Test-Path -LiteralPath $path) -and -not (Test-OwnedShortcut $path $folder)) {
        Write-Warning "Left $path alone: it opens something outside $folder."
        return
    }
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($path)
    $link.TargetPath = $Target
    $link.Arguments = $Arguments
    $link.WorkingDirectory = $folder
    $link.IconLocation = "$Target,0"
    $link.Description = $Description
    $link.Save()
    "Wrote the Start menu shortcut $path."
}

function Remove-StartShortcut {
    <#
    .SYNOPSIS
    Removes the Start menu shortcut <Name>.lnk when it opens a file inside $Folder (the app's install folder).
    #>
    param(
        [Parameter(Mandatory)][string]$Name,
        [Parameter(Mandatory)][string]$Folder,
        [switch]$AllUsers
    )
    $path = Get-StartShortcutPath $Name -AllUsers:$AllUsers
    if (-not (Test-Path -LiteralPath $path)) { return }
    if (Test-OwnedShortcut $path $Folder) {
        Remove-Item -LiteralPath $path -Force
        "Removed the Start menu shortcut $path."
    } else {
        Write-Warning "Left $path alone: it opens something outside $Folder."
    }
}

Export-ModuleMember -Function Set-StartShortcut, Remove-StartShortcut, Get-StartShortcutPath
