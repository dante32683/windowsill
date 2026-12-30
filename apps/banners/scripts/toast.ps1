# Sends a test toast as Windows PowerShell 5.1, which Banners can handle through its configured app rule (on a fresh
# install, add the rule with take-powershell.ps1 first).
# Run with C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -File scripts\toast.ps1 -Title x -Body y
# -SuppressPopup hides this toast's native banner but still sends it to the listener and Notification Center;
# it changes no notification settings.
# -Picture puts an image file in the toast's logo slot, like an Edge toast with a sender profile picture.
param([string]$Title = "Test toast", [string]$Body = "Hello from PowerShell", [switch]$SuppressPopup, [string]$Picture)
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom, ContentType = WindowsRuntime] | Out-Null
$esc = { param($s) [Security.SecurityElement]::Escape($s) }
$image = if ($Picture) { "<image placement='appLogoOverride' src='$(& $esc $Picture)' hint-crop='none'/>" } else { "" }
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$(& $esc $Title)</text><text>$(& $esc $Body)</text>$image</binding></visual></toast>")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
$toast.SuppressPopup = $SuppressPopup.IsPresent
$aumid = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($aumid).Show($toast)
