#define AppVersion "0.3.1"
#ifndef ReleaseDir
  #error ReleaseDir must point to the Rust release binaries
#endif

[Setup]
AppId={{DB22F244-1EB5-42EF-A4B2-C5925910C22A}
AppName=SizeShelf
AppVersion={#AppVersion}
AppPublisher=0xchristom
DefaultDirName={localappdata}\Programs\SizeShelf
DisableDirPage=yes
DisableProgramGroupPage=yes
UsePreviousAppDir=no
UsePreviousTasks=no
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputBaseFilename=SizeShelf-{#AppVersion}-windows-x64-setup
SetupIconFile=..\assets\SizeShelf.ico
UninstallDisplayIcon={app}\sizeshelf.exe
UninstallDisplayName=SizeShelf
VersionInfoVersion={#AppVersion}
VersionInfoCompany=0xchristom
VersionInfoDescription=SizeShelf Setup
WizardStyle=modern
LanguageDetectionMethod=none
UsePreviousLanguage=no
Compression=lzma2
SolidCompression=yes
ChangesAssociations=yes
CloseApplications=no
RestartApplications=no

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "pl"; MessagesFile: "compiler:Languages\Polish.isl"

[CustomMessages]
en.StartExplorer=Start SizeShelf in Explorer at sign-in
pl.StartExplorer=Uruchamiaj SizeShelf w Eksploratorze po zalogowaniu
en.StartScheduler=Run scheduled measurements at sign-in
pl.StartScheduler=Uruchamiaj zaplanowane pomiary po zalogowaniu
en.CloseSizeShelf=Close the open SizeShelf windows and try again.
pl.CloseSizeShelf=Zamknij otwarte okna SizeShelf i spróbuj ponownie.
en.BadInstallPath=Setup requires a regular installation folder at %1.
pl.BadInstallPath=Instalator wymaga zwykłego folderu instalacji w %1.
en.Measure=Measure this folder
pl.Measure=Zmierz ten folder
en.MeasureTree=Measure this folder tree
pl.MeasureTree=Zmierz drzewo tego folderu
en.FolderSettings=Folder settings
pl.FolderSettings=Ustawienia folderu
en.DriveSettings=Drive settings
pl.DriveSettings=Ustawienia dysku

[Tasks]
Name: "explorerstartup"; Description: "{cm:StartExplorer}"
Name: "scheduledstartup"; Description: "{cm:StartScheduler}"

[Files]
Source: "{#ReleaseDir}\sizeshelf.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#ReleaseDir}\sizeshelf-view.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\NOTICE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\SizeShelf"; Filename: "{app}\sizeshelf.exe"; Parameters: "--settings"; WorkingDir: "{app}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SizeShelf.View"; ValueData: """{app}\sizeshelf-view.exe"""; Tasks: explorerstartup; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "SizeShelf.Scheduler"; ValueData: """{app}\sizeshelf.exe"" --scheduler"; Tasks: scheduledstartup; Flags: uninsdeletevalue

Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Measure"; ValueType: string; ValueData: "SizeShelf - {cm:Measure}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Measure"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Single"
Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Measure\command"; ValueType: string; ValueData: """{app}\sizeshelf.exe"" --scan ""%1\."""
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\SizeShelf.View"; ValueType: string; ValueData: "SizeShelf - {cm:MeasureTree}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\SizeShelf.View"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Single"
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\SizeShelf.View\command"; ValueType: string; ValueData: """{app}\sizeshelf.exe"" --view ""%V\."""
Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Settings"; ValueType: string; ValueData: "SizeShelf - {cm:FolderSettings}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Settings"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Single"
Root: HKCU; Subkey: "Software\Classes\Directory\shell\SizeShelf.Settings\command"; ValueType: string; ValueData: """{app}\sizeshelf.exe"" --settings ""%1\."""
Root: HKCU; Subkey: "Software\Classes\Drive\shell\SizeShelf.Settings"; ValueType: string; ValueData: "SizeShelf - {cm:DriveSettings}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Drive\shell\SizeShelf.Settings"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Single"
Root: HKCU; Subkey: "Software\Classes\Drive\shell\SizeShelf.Settings\command"; ValueType: string; ValueData: """{app}\sizeshelf.exe"" --settings ""%1\."""

[Run]
Filename: "{app}\sizeshelf-view.exe"; Flags: nowait runhidden
Filename: "{app}\sizeshelf.exe"; Parameters: "--scheduler"; Flags: nowait runhidden

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  LegacyUninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\SizeShelf';
  AttrDirectory = $10;
  AttrReparsePoint = $400;
  InvalidAttrs = $FFFFFFFF;

var
  LegacyInstall: Boolean;

function GetFileAttributes(Path: String): LongWord;
  external 'GetFileAttributesW@kernel32.dll stdcall';

function InstallPath: String;
begin
  Result := ExpandConstant('{localappdata}\Programs\SizeShelf');
end;

function PlainPath(const Path: String; IsDirectory: Boolean): Boolean;
var
  Attr: LongWord;
begin
  Attr := GetFileAttributes(Path);
  if Attr = InvalidAttrs then begin
    Result := not FileExists(Path) and not DirExists(Path);
    Exit;
  end;
  Result := ((Attr and AttrReparsePoint) = 0) and
    (((Attr and AttrDirectory) <> 0) = IsDirectory);
end;

function ValidInstallPaths(const Base: String): Boolean;
begin
  Result := PlainPath(ExtractFileDir(Base), True) and PlainPath(Base, True) and
    PlainPath(Base + '\sizeshelf.exe', False) and
    PlainPath(Base + '\sizeshelf-view.exe', False) and
    PlainPath(Base + '\sizeshelf-uninstall.exe', False) and
    PlainPath(Base + '\Setup.ps1', False) and
    PlainPath(Base + '\README.md', False) and
    PlainPath(Base + '\LICENSE', False) and
    PlainPath(Base + '\NOTICE', False) and
    PlainPath(Base + '\ACCEPTANCE.md', False);
end;

function InUse(const Path: String): Boolean;
var
  Probe: TFileStream;
begin
  Result := False;
  if not FileExists(Path) then
    Exit;
  try
    Probe := TFileStream.Create(Path, fmOpenReadWrite or fmShareExclusive);
    Probe.Free;
  except
    Result := True;
  end;
end;

function StopApps(const Base: String): Boolean;
var
  Attempt, ExitCode: Integer;
  App, View, OldUninstaller: String;
begin
  App := Base + '\sizeshelf.exe';
  View := Base + '\sizeshelf-view.exe';
  OldUninstaller := Base + '\sizeshelf-uninstall.exe';
  if InUse(View) then
    Exec(View, '--stop', Base, SW_HIDE, ewNoWait, ExitCode);
  if InUse(App) then
    Exec(App, '--stop-scheduler', Base, SW_HIDE, ewNoWait, ExitCode);
  for Attempt := 1 to 50 do begin
    if not InUse(View) and not InUse(App) and not InUse(OldUninstaller) then begin
      Result := True;
      Exit;
    end;
    Sleep(100);
  end;
  Result := False;
end;

function HasExplicitTasks: Boolean;
var
  Index: Integer;
  Arg: String;
begin
  Result := True;
  for Index := 1 to ParamCount do begin
    Arg := Uppercase(ParamStr(Index));
    if (Pos('/TASKS=', Arg) = 1) or (Pos('/MERGETASKS=', Arg) = 1) then
      Exit;
  end;
  Result := False;
end;

procedure InitializeWizard;
var
  Tasks: String;
begin
  if HasExplicitTasks or not FileExists(InstallPath + '\sizeshelf.exe') then
    Exit;
  Tasks := '';
  if RegValueExists(HKCU, RunKey, 'SizeShelf.View') then
    Tasks := 'explorerstartup';
  if RegValueExists(HKCU, RunKey, 'SizeShelf.Scheduler') then begin
    if Tasks <> '' then
      Tasks := Tasks + ',';
    Tasks := Tasks + 'scheduledstartup';
  end;
  WizardSelectTasks(Tasks);
end;

function OwnLegacyArp(const Base: String): Boolean;
var
  Value: String;
begin
  Result := RegQueryStringValue(HKCU, LegacyUninstallKey, 'UninstallString', Value) and
    (CompareText(Value, '"' + Base + '\sizeshelf-uninstall.exe"') = 0);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Base: String;
begin
  Result := '';
  Base := InstallPath;
  if (CompareText(RemoveBackslashUnlessRoot(ExpandConstant('{app}')), Base) <> 0) or
    not ValidInstallPaths(Base) then begin
    Result := FmtMessage(CustomMessage('BadInstallPath'), [Base]);
    Exit;
  end;
  LegacyInstall := OwnLegacyArp(Base) or
    (FileExists(Base + '\Setup.ps1') and FileExists(Base + '\sizeshelf.exe'));
  if not StopApps(Base) then
    Result := CustomMessage('CloseSizeShelf');
end;

procedure RemoveRunIfOwned(const Name, Command: String);
var
  Value: String;
begin
  if RegQueryStringValue(HKCU, RunKey, Name, Value) and (CompareText(Value, Command) = 0) then
    RegDeleteValue(HKCU, RunKey, Name);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Base: String;
begin
  if CurStep <> ssPostInstall then
    Exit;
  Base := InstallPath;
  if not WizardIsTaskSelected('explorerstartup') then
    RemoveRunIfOwned('SizeShelf.View', '"' + Base + '\sizeshelf-view.exe"');
  if not WizardIsTaskSelected('scheduledstartup') then
    RemoveRunIfOwned('SizeShelf.Scheduler', '"' + Base + '\sizeshelf.exe" --scheduler');
  if LegacyInstall then begin
    if FileExists(Base + '\Setup.ps1') then
      DeleteFile(Base + '\Setup.ps1');
    if FileExists(Base + '\sizeshelf-uninstall.exe') then
      DeleteFile(Base + '\sizeshelf-uninstall.exe');
    if OwnLegacyArp(Base) then
      RegDeleteKeyIncludingSubkeys(HKCU, LegacyUninstallKey);
  end;
end;

function InitializeUninstall: Boolean;
var
  Base: String;
begin
  Base := ExpandConstant('{app}');
  Result := ValidInstallPaths(Base) and StopApps(Base);
  if not Result then
    SuppressibleMsgBox(CustomMessage('CloseSizeShelf'), mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Base: String;
begin
  if CurUninstallStep = usUninstall then begin
    Base := ExpandConstant('{app}');
    RemoveRunIfOwned('SizeShelf.View', '"' + Base + '\sizeshelf-view.exe"');
    RemoveRunIfOwned('SizeShelf.Scheduler', '"' + Base + '\sizeshelf.exe" --scheduler');
  end;
end;
