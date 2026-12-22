; SearchForm, installed for the current user (no administrator rights), so it can update itself silently. The
; optional fast indexing service is the one part that asks for administrator approval (once, on a first install).
; The AppId below is permanent: a different one would install a second copy instead of updating this one.
#define AppName "SearchForm"
#define ExeName "SearchForm.exe"
#ifndef AppVersion
#define AppVersion "0.0.0.0"
#endif
#ifndef SourceExe
#define SourceExe "..\target\release\SearchForm.exe"
#endif
#ifndef OutputDir
#define OutputDir "..\artifacts"
#endif

[Setup]
AppId={{FB063C07-03BA-49BC-8A42-8D13CF7BB36D}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=rockenrooster
AppPublisherURL=https://github.com/rockenrooster/SearchForm
AppSupportURL=https://github.com/rockenrooster/SearchForm/issues
AppUpdatesURL=https://github.com/rockenrooster/SearchForm/releases
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
OutputDir={#OutputDir}
OutputBaseFilename=SearchForm-Setup
SetupIconFile=..\assets\SearchForm.ico
UninstallDisplayIcon={app}\{#ExeName}
UninstallDisplayName={#AppName}
LicenseFile=..\LICENSE
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
CloseApplications=yes
CloseApplicationsFilter={#ExeName}
RestartApplications=no
VersionInfoVersion={#AppVersion}
VersionInfoCompany=rockenrooster
VersionInfoDescription={#AppName} Setup
VersionInfoProductName={#AppName}
VersionInfoProductVersion={#AppVersion}

[Tasks]
Name: "startup"; Description: "Start {#AppName} when I sign in to Windows"; GroupDescription: "Start-up:"
Name: "service"; Description: "Install the fast indexing service (reads drives' MFT; Windows asks for administrator approval)"; GroupDescription: "Indexing:"

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\THIRD-PARTY-NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#ExeName}"

[Registry]
; Start with Windows: as ticked when Setup is run by hand; never by a silent update, which would turn back on what
; the user turned off in SearchForm's settings (which edit this same value).
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#AppName}"; \
    ValueData: """{app}\{#ExeName}"" --autostart"; Tasks: startup; Check: TasksApply
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "{#AppName}"; \
    Flags: deletevalue; Tasks: not startup; Check: TasksApply

[Run]
; The service before the first start, so the first index is read from the MFT (seconds) rather than folder by folder.
Filename: "{app}\{#ExeName}"; Parameters: "--install-service"; Verb: "runas"; Flags: shellexec waituntilterminated skipifsilent; \
    Tasks: service; Check: TasksApply; StatusMsg: "Installing the fast indexing service..."
Filename: "{app}\{#ExeName}"; Description: "Start {#AppName} now"; Flags: nowait postinstall skipifsilent
; After a silent update: back in the tray, with a pop-up saying it was updated. A silent first install starts it
; quietly.
Filename: "{app}\{#ExeName}"; Parameters: "--updated"; Flags: nowait skipifnotsilent; Check: IsUpdate
Filename: "{app}\{#ExeName}"; Parameters: "--autostart"; Flags: nowait skipifnotsilent; Check: IsFirstInstall

[UninstallDelete]
Type: filesandordirs; Name: "{userappdata}\{#AppName}\Updates"
; The index is a cache of what is on the drives (hundreds of megabytes): it goes. Settings stay.
Type: filesandordirs; Name: "{localappdata}\{#AppName}"

[Code]
var
  WasInstalled: Boolean;

// Read before anything is installed: by the time [Run] runs, this install has registered itself too.
function InitializeSetup: Boolean;
begin
  WasInstalled := RegKeyExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{FB063C07-03BA-49BC-8A42-8D13CF7BB36D}_is1');
  Result := True;
end;

function IsFirstInstall: Boolean;
begin
  Result := not WasInstalled;
end;

function IsUpdate: Boolean;
begin
  Result := WasInstalled;
end;

// The ticks count on a first install, and when someone runs Setup again (and sees them); not in a silent update.
function TasksApply: Boolean;
begin
  Result := not WasInstalled or not WizardSilent;
end;

function ServiceInstalled: Boolean;
begin
  Result := RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\SearchFormService');
end;

// Before any file is replaced: a running SearchForm is asked to exit (--quit waits until it has). One that is exiting
// already, as it does when it installs an update (and saves its index first, which the versions before 0.1.0.2 did
// only after they had started Setup), is waited for: Setup would give up on the exe in use within seconds, and leave
// SearchForm closed.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code, Waited: Integer;
begin
  Result := '';
  if FileExists(ExpandConstant('{app}\{#ExeName}')) then
    Exec(ExpandConstant('{app}\{#ExeName}'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Waited := 0;
  while CheckForMutexes('Local\SearchForm.Instance') and (Waited < 180000) do
  begin
    Sleep(200);
    Waited := Waited + 200;
  end;
end;

// Settings (%APPDATA%\SearchForm) stay; only the start-up entry, which points at the removed exe, goes.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Code: Integer;
begin
  // Before the files go: the running copy (--quit waits until it has exited), then the service if there is one
  // (asks for administrator approval). Here and not in [UninstallRun], whose Check is asked when installing: the
  // service of a first install came after that, and stayed behind.
  if CurUninstallStep = usUninstall then
  begin
    Exec(ExpandConstant('{app}\{#ExeName}'), '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
    if ServiceInstalled then
      ShellExec('runas', ExpandConstant('{app}\{#ExeName}'), '--uninstall-service', '', SW_HIDE, ewWaitUntilTerminated, Code);
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', '{#AppName}');
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run', '{#AppName}');
    // "Search here with SearchForm" in Explorer, if it was turned on in the options.
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\shell\{#AppName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\Background\shell\{#AppName}');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Drive\shell\{#AppName}');
  end;
end;
