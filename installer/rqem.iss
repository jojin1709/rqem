#ifndef MyAppVersion
  #define MyAppVersion "0.13.0"
#endif

[Setup]
AppId={{8F9C3A42-6D17-4A2B-9E61-4E5B7D2A1901}
AppName=RQEM
AppVersion={#MyAppVersion}
AppVerName=RQEM {#MyAppVersion}
AppPublisher=Jojin John
AppPublisherURL=https://github.com/jojin1709/rqem
AppSupportURL=https://github.com/jojin1709/rqem/issues
AppUpdatesURL=https://github.com/jojin1709/rqem/releases
DefaultDirName={autopf}\RQEM
DefaultGroupName=RQEM
AllowNoIcons=yes
LicenseFile=..\LICENSE
InfoBeforeFile=installer_notice.txt
OutputDir=..\dist
OutputBaseFilename=RQEM-Setup
SetupIconFile=..\rqem-cli\assets\rqem.ico
UninstallDisplayIcon={app}\rqem.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "addtopath"; Description: "Add RQEM to PATH (run 'rqem' from PowerShell or Terminal)"; GroupDescription: "System Integration:"

[Files]
Source: "..\target\release\rqem.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\firmware\bios-256k.bin"; DestDir: "{app}\firmware"; Flags: ignoreversion
Source: "..\firmware\vgabios-stdvga.bin"; DestDir: "{app}\firmware"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\THIRD_PARTY_NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\PRIVACY.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\TERMS.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\RQEM"; Filename: "{app}\rqem.exe"
Name: "{group}\Uninstall RQEM"; Filename: "{uninstallexe}"
Name: "{autodesktop}\RQEM"; Filename: "{app}\rqem.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\rqem.exe"; Description: "{cm:LaunchProgram,RQEM}"; Flags: nowait postinstall skipifsilent

[Code]
function EnvRootKey: Integer;
begin
  if IsAdminInstallMode then
    Result := HKEY_LOCAL_MACHINE
  else
    Result := HKEY_CURRENT_USER;
end;

function EnvSubKey: String;
begin
  if IsAdminInstallMode then
    Result := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
  else
    Result := 'Environment';
end;

procedure AddToPath(Dir: String);
var
  Path: String;
begin
  if not RegQueryStringValue(EnvRootKey, EnvSubKey, 'Path', Path) then
    Path := '';
  if Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') > 0 then
    Exit;
  if (Path <> '') and (Path[Length(Path)] <> ';') then
    Path := Path + ';';
  Path := Path + Dir;
  RegWriteStringValue(EnvRootKey, EnvSubKey, 'Path', Path);
end;

procedure RemoveFromPath(Dir: String);
var
  Path, UpperPath, UpperDir: String;
  P: Integer;
begin
  if not RegQueryStringValue(EnvRootKey, EnvSubKey, 'Path', Path) then
    Exit;
  UpperPath := ';' + Uppercase(Path) + ';';
  UpperDir := ';' + Uppercase(Dir) + ';';
  P := Pos(UpperDir, UpperPath);
  if P = 0 then
    Exit;
  Delete(Path, P, Length(Dir) + 1);
  if (Length(Path) > 0) and (Path[1] = ';') then
    Delete(Path, 1, 1);
  if (Length(Path) > 0) and (Path[Length(Path)] = ';') then
    Delete(Path, Length(Path), 1);
  RegWriteStringValue(EnvRootKey, EnvSubKey, 'Path', Path);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
