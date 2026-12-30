# Opens `peep view <file>`, screenshots the screen after it settles, then closes it. For checking a
# viewer by eye without Explorer:
#   pwsh -NoProfile -File scripts/view.ps1 <file> <out.png> [-Wait 1500] [-Exe ..\..\target\debug\peep.exe] [-Keys F]
# -Keys sends key presses (System.Windows.Forms SendKeys syntax) to the preview before the screenshot.
param([string]$File, [string]$Out, [int]$Wait = 1500, [string]$Exe = "$PSScriptRoot\..\..\..\target\debug\peep.exe", [string]$Keys = '')
$p = Start-Process -FilePath $Exe -ArgumentList @('view', "`"$File`"") -WindowStyle Hidden -PassThru
Start-Sleep -Milliseconds $Wait
if ($Keys) {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Front {
 [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32",CharSet=CharSet.Unicode)] public static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
 public static string Class() { var s = new StringBuilder(64); GetClassNameW(GetForegroundWindow(), s, 64); return s.ToString(); }
}
'@
    # Keys go to whatever is in front, so send them only to the preview.
    # The shared preview card's input window (`crates/preview-card`).
    if ([Front]::Class() -eq 'WindowsillCardInput') {
        [System.Windows.Forms.SendKeys]::SendWait($Keys)
        Start-Sleep -Milliseconds 600
    } else {
        Write-Warning "The preview isn't in front ($([Front]::Class())); keys not sent."
    }
}
& "$PSScriptRoot\shot.ps1" $Out
if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }
