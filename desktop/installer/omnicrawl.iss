; OmniCrawl 桌面版安装包脚本（Inno Setup 6 / 7）
;
; 不要直接手改版本号：打包走同目录的 build.ps1，它会把 cargo 产出的 exe、字体和
; LICENSE 整理到 .stage\，再用 /DAppVersion=<Cargo.toml 里的版本> 编译本脚本。
;
; 手动编译也可以，只要 .stage\ 已经备好：
;   "C:\Program Files\Inno Setup 7\ISCC.exe" /DAppVersion=0.5.1 omnicrawl.iss

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

#define AppName "OmniCrawl"
#define AppExe "omnicrawl-desktop.exe"
#define AppPublisher "OmniCrawl"

[Setup]
; AppId 决定升级是不是装到同一个位置，改了就等于换了个软件，别动。
AppId={{5F1C3D6A-9E24-4C77-9B0A-2F7E5C1D8B34}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
VersionInfoVersion={#AppVersion}
VersionInfoDescription={#AppName} 安装程序
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; 默认按当前用户装到 %LOCALAPPDATA%\Programs\OmniCrawl：不弹 UAC，也不碰别的账户。
; 需要装到 Program Files 的用户在启动器里选「为所有用户安装」即可。
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir=..\..\dist\installer
OutputBaseFilename={#AppName}-{#AppVersion}-setup
SetupIconFile=..\assets\omnicrawl.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; 程序是单实例的、关掉就回托盘，交给 Restart Manager 会卡住，自己 taskkill 更快。
CloseApplications=no

[Languages]
Name: "zh"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "en"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
; .stage 里是 exe + fonts\*.ttf + rg\（内置 rg.exe、摘要与许可）+ LICENSE：字体和 rg 都必须跟着走。
Source: ".stage\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{group}\卸载 {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[Code]
var
  RemoveUserData: Boolean;

// 升级/卸载前先把在跑的实例清掉：窗口的关闭按钮是「收回托盘」，不是退出进程。
procedure StopRunningApp();
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#AppExe}', '',
       SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

function InitializeSetup(): Boolean;
begin
  StopRunningApp();
  Result := True;
end;

function InitializeUninstall(): Boolean;
begin
  RemoveUserData := False;
  StopRunningApp();
  if not UninstallSilent then
    if MsgBox('是否同时删除本机的设置、会话记录和日志？' + #13#10 + #13#10 +
              '涉及：%LOCALAPPDATA%\OmniCrawl 与 %USERPROFILE%\.OmniCrawl' + #13#10 +
              '选「否」则保留，重装后还能接着用。',
              mbConfirmation, MB_YESNO) = IDYES then
      RemoveUserData := True;
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    // 开机自启是程序自己写进 HKCU\...\Run 的一条值，卸载时一并抹掉。
    RegDeleteValue(HKEY_CURRENT_USER,
      'Software\Microsoft\Windows\CurrentVersion\Run', 'OmniCrawl Desktop');
    if RemoveUserData then
    begin
      DelTree(ExpandConstant('{localappdata}\OmniCrawl'), True, True, True);
      DelTree(ExpandConstant('{userprofile}\.OmniCrawl'), True, True, True);
    end;
  end;
end;
