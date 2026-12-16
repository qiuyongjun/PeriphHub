# 0.3.0-beta.6 版本基线

冻结日期：2026-12-12。状态：预览基线；在 beta.5 基础上修复雷柏控制端点短应答
回归，并完成发布冒烟与轮询节奏调整。本轮已做真机只读复验，未执行真机写入。

## 固定范围

- 保留 beta.5 的全部功能、设备范围与注册项。
- 雷柏控制端点短应答：4 字节读接受 8 字节完整应答；24 字节读仍要求 32 字节。
- 发布前只读冒烟脚本 `scripts/smoke.ps1`。
- 配置页失焦/最小化降为摘要的 20s 全量读；重新聚焦立即发一次只读 Refresh。
- 电量心跳稳定后退避到 60s；设备明确不报电量时退到 5 分钟。

## 纳入的修复与调整

- beta.5 冻结提交把短于 32 字节的应答一律丢弃，导致 VT1 Pro 有线 `inspect`
  全部超时。完整性判定下沉到 `Rapoo::xfer`，按请求类型检查 4+len/4/2/3 字节；
  诊断轨迹新增 `short-ok`。真机 `inspect` 复验通过，beta.5 包同一命令失败。
- 轮询节奏见上；Refresh 不再重建编辑器。完整变更见
  [CHANGELOG](../CHANGELOG.md)。

## 验证与限制

- `cargo test --lib`：292 通过、0 失败、1 项真机枚举忽略；clippy 与 fmt 通过。
- 真机 VT1 Pro 有线：`inspect` 读取全部字段 ok（电量 unknown 属有线既有结论）。
- `scripts/smoke.ps1` 对修复后产物 PASS，对 beta.5 旧产物 FAIL。
- 未验证：真机写入、轮询耗电与聚焦刷新时延、休眠恢复、写入中重扫、立即退出、
  同型号换配。浮窗当前显示设备、连接和电量，不展示实时 DPI 或回报率。

## 构建与打包

在 Windows MSVC 环境重新生成可运行包：

```powershell
cargo build --release --locked
pwsh scripts/package.ps1 -SkipBuild
pwsh scripts/smoke.ps1 -RequiredFields dpi,polling_hz
```

产物和校验和写入 `dist/`；具体提交、哈希与冒烟结果见
[verification.md](verification.md) 的 2026-12-12 段。

本次已验证：release 两份程序嵌入版本为 `0.3.0-beta.6`；便携包冒烟 PASS。
zip SHA256 `6bd5f8c3...1c3d8b2`，setup `d85b8a69...f87ce4d32b`。
尚未推送 tag 或创建 GitHub Release。source 归档已从 `6690086` 重新导出，
SHA256 `4b0a318a...d2639291b`；在更晚的提交上打 tag 时需按 tag 再导出。
`dist` 里的 beta.7 产物属于并行工作，本次未改动。

## 回退与下一批

本地 Git tag `v0.3.0-beta.6` 指向冻结提交（待打）；beta.5 保留为历史，
可通过 `git show v0.3.0-beta.5` 查看。下一批优先电源/会话事件、
启动失败提示与日志开销，再继续 GPW 适配；GPW 计划见
[gpw-adaptation.md](gpw-adaptation.md)。

---

# 0.3.0-beta.5 版本基线（历史）

冻结日期：2026-12-12。状态：冻结预览基线，已完成 Release 构建与演示启动检查；
本轮可靠性修复未执行真机验证。

## 固定范围

- 雷柏 VT1 Pro 与罗技 G304 的现有设置、读取和保存功能。
- 已登记键盘的身份与连接状态展示。
- 桌面浮窗、托盘、主题、自启动与系统指针设置。
- GUI 设备清单导出、只读诊断工具和协议回放。

本轮收尾以保留现有功能、修复已发现的读写边界并固定可回退源码为目标。
新设备、新协议和额外功能放在后续独立批次，继续服务“让更多人用起来”的目标。

## 纳入的修复

控制端点按实际返回长度处理短应答；失败写入的暂存残留在后续提交前被覆盖，
清理再次失败时继续保留跟踪；重扫接管同时检查设备 ID 与 HID 路径；
诊断轨迹隐藏 Unit UUID。完整变更见 [CHANGELOG](../CHANGELOG.md)。

## 验证与限制

自动检查与真机结果分别记录在 [verification.md](verification.md)。
本轮格式检查、全目标 Clippy 与自动测试通过：285 项通过，1 项真机枚举忽略。
雷柏暂存清理依赖现有协议和假设备模型，仍需真实设备反馈确认。
休眠恢复、写入中重扫、立即退出和同型号换配尚未完成本轮真机验证。
浮窗 DPI 保留最近一次配置读取值，硬件按键切档后可能暂不更新。

源码冻结阶段曾按耗时规则跳过 Release 构建。取得构建授权后，已完成 beta.5
构建、两份程序嵌入版本检查、诊断工具启动及演示模式窗口检查。
便携包和安装包由下列命令生成；产物验证记录见 [verification.md](verification.md)。
原有 beta.4 产物保留为历史版本，源码归档与可运行包分开提供。

在 Windows MSVC 环境重新生成可运行包：

```powershell
cargo build --release --locked
pwsh scripts/package.ps1 -SkipBuild
```

## 回退与下一批

本地 Git tag `v0.3.0-beta.5` 指向冻结提交，可通过 `git show v0.3.0-beta.5`
查看基线；源码 zip 由该 tag 导出。后续修改应基于这份基线独立提交。

下一批优先参考成熟开源实现适配 GPW 有线模式，范围见
[gpw-adaptation.md](gpw-adaptation.md)。逐项记录来源、自动验证和“本项目未实测”
状态；不要求维护者买齐设备或亲自测试每个型号。
