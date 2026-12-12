# PeriphHub

一个 Windows 小工具：不装厂商驱动，直接调鼠标的 DPI、回报率、电量等设置。

[![Release](https://img.shields.io/github/v/release/qiuyongjun/PeriphHub?display_name=tag&sort=semver)](https://github.com/qiuyongjun/PeriphHub/releases)
[![License](https://img.shields.io/github/license/qiuyongjun/PeriphHub)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D6)

> **v0.3.0-beta.7 预览**：在 GPW 有线适配基础上，增加 `046D:C539` 通用 Lightspeed 接收器路径。扫描配对槽位 `1..6`，确认 GPW 无线身份与设备编号后，才开放运行态 DPI 和设备支持的 125–1000 Hz 回报率；其他鼠标只读。
> GPW **本项目未实测**，不承诺断电保存，不提供板载档位、配对或固件功能；来源与范围见 [GPW 适配说明](docs/gpw-adaptation.md)。beta.5 冻结基线与 beta.6 有线版本保留，见 [版本基线](docs/version-baseline.md) 和 [验证记录](docs/verification.md)。
> 变更明细见 [CHANGELOG.md](CHANGELOG.md)。

<p align="center">
  <img src="docs/images/main.png" alt="设备工作台">
</p>

## 三步开始

1. 到 [Releases](https://github.com/qiuyongjun/PeriphHub/releases) 下载 `PeriphHub-v*-win-x64.zip`
2. 解压，双击 `PeriphHub.exe`
3. 插上设备，在列表里点开就能调

免安装、不需要管理员权限，删掉 exe 就算卸载完了。

> 程序没做代码签名，首次运行 Windows 可能提示“未知发布者”。
> 点“更多信息”→“仍要运行”即可。Release 里的 `SHA256SUMS.txt` 可用来校验下载文件。

## 能做什么

- **改完就生效**：没有“保存 / 应用”按钮，拖动滑块就是在写设备；连续微调会自动合并，少写硬件存储。
- **鼠标参数**：DPI 各档位、回报率、静默高度、移动同步、防抖、休眠、直线 / 波纹修正、电量。
- **桌面浮窗**：一张小卡片贴在桌面角落，随时看到连接方式、DPI、回报率和电量。
- **系统指针**：指针速度、滚轮行数、整屏滚动。
- **托盘与自启动**：托盘菜单切换主界面 / 浮窗、主题、开机自启动、重新扫描；浮窗模式下只剩托盘图标。
- **深色 / 浅色主题**：主界面和浮窗共用一套配色。
- **只读诊断**：`PeriphHubDiagnose` 一条命令枚举设备并生成脱敏 JSON 报告；`list` 不发送任何厂商命令，`inspect` 只做白名单读取，未登记罗技设备命中 HID++ 回退时也只读。

## 界面

| 桌面浮窗 | 设备配置 |
| --- | --- |
| <img src="docs/images/mini.png" width="330" alt="桌面浮窗"> | <img src="docs/images/config.png" width="330" alt="设备配置"> |
| 不打开主界面也能看到每台设备的状态 | 直接读写硬件参数，改完即生效 |

设置面板集中管理主题、开机自启动、浮窗形态和设备重新扫描：

<p align="center">
  <img src="docs/images/settings.png" width="620" alt="设置面板">
</p>

## 支持哪些设备

| 设备 | VID:PID | 能做什么 |
| --- | --- | --- |
| 雷柏 VT1 Pro（接收器 / 有线） | `24AE:1214` / `24AE:4414` | 完整读写：DPI 档位、回报率、静默高度、移动同步、防抖、休眠、直线 / 波纹修正、电量 |
| 罗技 G304（Lightspeed 接收器） | `046D:C53F` | 5 档 DPI、回报率、电量、设备名 |
| 罗技 G Pro Wireless（有线） | `046D:C088` | 上游适配，本项目未实测：运行态 DPI；回报率与电量按设备声明开放，不承诺断电保存 |
| 狼蛛 F87（含 2.4G 接收器） | `3554:FA09` | 只读：显示设备与连接方式 |
| RK98（含 2.4G 接收器） | `25A7:FA70` | 只读：显示设备 |
| 通用有线键盘（F87 / RK98 插线后） | `258A:010C` | 只读：显示设备 |
| 通用 Lightspeed 接收器上的 GPW | `046D:C539`（接收器） | 上游适配，本项目未实测：匹配无线逻辑 ID `4079`、非零且一致的 Unit UUID，设备声明 USB ID 时还需为 `C088`；才开放运行态 DPI、设备支持的 125/250/500/1000 Hz，其他配对设备只读 |

表里没有的鼠标键盘也会列出来，标成“未适配”，只显示身份和连接状态，不会乱写参数。内置触摸板、虚拟 HID 等系统设备会被自动过滤。

未登记的**罗技鼠标/接收器**是例外：只要能应答 HID++，就自动读出电量和当前
DPI，标为“未验证”。这类设备只读，任何设置都不会写进硬件。

目前只有鼠标能配置；键盘只识别和显示状态，不提供灯效、按键设置。各型号为什么只读见 [docs](docs/) 里对应的笔记；验证状态、逐功能支持与候选型号见 [设备支持矩阵](docs/devices.md)。

## 常见问题

**手边没有设备，想先看看界面？**
设置环境变量 `PERIPHHUB_DEMO=1` 后启动，会用演示数据。本文截图就是演示模式。

**配置和日志在哪？**

- 配置：`%APPDATA%\PeriphHub\config.json`
- 日志：`%LOCALAPPDATA%\PeriphHub\log\periphhub.log`
- 诊断报告：设置 → 设备检测 → “导出诊断报告”，写到 `%LOCALAPPDATA%\PeriphHub\log\diagnostic-*.json`

**设备不识别或功能不对，怎么反馈？**

先导出上面的只读诊断报告，附到 issue；也可以命令行生成：

```powershell
PeriphHubDiagnose list --json --output devices.json
PeriphHubDiagnose inspect --device 1 --json --output report.json
```

`inspect` 需要先退出主程序，避免两个进程同时访问设备。报告默认不含 HID 路径、序列号与按键输入；
里面还带这次只读查询的**原始报文**（最多 256 帧，含时延，异常应答标注处理结果），
维护者可以据此直接复现，不用拿到同一台设备。设备申请与测试记录用对应的 issue 模板，流程见 [CONTRIBUTING.md](CONTRIBUTING.md)。

接收器报告中，同一设备编号使用稳定占位，不同编号使用不同占位；转为测试报文时要保留这种对应关系。

**怎么卸载？**
在设置里关掉“开机自启动”，退出程序，删掉 `PeriphHub.exe`。想彻底清理，再删上面的两个目录。

**提示缺少 `VCRUNTIME140.dll`？**
很老的系统缺 VC++ 运行库，装一次即可。

**系统要求**：Windows 10 / 11（x64），显卡驱动支持 OpenGL 3.x。

启动行为、浮窗交互、托盘菜单等细节见 [docs/RUN.md](docs/RUN.md)。

## 自己编译

需要 Rust stable（MSVC 工具链），以及 Visual Studio 生成工具里的“使用 C++ 的桌面开发”：

```powershell
cargo run                    # 开发运行
cargo test                   # 只测纯逻辑，不碰硬件
cargo build --release        # 产物：PeriphHub.exe 与 PeriphHubDiagnose.exe
```

新增同协议的型号，只需要在 [devices.toml](src/driver/registry/devices.toml) 里加一条（VID/PID、协议、布局、取值范围、证据），不用写 Rust、也不用复制驱动。数据在加载时会做重复 ID、布局名、取值范围等校验，写错会直接报出是哪一条。

开源适配的开发批次、首批型号和验收标准见 [设备适配执行方案](docs/open-source-adaptation-plan.md)；贡献路径、真机验证要求和许可注意事项见 [CONTRIBUTING.md](CONTRIBUTING.md)，报文 fixture 规则见 [tests/fixtures/README.md](tests/fixtures/README.md)。

## 发布

版本号只在 `Cargo.toml` 维护。改完版本号提交，然后打 tag：

```powershell
git tag v0.3.0-beta.7
git push origin v0.3.0-beta.7
```

推送 `v*` tag 后，GitHub Actions 会跑测试、构建、生成带校验和的 zip 并创建 Release。
本地手动打包：`pwsh scripts/package.ps1`（产物在 `dist\`，加 `-SkipBuild` 可复用已有构建）。

> tag 必须和 `Cargo.toml` 的版本一致（`v0.3.0-beta.7` ↔ `version = "0.3.0-beta.7"`），否则工作流会失败。

## 许可证

[MIT](LICENSE)

PeriphHub 是非官方工具，与雷柏、罗技、狼蛛、RK 等厂商无关。改设备参数前请确认风险；
因使用本工具造成的设备异常或数据丢失，作者不承担责任。
