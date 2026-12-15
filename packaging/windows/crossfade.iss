; Inno Setup script for Gleem Crossfade on Windows.
; Built by build-installer.ps1, which stages the files and passes
; /DAppVersion and /DStage.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef FileVersion
  ; VersionInfoVersion must be numeric; AppVersion may carry a suffix.
  #define FileVersion AppVersion
#endif
#ifndef Stage
  #define Stage "build\stage"
#endif

[Setup]
; Never change the AppId: it is how upgrades and the uninstaller find an
; existing installation.
AppId={{B06D5852-5DAD-4BC6-9B4A-BFF535431A7F}
AppName=Gleem Crossfade
AppVersion={#AppVersion}
AppVerName=Gleem Crossfade {#AppVersion}
AppPublisher=Anikeen UG (haftungsbeschränkt) & Co. KG
AppPublisherURL=https://gleem.gg/crossfade
AppSupportURL=https://github.com/gleem-gg/crossfade
AppCopyright=© 2026 Anikeen UG (haftungsbeschränkt) & Co. KG
VersionInfoVersion={#FileVersion}
DefaultDirName={autopf}\Gleem Crossfade
DisableProgramGroupPage=yes
; Installing a driver needs administrator rights.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 2004: per-process loopback/policy APIs the engine relies on.
MinVersion=10.0.19041
OutputBaseFilename=GleemCrossfade-{#AppVersion}-setup
SetupIconFile=gleem-crossfade.ico
UninstallDisplayIcon={app}\bin\gleem-crossfade.exe
UninstallDisplayName=Gleem Crossfade
LicenseFile={#Stage}\LICENSE.txt
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; A running Crossfade is quit through its own `--quit` (see [Code]), which
; also releases the per-app routes; Restart Manager would only kill it.
CloseApplications=no
SetupLogging=yes

[Files]
Source: "{#Stage}\*"; DestDir: "{app}"; Flags: recursesubdirs ignoreversion

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Icons]
Name: "{autoprograms}\Gleem Crossfade"; Filename: "{app}\bin\gleem-crossfade.exe"
; Not during updates: one the user deleted stays deleted.
Name: "{autodesktop}\Gleem Crossfade"; Filename: "{app}\bin\gleem-crossfade.exe"; Tasks: desktopicon; Check: not IsUpdate

[Registry]
; The app's own "Start at Login" entry (per user); removed on uninstall.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Gleem Crossfade"; Flags: uninsdeletevalue

[Run]
Filename: "{app}\bin\gleem-crossfade.exe"; Description: "Launch Gleem Crossfade"; Flags: nowait postinstall skipifsilent runasoriginaluser

[InstallDelete]
; Session bus files renamed in place while another app still used the bus
; (see ReleaseSessionBus).
Type: files; Name: "{app}\bin\*.bus-old"

[UninstallDelete]
; A session bus that outlives the uninstall (other GLib apps still use it)
; runs with bin\ as its working directory (GLib starts it there), so an
; empty bin\ stays until that bus exits.
Type: files; Name: "{app}\bin\*.bus-old"
Type: dirifempty; Name: "{app}\bin"
; Inno Setup only removes folders it created; also remove the install
; folder when it predates the installation (e.g. the naming service was set
; up by hand) but is empty once everything else is gone.
Type: dirifempty; Name: "{app}"

[UninstallRun]
; Runs before the files are removed: driver device, driver packages and the
; endpoint naming service (with its copy in Program Files).
Filename: "{app}\driver\crossfade-driver-setup.exe"; Parameters: "uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveCrossfadeDriver"

[Code]
const
  DriverOk = 0;
  DriverRebootNeeded = 3010;

var
  DriverNeedsRestart: Boolean;

// Ask a running Crossfade to quit (it saves, unloads its devices and
// clears per-app routes), wait for it, and only force it as a last resort.
// GLib on Windows runs one session bus per user: gdbus.exe, started by
// whichever GLib app needed it first, from that app's folder. When that is
// our bin\, it holds files there. With no clients left it exits on its own a
// few seconds later. If other GLib apps (Gleem Demilune, ...) are still
// connected it never exits, and stopping it would make all of them exit too
// (GLib closes the app with the bus connection). So, instead of stopping it,
// move its files out of the way: running images can be moved on the same
// volume, and the bus keeps running from the moved copies. Elsewhere they
// are renamed in place to *.bus-old, which the next install deletes.
// Kept in step with Gleem Demilune's installer, which shares the bus.
procedure ReleaseSessionBus(const BinDir: String);
var
  Script: String;
  ResultCode: Integer;
begin
  // {tmp}, not %TEMP%: setup may run as administrator, and must not run a
  // script that other programs of the user could have replaced.
  Script := ExpandConstant('{tmp}\gleem-crossfade-release-bus.ps1');
  SaveStringToFile(Script,
    'param([string]$Bin)' + #13#10 +
    '$bin = [IO.Path]::GetFullPath($Bin).TrimEnd("\") + "\"' + #13#10 +
    'Get-ChildItem $env:TEMP -Directory -Filter "gleem-crossfade-bus-*" -ErrorAction SilentlyContinue |' +
    ' Remove-Item -Recurse -Force -ErrorAction SilentlyContinue' + #13#10 +
    '$bus = @(Get-Process gdbus -ErrorAction SilentlyContinue | Where-Object {' +
    ' $_.Path -and $_.Path.StartsWith($bin, [StringComparison]::OrdinalIgnoreCase) })' + #13#10 +
    'if (-not $bus) { exit 0 }' + #13#10 +
    '$bus | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue' + #13#10 +
    'foreach ($p in $bus) {' + #13#10 +
    '  if ($p.HasExited) { continue }' + #13#10 +
    // Windows keeps reporting the paths the files had when they were loaded,
    // also after an earlier install moved them; only files that cannot be
    // opened exclusively for writing are really the bus's. (A loaded image
    // can still be opened exclusively for reading.)
    '  $files = @($p.Path) + @($p.Modules | ForEach-Object FileName) | Where-Object {' +
    ' $_ -and $_.StartsWith($bin, [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $_) } |' +
    ' Select-Object -Unique | Where-Object {' +
    ' try { [IO.File]::Open($_, "Open", "ReadWrite", "None").Dispose(); $false } catch { $true } }' + #13#10 +
    '  if (-not $files) { continue }' + #13#10 +
    '  $dest = Join-Path $env:TEMP ("gleem-crossfade-bus-" + $p.Id + "-" + [DateTime]::Now.Ticks)' + #13#10 +
    '  New-Item -ItemType Directory -Force $dest | Out-Null' + #13#10 +
    '  foreach ($f in $files) {' + #13#10 +
    '    try { Move-Item -LiteralPath $f -Destination $dest -Force -ErrorAction Stop }' + #13#10 +
    '    catch { Rename-Item -LiteralPath $f -NewName ((Split-Path $f -Leaf) + ".bus-old") -ErrorAction SilentlyContinue }' + #13#10 +
    '  }' + #13#10 +
    '}' + #13#10, False);
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -ExecutionPolicy Bypass -File "' + Script + '" -Bin "' + BinDir + '"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  DeleteFile(Script);
end;

procedure QuitRunningCrossfade(const Exe: String);
var
  ResultCode: Integer;
begin
  if FileExists(Exe) then
    Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -Command "Wait-Process -Name gleem-crossfade -Timeout 10 -ErrorAction SilentlyContinue"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM gleem-crossfade.exe', '', SW_HIDE,
    ewWaitUntilTerminated, ResultCode);
  // A session bus GLib started from bin\ holds files there (see above).
  ReleaseSessionBus(ExtractFileDir(Exe));
end;

// ---- Updates ----
// The app runs its downloaded installer with /SILENT (or /VERYSILENT) and
// /RELAUNCH=window or /RELAUNCH=hidden, and is started again in the very
// end (DeinitializeSetup), the way it was running before. It stays open until PrepareToInstall
// quits it: if the user declines the admin prompt, nothing happened. Kept in
// step with the installer of Gleem Demilune.
var
  ClosedExe: String;

function IsUpdate(): Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH}') <> '';
end;

function RelaunchParameters(): String;
begin
  if CompareText(ExpandConstant('{param:RELAUNCH}'), 'hidden') = 0 then
    Result := '--hidden'
  else
    Result := '';
end;

// Runs last, after the files and the driver are in place, and also when the update failed
// after it had closed the app: the app then tells the user which it was.
procedure DeinitializeSetup();
var
  ResultCode: Integer;
begin
  if IsUpdate() and (ClosedExe <> '') and FileExists(ClosedExe) then
    ExecAsOriginalUser(ClosedExe, RelaunchParameters(), '', SW_SHOWNORMAL, ewNoWait, ResultCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  // Upgrades: the running app holds its files and the driver open.
  ClosedExe := ExpandConstant('{app}\bin\gleem-crossfade.exe');
  QuitRunningCrossfade(ClosedExe);
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  QuitRunningCrossfade(ExpandConstant('{app}\bin\gleem-crossfade.exe'));
  Result := True;
end;

procedure InstallDriver();
var
  ResultCode: Integer;
  Log: String;
  Output: AnsiString;
begin
  WizardForm.StatusLabel.Caption := 'Installing the Crossfade audio driver...';
  Log := ExpandConstant('{tmp}\driver-setup.log');
  Exec(ExpandConstant('{cmd}'),
    '/C ""' + ExpandConstant('{app}\driver\crossfade-driver-setup.exe') + '" install > "' + Log + '" 2>&1"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  if ResultCode = DriverRebootNeeded then
    DriverNeedsRestart := True
  else if ResultCode <> DriverOk then
  begin
    LoadStringFromFile(Log, Output);
    SuppressibleMsgBox(
      'Gleem Crossfade was installed, but its audio driver could not be set up, ' +
      'so the virtual devices are not available yet.' + #13#10#13#10 +
      'Development builds of the driver only load in Windows test-signing mode ' +
      '(see driver\README.md in the source).' + #13#10#13#10 +
      'Details:' + #13#10 + String(Output),
      mbError, MB_OK, IDOK);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    InstallDriver();
end;

function NeedRestart(): Boolean;
begin
  Result := DriverNeedsRestart;
end;
