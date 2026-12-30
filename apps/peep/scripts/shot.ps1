# Saves a screenshot of the primary screen (or a rectangle of it) to a PNG, for checking Peep by eye.
#   pwsh -NoProfile -File scripts/shot.ps1 out.png [-X 0 -Y 0 -W 0 -H 0]
param([string]$Out, [int]$X = 0, [int]$Y = 0, [int]$W = 0, [int]$H = 0)
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Dpi { [DllImport("user32")] public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr c); }
'@
[Dpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
if ($W -le 0) { $W = $screen.Width; $H = $screen.Height }
$bitmap = New-Object Drawing.Bitmap $W, $H
$g = [Drawing.Graphics]::FromImage($bitmap)
$g.CopyFromScreen($X, $Y, 0, 0, $bitmap.Size)
$bitmap.Save($Out)
$g.Dispose(); $bitmap.Dispose()
