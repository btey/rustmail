; Compile with Inno Setup 6 after staging target/package/windows.
#ifndef AppVersion
  #error AppVersion must be supplied
#endif
#ifndef NativeVersion
  #error NativeVersion must be supplied
#endif

; The x64 installer is the default. Compile with /DArm64 for the Arm one.
#ifdef Arm64
  #define ArchName "arm64"
  #define InstallArchitecture "arm64"
#else
  #define ArchName "x64"
  #define InstallArchitecture "x64compatible"
#endif

[Setup]
AppId={{B3F4C53F-77C7-4639-9938-C01A21F4A0B9}
AppName=Rustmail
AppVersion={#AppVersion}
VersionInfoVersion={#NativeVersion}
AppPublisher=Rustmail
AppPublisherURL=https://rustmail.org
DefaultDirName={localappdata}\Programs\Rustmail
PrivilegesRequired=lowest
ArchitecturesAllowed={#InstallArchitecture}
ArchitecturesInstallIn64BitMode={#InstallArchitecture}
MinVersion=10.0
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\rustmail.exe
SetupIconFile=..\..\resources\app-icon\rustmail.ico
OutputDir=..\..\target
OutputBaseFilename=rustmail-windows-{#ArchName}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Files]
Source: "..\..\target\package\windows\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{userprograms}\Rustmail"; Filename: "{app}\rustmail.exe"

; Lets Rustmail appear under Windows "Default apps" for mailto: links. This
; only registers the program (per user); Windows asks the person to choose it,
; and an installer cannot set the default itself. The app reads the link from
; its command line ("%1") and hands it to a running copy.
[Registry]
Root: HKCU; Subkey: "Software\Classes\Rustmail.Url.mailto"; ValueType: string; ValueName: ""; ValueData: "URL:MailTo Protocol"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Rustmail.Url.mailto"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""
Root: HKCU; Subkey: "Software\Classes\Rustmail.Url.mailto\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\rustmail.exe,0"
Root: HKCU; Subkey: "Software\Classes\Rustmail.Url.mailto\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\rustmail.exe"" ""%1"""
Root: HKCU; Subkey: "Software\Rustmail\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Rustmail"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Rustmail\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Rustmail desktop email client"
Root: HKCU; Subkey: "Software\Rustmail\Capabilities\URLAssociations"; ValueType: string; ValueName: "mailto"; ValueData: "Rustmail.Url.mailto"
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "Rustmail"; ValueData: "Software\Rustmail\Capabilities"; Flags: uninsdeletevalue

[Run]
Filename: "{app}\rustmail.exe"; Description: "Open Rustmail"; Flags: nowait postinstall skipifsilent

[Code]
// The app registers its own per-user sign-in entry; remove it with the app so
// Windows does not keep a startup item that points at a deleted executable.
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Rustmail');
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run', 'Rustmail');
  end;
end;
