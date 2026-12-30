; The windowsill suite installer: unsigned Inno Setup 6, per-machine, one UAC prompt (docs/install.md, "The suite
; installer"; docs/decisions.md, 2026-11-14 "v1 release shape" and 2026-11-16 "v1 release details").
;
; Inno Setup only unpacks: it puts the release build, the install scripts, and the native bundles in
; {app}\payload in the repo's own layout, then runs installer\setup.ps1 there, which calls each app's own
; scripts/install.ps1 (and through it scripts/uiaccess-install.psm1). So the installer and a hand install run the
; same steps. The uninstaller runs installer\remove.ps1 the same way. Build it with installer\build.ps1, which
; stages the payload and passes the defines below.
;
;   Stage       the staged payload folder (build.ps1 writes it)
;   AppVersion  the displayed version, sill::update::SUITE_VERSION (crates/sill/src/update.rs)
;   FileVersion the numeric Windows file version
;   VcMinor, VcBuild  the bundled Visual C++ runtime's version (14.<VcMinor>.<VcBuild>)

#ifndef Stage
  #error Build with installer\build.ps1, which stages the payload and defines Stage.
#endif
#ifndef AppVersion
  #error Build with installer\build.ps1, which reads AppVersion from crates/sill/src/update.rs.
#endif
#ifndef FileVersion
  #define FileVersion "1.0.0.0"
#endif
#ifndef VcBuild
  #error Build with installer\build.ps1, which bundles vc_redist.x64.exe and defines VcMinor and VcBuild.
#endif

[Setup]
; Never change AppId: Windows finds an existing install (for upgrades and uninstall) by it.
AppId={{6F1C3C55-2B8E-4D0B-9C1E-5A7E0D2B9F41}
AppName=windowsill
AppVersion={#AppVersion}
AppVerName=windowsill {#AppVersion}
AppPublisher=Dante Martin
AppPublisherURL=https://github.com/dante32683/windowsill
AppSupportURL=https://github.com/dante32683/windowsill/issues
AppUpdatesURL=https://github.com/dante32683/windowsill/releases
VersionInfoVersion={#FileVersion}
VersionInfoProductVersion={#FileVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
; Per-machine: the uiAccess residents must live in Program Files (docs/decisions.md, 2026-11-14).
PrivilegesRequired=admin
DefaultDirName={autopf}\windowsill
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=no
; Not Windows on ARM, though it runs x64 apps: its Explorer is an ARM64 process, which can't load Flip's x64 menu DLL.
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 11 24H2, the oldest build we test (docs/decisions.md, 2026-12-19). The same minimum is in Flip's install.ps1
; and in Flip's and Banners' AppxManifest.xml; [Messages] below says it in words.
MinVersion=10.0.26100
; The apps are quit by setup.ps1 (WM_CLOSE to each app's own window), not by the Restart Manager.
CloseApplications=no
RestartApplications=no
OutputBaseFilename=windowsill-{#AppVersion}-setup
OutputDir=out
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=windowsill
SetupLogging=yes

[Messages]
; What Setup says below MinVersion. Inno's own text doesn't name the version it needs.
WindowsVersionNotSupported=windowsill needs Windows 11 24H2 or later.

[Types]
Name: "full"; Description: "All six apps"
Name: "custom"; Description: "Choose apps"; Flags: iscustom

[Components]
; All six are checked by default (docs/decisions.md, 2026-11-16).
Name: "banners"; Description: "Banners: grouped notification cards in place of Windows' banners"; Types: full custom
Name: "flip"; Description: "Flip: file conversion from Explorer's right-click menu"; Types: full custom
Name: "glimpse"; Description: "Glimpse: screenshots, screen recording, and markup"; Types: full custom
Name: "peep"; Description: "Peep: press Space in Explorer to preview a file"; Types: full custom
Name: "scout"; Description: "Scout: file search, by name or by the text inside files"; Types: full custom
Name: "stash"; Description: "Stash: searchable clipboard history in place of Win+V"; Types: full custom

[Files]
; What setup.ps1 and remove.ps1 need stays in {app}\payload after the install: the scripts, the bundle manifest,
; and scout-index.exe (the service's uninstall must run from a copy other than the installed one). The release
; exes and native bundles are unpacked only for the install and deleted after it.
Source: "{#Stage}\installer\*.ps1"; DestDir: "{app}\payload\installer"; Flags: ignoreversion
Source: "{#Stage}\scripts\*"; DestDir: "{app}\payload\scripts"; Flags: ignoreversion
Source: "{#Stage}\tools\*"; DestDir: "{app}\payload\tools"; Flags: ignoreversion
Source: "{#Stage}\apps\*"; DestDir: "{app}\payload\apps"; Flags: ignoreversion recursesubdirs
Source: "{#Stage}\target\release\scout-index.exe"; DestDir: "{app}\payload\target\release"; Flags: ignoreversion
Source: "{#Stage}\target\release\*"; Excludes: "scout-index.exe"; DestDir: "{app}\payload\target\release"; Flags: ignoreversion deleteafterinstall
Source: "{#Stage}\bundles\*"; DestDir: "{app}\payload\bundles"; Flags: ignoreversion recursesubdirs deleteafterinstall
; The Visual C++ runtime installer, unpacked only when the machine's runtime is older (InstallVcRuntime).
Source: "{#Stage}\vcredist\vc_redist.x64.exe"; Flags: dontcopy
Source: "{#Stage}\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\THIRD-PARTY-NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion

[UninstallDelete]
; Setup's log, and the folders the install-only files (deleteafterinstall) were unpacked into, which Inno doesn't
; record for removal. Everything under payload is Setup's own.
Type: files; Name: "{app}\setup.log"
Type: filesandordirs; Name: "{app}\payload"
Type: dirifempty; Name: "{app}"

[Code]
const
  // The checkbox text docs/decisions.md (2026-11-16) names.
  RemoveDataText = 'Also remove my settings and history';
  // Where the Visual C++ 2015-2022 runtime records its version (Microsoft Learn, "Latest supported Visual C++
  // Redistributable downloads": Installed, Major, Minor, Bld under this key).
  VcRuntimeKey = 'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64';
  VcMinor = {#VcMinor};
  VcBuild = {#VcBuild};
  // vc_redist's exit codes that mean the runtime is there: done, done but restart, a newer one already installed.
  VcDone = 0;
  VcRestart = 3010;
  VcNewerPresent = 1638;
  IssuesUrl = 'https://github.com/dante32683/windowsill/issues';
  // Shown when AppFolderSafe refuses.
  UnsafeFolderText = 'The windowsill folder already exists and is a link, or is not limited to administrators, so ' +
    'Setup will not run anything from it. Delete the folder (or fix its permissions), then run Setup again.';

var
  SetupFailed: Boolean;
  // Setup runs as the signed-in user, not as an administrator who approved it, so Banners and Flip can install.
  DesktopUserIsSelf: Boolean;
  RemoveData: Boolean;
  // The Visual C++ runtime asked for a restart, which Setup's last page then offers.
  RuntimeNeedsRestart: Boolean;

function VcRuntimeCurrent: Boolean;
var
  Installed, Major, Minor, Build: Cardinal;
begin
  Result := RegQueryDWordValue(HKLM64, VcRuntimeKey, 'Installed', Installed) and (Installed = 1) and
    RegQueryDWordValue(HKLM64, VcRuntimeKey, 'Major', Major) and
    RegQueryDWordValue(HKLM64, VcRuntimeKey, 'Minor', Minor) and
    RegQueryDWordValue(HKLM64, VcRuntimeKey, 'Bld', Build) and
    ((Major > 14) or ((Major = 14) and ((Minor > VcMinor) or ((Minor = VcMinor) and (Build >= VcBuild)))));
end;

// Every app links the Visual C++ runtime, which a clean Windows lacks. Returns False when it couldn't install.
function InstallVcRuntime: Boolean;
var
  Code: Integer;
begin
  Result := True;
  if VcRuntimeCurrent then Exit;
  WizardForm.StatusLabel.Caption := 'Installing the Visual C++ runtime...';
  ExtractTemporaryFile('vc_redist.x64.exe');
  if not Exec(ExpandConstant('{tmp}\vc_redist.x64.exe'), '/install /quiet /norestart', '', SW_HIDE,
      ewWaitUntilTerminated, Code) then
    Code := -1;
  Log(Format('vc_redist.x64.exe exited %d', [Code]));
  RuntimeNeedsRestart := Code = VcRestart;
  Result := (Code = VcDone) or (Code = VcRestart) or (Code = VcNewerPresent);
end;

// The 64-bit Windows PowerShell: in 64-bit install mode {sys} is the real System32, and {cmd} is the 64-bit cmd,
// which can't see the Sysnative alias a 32-bit process uses.
function PowerShellExe: String;
begin
  Result := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
end;

// Doubles the single quotes in a path, for one inside a PowerShell single-quoted string.
function PsQuote(const Path: String): String;
begin
  Result := Path;
  StringChangeEx(Result, '''', '''''', True);
end;

// Whether the install folder and its payload folder, where they already exist, are safe to run scripts from: not
// links or junctions, owned by SYSTEM, Administrators, or TrustedInstaller, and with no write access for anyone
// else. The same rule as Assert-AdminOnly in scripts/uiaccess-install.psm1 (its comments give the reasons); the
// check is inline here because it must run before anything in the payload does, and Setup's own temp folder is
// writable by a normal user. Run from System32 with no profile, it exits 0 when safe.
function AppFolderSafe: Boolean;
var
  App, Script: String;
  Code: Integer;
begin
  App := PsQuote(ExpandConstant('{app}'));
  Script :=
    '$t=@(''S-1-5-18'',''S-1-5-32-544'',''S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'',''S-1-3-0'');' +
    '$s=[Security.Principal.SecurityIdentifier];' +
    'foreach($p in @(''' + App + ''',''' + App + '\payload'')){' +
    '$i=Get-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue; if(-not $i){continue};' +
    // FileAttributes.ReparsePoint
    'if($i.Attributes -band 1024){exit 1};' +
    '$a=Get-Acl -LiteralPath $p;' +
    'if($t -notcontains $a.GetOwner($s).Value){exit 2};' +
    // The write rights of scripts/uiaccess-install.psm1's $script:WriteRights.
    'if($a.GetAccessRules($true,$true,$s) | Where-Object {$_.AccessControlType -eq ''Allow'' -and ' +
    '([int64]$_.FileSystemRights -band 1343029590) -and $t -notcontains $_.IdentityReference.Value}){exit 3}};' +
    'exit 0';
  if not Exec(PowerShellExe, '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Script + '"',
      ExpandConstant('{sys}'), SW_HIDE, ewWaitUntilTerminated, Code) then
    Code := -1;
  Log(Format('Folder check exited %d (0 is safe)', [Code]));
  Result := Code = 0;
end;

// Runs a payload script with Windows PowerShell 5.1 (the only PowerShell a clean Windows has), its output and
// errors appended to LogFile through cmd's redirection, so native commands' output lands there too. cmd runs
// with /d so an AutoRun command a normal user set in their registry doesn't run with Setup's rights. Returns the
// exit code, or -1 when it couldn't start.
function RunScript(const Script, Arguments, LogFile: String): Integer;
var
  Line: String;
  Code: Integer;
begin
  Line := '/d /c ""' + PowerShellExe + '" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' +
    ExpandConstant('{app}\payload\installer\') + Script + '" ' + Arguments + ' >> "' + LogFile + '" 2>&1"';
  Log('Running: cmd.exe ' + Line);
  if Exec(ExpandConstant('{cmd}'), Line, ExpandConstant('{app}\payload'), SW_HIDE, ewWaitUntilTerminated, Code) then
    Result := Code
  else
    Result := -1;
  Log(Format('%s exited %d', [Script, Result]));
end;

function SelectedApps: String;
begin
  Result := '';
  if WizardIsComponentSelected('banners') then Result := Result + 'Banners,';
  if WizardIsComponentSelected('flip') then Result := Result + 'Flip,';
  if WizardIsComponentSelected('glimpse') then Result := Result + 'Glimpse,';
  if WizardIsComponentSelected('peep') then Result := Result + 'Peep,';
  if WizardIsComponentSelected('scout') then Result := Result + 'Scout,';
  if WizardIsComponentSelected('stash') then Result := Result + 'Stash,';
  if Result <> '' then Delete(Result, Length(Result), 1);
end;

// Whether the install folder is inside 64-bit Program Files, whose permissions a new subfolder inherits: only
// administrators may change it. Elsewhere (a /DIR such as C:\windowsill, which inherits C:\'s "Authenticated Users:
// Modify") Setup would run its scripts elevated from a folder any user can change, and the uninstall would then
// refuse that folder (AppFolderSafe). The wizard has no folder page, so only /DIR reaches this.
function AppFolderInProgramFiles: Boolean;
var
  ProgramFiles, App: String;
begin
  ProgramFiles := Lowercase(AddBackslash(ExpandFileName(ExpandConstant('{commonpf64}'))));
  App := Lowercase(AddBackslash(ExpandFileName(ExpandConstant('{app}'))));
  Result := (Pos(ProgramFiles, App) = 1) and (Length(App) > Length(ProgramFiles));
end;

function NeedRestart: Boolean;
begin
  Result := RuntimeNeedsRestart;
end;

// What the install changes beyond copying files, on the Ready page, where it can still be canceled.
function UpdateReadyMemo(Space, NewLine, MemoUserInfoInfo, MemoDirInfo, MemoTypeInfo, MemoComponentsInfo,
  MemoGroupInfo, MemoTasksInfo: String): String;
begin
  Result := MemoComponentsInfo + NewLine + NewLine + 'What Setup changes:' + NewLine +
    Space + 'New apps start when you sign in, except Flip (Settings > Apps > Startup).' + NewLine +
    Space + 'Scout adds a background service that indexes file names.' + NewLine +
    Space + 'Setup makes a certificate for each app and tells Windows to trust it.' + NewLine +
    Space + 'The private keys are deleted right after the apps are signed.' + NewLine +
    Space + 'The apps check GitHub once a day for a new version. You can turn this off.';
end;

// The apps setup.ps1 names on its last line when any failed ("Failed: Peep, Stash"), or an empty string.
function FailedApps(const LogFile: String): String;
var
  Lines: TArrayOfString;
  I: Integer;
begin
  Result := '';
  if not LoadStringsFromFile(LogFile, Lines) then Exit;
  for I := 0 to GetArrayLength(Lines) - 1 do
    if Pos('Failed: ', Lines[I]) = 1 then Result := Trim(Copy(Lines[I], Length('Failed: ') + 1, Length(Lines[I])));
end;

// How to start each chosen app, for the last page: nothing opens by itself after Setup.
function FirstSteps: String;
begin
  Result := '';
  if WizardIsComponentSelected('stash') then
    Result := Result + 'Stash: press Win+V for your clipboard history.' + #13#10;
  if WizardIsComponentSelected('scout') then
    Result := Result + 'Scout: press Win+F to find files.' + #13#10;
  if WizardIsComponentSelected('glimpse') then
    Result := Result + 'Glimpse: press Win+Shift+S for a screenshot, or Win+Shift+R to record.' + #13#10;
  if WizardIsComponentSelected('peep') then
    Result := Result + 'Peep: select a file in Explorer and press Space.' + #13#10;
  if WizardIsComponentSelected('flip') and DesktopUserIsSelf then
    Result := Result + 'Flip: right-click a file in Explorer and choose Flip.' + #13#10;
  if WizardIsComponentSelected('banners') and DesktopUserIsSelf then
    Result := Result + 'Banners: right-click its icon by the clock and choose All apps, or pick apps under Apps ' +
      'shown by Banners. Until you do, Windows shows its own banners.' + #13#10;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID <> wpFinished) or SetupFailed then Exit;
  WizardForm.FinishedLabel.Caption := 'Setup is done.' + #13#10#13#10 + FirstSteps;
  WizardForm.FinishedLabel.AdjustHeight;
  // The restart question, when there is one, moves below the longer text.
  WizardForm.YesRadio.Top := WizardForm.FinishedLabel.Top + WizardForm.FinishedLabel.Height + ScaleY(8);
  WizardForm.NoRadio.Top := WizardForm.YesRadio.Top + WizardForm.YesRadio.Height + ScaleY(4);
end;

// Runs before Setup unpacks anything: nothing may be extracted into, or later run from, a folder others can change.
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not AppFolderInProgramFiles then
    Result := 'windowsill installs only inside ' + ExpandConstant('{commonpf64}') + ', where only administrators ' +
      'can change its files, and Setup was given ' + ExpandConstant('{app}') + '. Run Setup again without /DIR, or ' +
      'with a folder inside ' + ExpandConstant('{commonpf64}') + '.'
  else if not AppFolderSafe then
    Result := UnsafeFolderText;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  LogFile: String;
  Code: Integer;
begin
  if CurStep <> ssPostInstall then Exit;
  LogFile := ExpandConstant('{app}\setup.log');
  DeleteFile(LogFile);
  if not InstallVcRuntime then begin
    SetupFailed := True;
    SuppressibleMsgBox('The Visual C++ runtime did not install, so the apps were not installed. The details are ' +
      'in Setup''s log.', mbError, MB_OK, IDOK);
    Exit;
  end;
  // Said before the apps install, so it isn't missed at the end of a long step.
  // setup.ps1 skips Banners and Flip on its own; this only tells the user.
  DesktopUserIsSelf := RunScript('setup.ps1', '-DesktopUserCheck', LogFile) = 0;
  if (WizardIsComponentSelected('banners') or WizardIsComponentSelected('flip')) and not DesktopUserIsSelf then
    SuppressibleMsgBox('Setup will skip Banners and Flip, because you''re signed in to a standard account. ' +
      'For now they can only be installed from an administrator account.', mbInformation, MB_OK, IDOK);
  WizardForm.StatusLabel.Caption := 'Installing the apps. This can take a few minutes...';
  Code := RunScript('setup.ps1', '-Apps "' + SelectedApps + '"', LogFile);
  if Code <> 0 then begin
    SetupFailed := True;
    SuppressibleMsgBox('These apps did not install: ' + FailedApps(LogFile) + '.' + #13#10#13#10 + 'Run Setup again. ' +
      'If it fails again, report it at ' + IssuesUrl + ' with the file ' + LogFile + '.', mbError, MB_OK, IDOK);
  end;
end;

// A silent install's exit code says whether every app installed (Inno's own codes stop at 8).
function GetCustomSetupExitCode: Integer;
begin
  if SetupFailed then Result := 9 else Result := 0;
end;

// The uninstaller has no wizard pages, so the remove box is a small form of its own. A silent uninstall takes
// /REMOVEDATA=1 instead. Returns False when the user cancels.
function AskRemoveData(var Remove: Boolean): Boolean;
var
  Form: TSetupForm;
  Prompt: TNewStaticText;
  Box: TNewCheckBox;
  OkButton, CancelButton: TNewButton;
begin
  Form := CreateCustomForm(ScaleX(380), ScaleY(140), False, True);
  try
    Form.Caption := 'Uninstall windowsill';
    Prompt := TNewStaticText.Create(Form);
    Prompt.Parent := Form;
    Prompt.Left := ScaleX(16);
    Prompt.Top := ScaleY(16);
    Prompt.Width := Form.ClientWidth - ScaleX(32);
    Prompt.WordWrap := True;
    Prompt.Caption := 'This removes the windowsill apps. Your settings, your Stash history, and the ' +
      'originals Flip saved for Undo are kept unless you check the box.';
    Box := TNewCheckBox.Create(Form);
    Box.Parent := Form;
    Box.Left := ScaleX(16);
    Box.Top := ScaleY(60);
    Box.Width := Form.ClientWidth - ScaleX(32);
    Box.Caption := RemoveDataText;
    OkButton := TNewButton.Create(Form);
    OkButton.Parent := Form;
    OkButton.Caption := 'Uninstall';
    OkButton.ModalResult := mrOk;
    OkButton.Default := True;
    OkButton.Width := ScaleX(90);
    OkButton.Top := Form.ClientHeight - ScaleY(40);
    OkButton.Left := Form.ClientWidth - ScaleX(200);
    CancelButton := TNewButton.Create(Form);
    CancelButton.Parent := Form;
    CancelButton.Caption := 'Cancel';
    CancelButton.ModalResult := mrCancel;
    CancelButton.Cancel := True;
    CancelButton.Width := ScaleX(90);
    CancelButton.Top := OkButton.Top;
    CancelButton.Left := Form.ClientWidth - ScaleX(100);
    Result := Form.ShowModal = mrOk;
    Remove := Box.Checked;
  finally
    Form.Free;
  end;
end;

// Asks about the data and checks the folder; nothing is removed yet, because Windows' own "Are you sure you want to
// completely remove windowsill?" comes after this function (Setup.Uninstall.pas in Inno Setup's source).
function InitializeUninstall: Boolean;
begin
  if UninstallSilent then begin
    RemoveData := ExpandConstant('{param:REMOVEDATA|0}') = '1';
    Result := True;
  end else
    Result := AskRemoveData(RemoveData);
  if not Result then Exit;
  if not AppFolderSafe then begin
    SuppressibleMsgBox(UnsafeFolderText, mbError, MB_OK, IDOK);
    Result := False;
  end;
end;

// The cleanup runs at usUninstall: after that question, with Inno's progress window up, and before Inno deletes
// anything, so a failure can stop the uninstall (Abort, which Inno treats as fatal at this step) with the payload
// (the scripts and scout-index.exe the cleanup needs) still in place for a retry. remove.ps1 skips what is already
// gone.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Arguments, LogFile: String;
  Code: Integer;
begin
  if CurUninstallStep <> usUninstall then Exit;
  if UninstallProgressForm <> nil then UninstallProgressForm.StatusLabel.Caption := 'Removing the apps...';
  // The log goes in the user's temp folder: {app} is about to be deleted.
  LogFile := ExpandConstant('{%TEMP}\windowsill-uninstall.log');
  DeleteFile(LogFile);
  Arguments := '';
  if RemoveData then Arguments := '-RemoveData';
  Code := RunScript('remove.ps1', Arguments, LogFile);
  if Code <> 0 then begin
    SuppressibleMsgBox('Some parts of windowsill could not be removed. Run the uninstall again to ' +
      'finish. The details are in ' + LogFile + '.', mbError, MB_OK, IDOK);
    Abort;
  end;
end;
