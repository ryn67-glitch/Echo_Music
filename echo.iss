[Setup]
AppName=Echo
AppVersion=0.7.0
AppPublisher=Echo
AppId=EchoMusicPlayer
DefaultDirName={localappdata}\Programs\Echo
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
OutputDir=dist
OutputBaseFilename=Echo-Setup
SetupIconFile=ui\echo.ico
UninstallDisplayIcon={app}\Echo.exe
DisableProgramGroupPage=yes
[Languages]
Name: russian; MessagesFile: compiler:Languages\Russian.isl
[Files]
Source: "Echo.exe"; DestDir: "{app}"; DestName: "Echo.exe"; Flags: ignoreversion
[InstallDelete]
Type: files; Name: "{userdesktop}\RR.lnk"
Type: files; Name: "{userprograms}\RR.lnk"
Type: files; Name: "{app}\RR.exe"
[Icons]
Name: "{userdesktop}\Echo"; Filename: "{app}\Echo.exe"
Name: "{userprograms}\Echo"; Filename: "{app}\Echo.exe"
[Run]
Filename: "{app}\Echo.exe"; Flags: nowait postinstall skipifsilent

