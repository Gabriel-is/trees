; trees Windows installer (Inno Setup 6), ported from scrub's installer/scrub.iss.
; CI builds it (.github/workflows/ci.yml). By hand on Windows, after packaging into dist\trees:
;   ISCC.exe /DAppVersion=X.Y.Z /DPkgDir=..\dist\trees installer\trees.iss
;
; Per-user by default (no admin, %LOCALAPPDATA%\Programs\trees); the wizard
; offers all users too. Adds a Start menu entry, Win+R "trees", and Explorer's
; "Open in trees" on folders, drives and folder backgrounds. The updater
; (src/update.rs) runs this silently with /CURRENTUSER or /ALLUSERS.
;
; AppId must never change: it's how Windows recognizes upgrades/uninstall.

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
; The packaged folder: trees.exe, libmpv-2.dll, libmpv-LICENSE.LGPL.txt
; (what CI's Package step and scripts/package-windows.sh put together).
#ifndef PkgDir
  #define PkgDir "..\dist\trees"
#endif

[Setup]
AppId={{7C3E2B9A-51D4-4E0B-9A8F-5B1F2C6D8E41}
AppName=trees
AppVersion={#AppVersion}
AppVerName=trees {#AppVersion}
AppPublisher=trees
AppPublisherURL=https://github.com/Gabriel-is/trees
DefaultDirName={autopf}\trees
DefaultGroupName=trees
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=trees-{#AppVersion}-windows-x64-setup
SetupIconFile=..\assets\trees.ico
UninstallDisplayIcon={app}\trees.exe
UninstallDisplayName=trees
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
CloseApplications=yes
ChangesAssociations=yes

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "explorermenu"; Description: "Add ""Open in trees"" to folders and drives in Explorer's right-click menu"; GroupDescription: "Explorer:"

[Files]
Source: "{#PkgDir}\trees.exe"; DestDir: "{app}"; Flags: ignoreversion
; mpv's official LGPL build (scripts\fetch-libmpv.ps1), its own DLL so it can be swapped.
Source: "{#PkgDir}\libmpv-2.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PkgDir}\libmpv-LICENSE.LGPL.txt"; DestDir: "{app}"; Flags: ignoreversion

; Leftovers of the sift install this replaces (same AppId, so this is an upgrade).
[InstallDelete]
Type: files; Name: "{app}\sift.exe"
Type: files; Name: "{autoprograms}\sift.lnk"
Type: files; Name: "{autodesktop}\sift.lnk"

[Icons]
Name: "{autoprograms}\trees"; Filename: "{app}\trees.exe"; Comment: "trees file explorer"
Name: "{autodesktop}\trees"; Filename: "{app}\trees.exe"; Comment: "trees file explorer"; Tasks: desktopicon

[Registry]
; Win+R -> "trees"
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\trees.exe"; ValueType: string; ValueName: ""; ValueData: "{app}\trees.exe"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\trees.exe"; ValueType: string; ValueName: "Path"; ValueData: "{app}"

; Explorer: "Open in trees" on a folder, a drive, and the empty space inside a folder.
Root: HKA; Subkey: "Software\Classes\Directory\shell\trees"; ValueType: string; ValueName: ""; ValueData: "Open in trees"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Directory\shell\trees"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\trees.exe,0"; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Directory\shell\trees\command"; ValueType: string; ValueName: ""; ValueData: """{app}\trees.exe"" ""%V"""; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Drive\shell\trees"; ValueType: string; ValueName: ""; ValueData: "Open in trees"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Drive\shell\trees"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\trees.exe,0"; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Drive\shell\trees\command"; ValueType: string; ValueName: ""; ValueData: """{app}\trees.exe"" ""%V"""; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\trees"; ValueType: string; ValueName: ""; ValueData: "Open in trees"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\trees"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\trees.exe,0"; Tasks: explorermenu
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\trees\command"; ValueType: string; ValueName: ""; ValueData: """{app}\trees.exe"" ""%V"""; Tasks: explorermenu

; Old sift registrations. HKA is only one hive (HKCU for a per-user install,
; HKLM for all users), and sift may have been installed the other way, so
; "Open in sift" stayed in Explorer's menu (hunt A B3). Clear both; HKLM
; only when this install can write it. trees.exe also removes the per-user
; ones that still point at sift.exe (shell::remove_stale_sift_verbs).
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\sift.exe"; Flags: deletekey dontcreatekey
Root: HKA; Subkey: "Software\Classes\Directory\shell\sift"; Flags: deletekey dontcreatekey
Root: HKA; Subkey: "Software\Classes\Drive\shell\sift"; Flags: deletekey dontcreatekey
Root: HKA; Subkey: "Software\Classes\Directory\Background\shell\sift"; Flags: deletekey dontcreatekey
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\sift.exe"; Flags: deletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\sift"; Flags: deletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\Drive\shell\sift"; Flags: deletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\sift"; Flags: deletekey dontcreatekey
Root: HKLM; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\sift.exe"; Flags: deletekey dontcreatekey; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\Directory\shell\sift"; Flags: deletekey dontcreatekey; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\Drive\shell\sift"; Flags: deletekey dontcreatekey; Check: IsAdminInstallMode
Root: HKLM; Subkey: "Software\Classes\Directory\Background\shell\sift"; Flags: deletekey dontcreatekey; Check: IsAdminInstallMode

[Run]
Filename: "{app}\trees.exe"; Description: "{cm:LaunchProgram,trees}"; Flags: nowait postinstall skipifsilent
