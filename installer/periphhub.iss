; PeriphHub Windows 安装包脚本（Inno Setup 6.5+）
; 版本号由调用方传入：ISCC /DAppVersion=x.y.z（scripts\package.ps1 会自动传），
; 编译前请先执行 cargo build --release。
; 编译：ISCC.exe /DAppVersion=0.3.0-beta.1 /DAppVersionNumeric=0.3.0.0 installer\periphhub.iss
;      →  dist\PeriphHub-v<版本>-win-x64-setup.exe

#define MyAppName "PeriphHub"
#define MyAppExeName "PeriphHub.exe"

#ifndef AppVersion
  #error 请通过 ISCC /DAppVersion=x.y.z 编译，或直接使用 scripts\package.ps1
#endif
#define MyAppVersion AppVersion
; 预发布版本（0.3.0-beta.1）不能直接作为数字版本资源，打包脚本另传一份。
#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.0.0.0"
#endif

[Setup]
; AppId 为本次安装的稳定标识，卸载/升级都靠它匹配，不要改动
AppId={{6260BC9C-B0BC-4DED-8CBC-DBE6CD542762}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} v{#MyAppVersion}
VersionInfoVersion={#AppVersionNumeric}
AppPublisher=qiuyongjun
AppPublisherURL=https://github.com/qiuyongjun/PeriphHub
AppSupportURL=https://github.com/qiuyongjun/PeriphHub/issues
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=PeriphHub-v{#MyAppVersion}-win-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesInstallIn64BitMode=x64compatible
; 应用是 x64 构建：在不支持 x64 兼容模式的系统上直接拒绝安装。
ArchitecturesAllowed=x64compatible
UninstallDisplayIcon={app}\{#MyAppExeName}
; 应用持有同名单实例互斥锁（src\main.rs）：升级/卸载时安装器据此发现正在
; 运行的实例并提示关闭，避免 exe 被占用导致覆盖失败。
AppMutex=PeriphHub-SingleInstance
; 允许用户选择“仅为当前用户安装”（免管理员权限）
PrivilegesRequiredOverridesAllowed=dialog commandline

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; \
    GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\PeriphHubDiagnose.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\CONTRIBUTING.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\docs\RUN.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "..\docs\devices.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "..\docs\version-baseline.md"; DestDir: "{app}\docs"; Flags: ignoreversion
Source: "..\docs\verification.md"; DestDir: "{app}\docs"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\{cm:UninstallProgram,{#MyAppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; \
    Tasks: desktopicon

[Run]
; runasoriginaluser：管理员安装时不以提权身份启动应用，否则浮窗会继承
; 管理员权限，与普通资源管理器之间的拖拽/交互会受 UIPI 限制。
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; \
    Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
// 自启动值形如 "C:\...\PeriphHub.exe"（可能带参数）。只接受路径精确等于
// 本安装目录下主程序的值；用目录子串判断会误删 PeriphHubPortable 等便携版。
function RunValueTargetsApp(const RunValue: string): Boolean;
var
  exePath: string;
  quotedEnd: Integer;
begin
  exePath := Trim(RunValue);
  if (Length(exePath) > 1) and (exePath[1] = '"') then
  begin
    Delete(exePath, 1, 1);
    quotedEnd := Pos('"', exePath);
    if quotedEnd = 0 then
      quotedEnd := Length(exePath) + 1;
    exePath := Copy(exePath, 1, quotedEnd - 1);
  end
  else
  begin
    // 无引号时以第一个空格为界，避免把启动参数算进路径。
    quotedEnd := Pos(' ', exePath);
    if quotedEnd > 0 then
      exePath := Copy(exePath, 1, quotedEnd - 1);
  end;
  Result := CompareText(Trim(exePath), ExpandConstant('{app}\{#MyAppExeName}')) = 0;
end;

// 应用自己在 HKCU Run 里写自启动（src\autostart.rs），卸载器不接管它；
// 这里只在值确实指向本安装的程序时删掉，便携版在别处开启的自启动不受影响。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  RunValue: string;
begin
  if CurUninstallStep = usUninstall then
  begin
    if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run',
      'PeriphHub', RunValue) then
    begin
      if RunValueTargetsApp(RunValue) then
        RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run',
          'PeriphHub');
    end;
  end;
end;
