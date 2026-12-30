#ifndef MyAppVersion
  #define MyAppVersion "0.3.0"
#endif

#ifndef SourceExe
  #define SourceExe "target\x86_64-pc-windows-msvc\release\aurabar.exe"
#endif

#ifndef OutputDir
  #define OutputDir "..\release-assets"
#endif

[Setup]
AppId={{7B6E3D2F-5A14-4C9B-9E8A-4D2F1C8B3A05}
AppName=AuraBar
AppVersion={#MyAppVersion}
AppVerName=AuraBar {#MyAppVersion}
AppPublisher=AuraBar
AppPublisherURL=https://github.com/AlexVoin04/AuraBar
AppSupportURL=https://github.com/AlexVoin04/AuraBar/issues
AppUpdatesURL=https://github.com/AlexVoin04/AuraBar/releases
; UIAccess requires installation under a trusted system directory such as Program Files.
DefaultDirName={autopf}\AuraBar
UsePreviousAppDir=no
DisableDirPage=yes
DefaultGroupName=AuraBar
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
MinVersion=10.0.22000
SourceDir=..
; Resolved relative to SourceDir=.. (repository root).
SetupIconFile=assets\aurabar.ico
OutputDir={#OutputDir}
OutputBaseFilename=AuraBar-{#MyAppVersion}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\aurabar.exe
UninstallDisplayName=AuraBar
CloseApplications=no
RestartApplications=no

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
russian.AdditionalOptions=Дополнительные параметры:
russian.AutoStartTask=Запускать AuraBar при входе в Windows
russian.RestoreShortcutName=AuraBar — Восстановить панель Windows
russian.LaunchAfterInstall=Запустить AuraBar
russian.SigningStatus=Настройка локальной подписи UIAccess...
russian.SignFailedError=Не удалось подписать aurabar.exe для режима UIAccess (код выхода: %1). Убедитесь, что установка запущена от имени администратора и антивирус не блокирует файл.

english.AdditionalOptions=Additional options:
english.AutoStartTask=Launch AuraBar at Windows sign-in
english.RestoreShortcutName=AuraBar — Restore Windows Taskbar
english.LaunchAfterInstall=Launch AuraBar
english.SigningStatus=Configuring local UIAccess code signing...
english.SignFailedError=Failed to sign aurabar.exe for UIAccess mode (exit code: %1). Ensure Setup runs as Administrator and no antivirus blocks the file.

[Tasks]
Name: "autostart"; Description: "{cm:AutoStartTask}"; GroupDescription: "{cm:AdditionalOptions}"

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "aurabar.exe"; Flags: ignoreversion
Source: "scripts\uiaccess-cert-helper.ps1"; DestDir: "{app}"; DestName: "uiaccess-cert-helper.ps1"; Flags: ignoreversion
Source: "README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\AuraBar"; Filename: "{app}\aurabar.exe"; WorkingDir: "{app}"
Name: "{group}\{cm:RestoreShortcutName}"; Filename: "{app}\aurabar.exe"; Parameters: "--restore"; WorkingDir: "{app}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "AuraBar"; ValueData: """{app}\aurabar.exe"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
; Note: UIAccess signing runs in CurStepChanged(ssPostInstall) via Exec so a non-zero exit code fails Setup.
; Launch uses runasoriginaluser + shellexec so Windows grants ZBID_UIACCESS in the non-elevated user session.
Filename: "{app}\aurabar.exe"; Description: "{cm:LaunchAfterInstall}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent runasoriginaluser shellexec; Check: SigningSucceeded

[UninstallRun]
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\uiaccess-cert-helper.ps1"" -Mode UninstallCleanup -TargetExe ""{app}\aurabar.exe"""; RunOnceId: "AuraBarUninstallCleanup"; Flags: runhidden waituntilterminated

[Code]
var
  SigningOk: Boolean;

function SigningSucceeded: Boolean;
begin
  Result := SigningOk;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  HelperPath: String;
  TargetExe: String;
  PowerShellExe: String;
  Params: String;
  ResultCode: Integer;
begin
  Result := '';
  SigningOk := False;
  ExtractTemporaryFile('uiaccess-cert-helper.ps1');
  HelperPath := ExpandConstant('{tmp}\uiaccess-cert-helper.ps1');
  TargetExe := ExpandConstant('{app}\aurabar.exe');
  PowerShellExe := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
  Params := '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + HelperPath + '" -Mode PreInstall -TargetExe "' + TargetExe + '"';
  if Exec(PowerShellExe, Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Log('PreInstall helper exited with code ' + IntToStr(ResultCode))
  else
    Log('PreInstall helper failed to launch (error ' + IntToStr(ResultCode) + ')');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  HelperPath: String;
  TargetExe: String;
  PowerShellExe: String;
  Params: String;
  ResultCode: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    if not WizardSilent then
      WizardForm.StatusLabel.Caption := ExpandConstant('{cm:SigningStatus}');
    HelperPath := ExpandConstant('{app}\uiaccess-cert-helper.ps1');
    TargetExe := ExpandConstant('{app}\aurabar.exe');
    PowerShellExe := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
    Params := '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "' + HelperPath + '" -Mode Sign -TargetExe "' + TargetExe + '"';
    if Exec(PowerShellExe, Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) and (ResultCode = 0) then
    begin
      SigningOk := True;
      Log('UIAccess code signing succeeded.');
    end
    else
    begin
      SigningOk := False;
      Log('UIAccess code signing failed with exit code ' + IntToStr(ResultCode));
      RaiseException(FmtMessage(ExpandConstant('{cm:SignFailedError}'), [IntToStr(ResultCode)]));
    end;
  end;
end;
