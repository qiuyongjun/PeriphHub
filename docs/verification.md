# 真机验证记录

按日期追加。自动测试不能代替这里的真机结论；没有执行的项目明确写“未验证”。
当前版本的汇总状态以 [版本基线](version-baseline.md) 为准；本文件只保留按日期追加的原始记录。

## 2026-12-03：P0 读写回归

环境：Windows 10.0.19045，PeriphHub 0.2.6 工作树（P1–P4 + P2 复核修复；随后仅改版本号发布为 `0.3.0-beta.1`）。
命令均在退出 PeriphHub 后执行。

### Logitech G304（Lightspeed 接收器 `046D:C53F`）

起始基线（`PeriphHubDiagnose inspect --device 1`）：

- 设备名 `G304 Lightspeed Wireless Gaming Mouse`
- DPI 档位 `[400, 800, 1600, 3200]`，当前第 3 档 1600
- 回报率 500 Hz，电量 30%

`cargo run --example hidpp_selftest`：

- 当前档 1600 → 1700，回读一致；还原 1600，回读一致
- 切到第 4 档 3200，当前 DPI 回读一致；切回第 3 档 1600，回读一致
- 回报率 500 → 1000 Hz，回读一致
- 整批还原并 `flush` 后再次读取，DPI 档位、活动档、回报率与基线一致

结论：读、写、提交、回读、还原通过。G304 注册项全字段可写，新的 HID++ 权限门
没有误拒正常写入。

### Rapoo VT1 Pro（有线 `24AE:4414`）

本机 USB 通道不支持 overlapped 读取，默认驱动路径连续超时。旧版需要
`PERIPHHUB_RAPOO_LEGACY_READ=1` 才能走控制端点；当前版本会在连续超时后自动探测并
切换。只读诊断 CLI 按设计拒绝回退，因此该设备在本机的 `inspect` 返回 unknown；
`list` 的元数据枚举正常。

`cargo run --example rapoo_selftest`（控制端点读取）：

- 基线：回报率 1000 Hz、LOD raw 2、移动同步关、7 档、当前第 4 档 1600、
  DPI X/Y `[400, 800, 1200, 1600, 3200, 6400, 26000]`、防抖 8/8 ms、
  休眠 10 分钟、直线/波纹修正关
- 电量读取失败（应答不像电量帧），未计入写自检；有线模式下该项不作为失败判定
- 9 个字段“原值写回 + 0xA3 提交 + 回读”全部 ok
- DPI 1600 → 1700 回读 ok → 还原 1600 回读 ok，用时 683 ms

同一开关下再用驱动层（`driver::open` + `apply`）复核一遍：

- DPI 1600 → 1700 回读一致，还原 1600 回读一致
- 回报率 1000 → 500 Hz 回读一致，还原 1000 Hz
- `flush` 后重新读取，DPI 档位、活动档、回报率与基线一致

不设环境变量，再复核自动回退：

- 首次 `snapshot` 约 646–652 ms 返回，DPI、活动档、回报率与基线一致
- DPI 1600 → 1700 回读一致，还原 1600 回读一致

结论：协议自检、驱动层读写与自动回退均通过；设备已还原到基线。

### 未完成项

- 旧 worker 接管、退出忙碌状态：仍只有自动测试覆盖，GUI 手动场景未执行。
- 枚举失败保留设备列表：日志有 2026-12-03 19:46、19:59、20:02 三次“枚举失败，
  保留现有设备列表”记录并随后恢复；未做受控复现。
- VT1 Pro 的只读 CLI 协议查询：受上述 USB 限制，本机未通过（设计上拒绝无超时回退）。

## 2026-12-05：schema v3、轨迹与写入闸门

环境同前：Windows 10.0.19045，VT1 Pro 有线 `24AE:4414` 与 BY Tech 通用键盘
`258A:010C`。

`PeriphHubDiagnose list --json`：

- 报告 `schema_version` 为 3；VT1 `writable: true`（`persist_verified`），
  通用键盘 `writable: false`（`identified`），与注册表一致。

`PeriphHubDiagnose inspect --device 1 --json`（VT1）：

- 本机 USB 通道仍不支持 overlapped 读取，strict 模式按设计超时；
  `snapshot` / `battery` 均为 `unknown`，没有发生写入。
- `trace` 段记录 4 条请求、`dropped: 0`：读命令超时重发各留一条请求
  （0/494 ms 与 1016/1526 ms），确认重试不会被合并成一次慢应答。

`PeriphHubDiagnose inspect --device 2 --json`（通用键盘）：

- `writable: false`、无 `fallback`、无 `trace`，读取项为
  `vendor_query=skipped`：没有驱动的只读设备不发送厂商命令。

未执行：未登记罗技 HID++ 回退（本机没有对应设备）。仍需在真实设备上确认
电量/当前 DPI 可读、配置页没有写入控件，以及 `trace` 能覆盖一次完整会话。
写入安全修复（后台补写身份复核、切档后扇区失败转未确认）目前只有自动测试
覆盖；休眠恢复、重扫接管、修改后立即退出再启动回读仍待手动验收。

### 手动验收步骤（需真机，执行后把结果补到本节）

1. **休眠恢复**：让鼠标休眠至少 30 秒后唤醒，首页和配置页应在 30 秒内恢复
   当前 DPI 与电量；恢复期间不得出现写入帧。
2. **重扫接管**：在写入进行中拔插设备或点“重新扫描”，旧采集线程结束后才
   允许新线程打开同一设备；日志不应出现两个句柄同时写。
3. **修改后立即退出再启动**：修改 DPI 或回报率后立即退出，重新启动读回新值；
   若上次写入未确认，界面应显示“未确认”，不能显示成功。
4. **同型号换配**：接收器上配一只 G304，改一档 DPI 并留下未落盘档位，然后
   换配**另一只同型号** G304（不拔接收器）。日志应出现“实例编号变化”，本会话
   停止读写；界面上“恢复初始值”对第二只鼠标应重新采集基线，而不是沿用第一只。
   若日志显示“读取设备实例编号失败，身份复核退回设备名”，说明该固件没给
   Unit UUID，此项只能挡住换型号，需要在记录里注明。
5. **跨缩放屏恢复位置**：主窗口在 100% 屏保存，把浮窗拖到 150% 屏（或反之）
   后退出重启，窗口应回到原来的屏幕位置，不应整体偏移。
6. **短帧时序**：真机上若出现“应答过短”失败，用诊断报告的 `trace` 段确认是否
   先收到过 4 字节残片；完整应答应当仍被采用，而不是报超时。

## 2026-12-09：可靠性边界（仅自动测试）

本轮改动没有真机执行，以下结论**全部来自自动测试**，按项目约定不计入真机验收。

- 短帧不再提前结束查询：应答必须达到本次请求所需的最小长度，头部匹配的残片
  继续等待；只见到残片时明确报“应答过短”，与“设备没反应”区分。
- 设备身份改为优先比对 `0x0003` function 0 的 Unit UUID，同型号换配可识别；
  读不到 UUID 时退回设备名复核（挡不住同型号换配，已在日志里注明）。
- 打开会话在名称/布局前后各核对一次实例编号：中途换配会让会话失败并作废旧布局，
  不再出现“旧布局 + 新编号”的组合。
- 升级前的 `id|model` 基线会迁移到带实例编号的新键，不会把已改过的档位重新记成
  初始值。
- 窗口位置改存物理像素，跨不同缩放屏幕恢复不再偏移；旧配置按当前缩放做一次性
  迁移。
- 协议层与回放共用可注入时钟：总预算耗尽、陈旧帧之后的迟到应答不再被误判为
  “预算内到达”。
- 待补真机抓包：`0x0003` function 0 的 Unit UUID 应答目前是构造值，
  `read_session.json` 里 3 条身份交换（getFeature + 两次 getInfo）也标为
  `synthetic`。

## 2026-12-05：0.3.0-beta.2 包启动与诊断检查

环境：Windows 10.0.19045，产物
`dist\PeriphHub-v0.3.0-beta.2-win-x64.zip` 与对应安装包。

- `PeriphHub.exe` 文件/产品版本为 `0.3.0-beta.2`；
  `PeriphHubDiagnose list --json` 输出 `schema_version=3`、
  `app_version=0.3.0-beta.2`。
- 本次仅完成包启动与诊断输出检查。休眠恢复、重扫接管、修改后立即退出三步
  真机验收**未执行**，待 `0.3.0-beta.3` 包补充；补齐前本版不视为完成真机验收。
- 未覆盖：未登记罗技 HID++ 回退（本机没有对应设备）。

## 2026-12-06：0.3.0-beta.3 修复后真机回归（部分）

环境：Windows 10.0.19045，VT1 Pro 有线 `24AE:4414`；产物为本轮修复后的
本地 release 构建（`target\release\PeriphHub.exe`，0.3.0-beta.3，2026-12-06）。

- **自动控制端点回退：通过。** 插线后设备正常识别，配置读取与修改成功。
  日志记录一次“连续读取超时；已尝试控制端点探测”后切换到
  “设备只认控制端点读取，已切换到带超时的回退通道”。
- **读写与持久化：通过。** 修改参数后回读一致；退出重启后读回新值。
- 有线模式电量仍报 `flag=0x02 / 0x7f`，按 2026-12-03 的既有结论不作为失败。
- **未执行**：修改后立即退出（人工无法在确认前退出；退出排空由
  `worker_flushes_deferred_writes_before_exit` 等自动测试覆盖）、
  休眠恢复（设备休眠时间为 10 分钟，30 秒未触发）、写入中重扫/拔插、
  `rapoo_selftest` 退出码、诊断 CLI 退出码、未登记罗技 HID++ 回退
  （本机无对应设备）。

结论：自动回退与基本读写/持久化已通过；上述未执行项不计入完成。正式 beta
验收前仍需补测休眠、重扫、退出与 CLI 检查。

## 2026-12-12：只读诊断在控制端点设备上恢复读数

环境：Windows 10.0.19045，VT1 Pro 有线 `24AE:4414`，`cargo run --bin
PeriphHubDiagnose -- inspect --device 1`。

- **修复前**：`snapshot` 与 `battery` 均为 `unknown / 设备无响应（超时）`。
  原因不是设备不在，而是只读诊断会话（strict）同时关掉了**读取**的控制端点
  回退，而本机这个集合只认控制端点。
- **修复后**：同一命令读到 7 档 DPI（400/800/1200/1600/3200/6400/26000）、
  回报率 500 Hz、LOD 2、按下/抬起防抖 8/8、休眠 10 分钟；
  `motion_sync`/`line_corr`/`wave_corr` 均为 false，与 2026-12-06 记录一致。
- `battery` 仍为 `unknown`（`设备未返回有效电量`）：有线模式下设备不回有效
  电量字节，与 2026-12-06 的既有结论一致，不计入失败。
- 判定：读取路径的控制端点回退是带预算的（`IOCTL_HID_GET_INPUT_REPORT` 挂在
  与中断读取同一根截止时间上），回退它不会绕过超时；strict 现在只拦
  同步发送回退（`HidD_SetOutputReport` 无超时）。这是本次唯一的行为变更，
  写入路径与能力位未改动。

## 2026-12-12：可靠性边界补齐（代码侧，**未执行真机验证**）

环境：未接设备；`cargo test --lib` 284 项通过、1 项真机枚举测试
（`enumerates_the_captured_hardware`）忽略，`cargo clippy --all-targets` 干净。

- **短应答不再补零。** 控制端点读取改为按 `DeviceIoControl` /
  `GetOverlappedResult` 返回的实际字节数截取；此前用预分配的全长缓冲区裁剪，
  短帧被补零成 32 字节"合法帧"。回归用例：
  `short_control_reply_is_rejected_instead_of_zero_padded`、
  `oversized_control_reply_without_report_id_is_dropped`。
- **未确认写入的暂存残留。** 雷柏协议没有撤销命令，失败批次的字节会留在
  设备暂存区里，等下一次 `0xA3` 一起落盘。驱动现在记住这些块，下一批写入前
  先读实际值覆盖它们再提交；回归用例
  `a_leftover_staged_write_is_cleared_before_the_next_commit`、
  `a_rejected_write_does_not_leak_into_the_next_batch`。
  **这条依赖"暂存区会一直保留到提交"的假设**（测试模型
  `staged_writes_need_a_commit_to_take_effect` 与之一致），真机待确认：
  ① 提交被吞后拔插一次设备是否清空暂存区；② 失败后立刻做一次无关修改，
  设备里是否只保留后者。
- **旧采集线程按 HID 路径阻挡。** container id 缺失时同一接口的 id 会回退成
  父节点 id，回收队列现在同时记 id 与路径，`reap_retired` 也按两者接续；
  回归用例 `identity_fallback_still_waits_for_the_old_worker`。
- **诊断轨迹脱敏。** `0x0003` 读到的 Unit UUID 在帧里替换为 `XX XX XX XX`，
  登记前后记录的帧一并处理，回放内占位保持一致。
- 未覆盖：上述四项都只有离线证据；休眠、写入中重扫、修改后立即退出与
  同型号换配仍需按 2026-12-06 的清单补测。

## 2026-12-12：0.3.0-beta.5 源码基线冻结

范围：纳入当前可靠性修复，保留现有功能、设备注册项和能力位；未接入新设备。
环境：Windows，Rust 1.96.0（MSVC），使用已有依赖缓存离线验证。

- `cargo fmt --all --check`：通过。
- `cargo test --locked --offline --quiet`：285 项通过、0 失败、1 项真机枚举测试
  `hid::dump::dump_devices` 忽略；测试执行耗时 6.23 秒。
- `cargo clippy --all-targets --locked --offline --quiet -- -D warnings`：通过。
- `scripts/package.ps1` 静态语法检查与 `git diff --check`：通过。
- 新增 `cleanup_failure_keeps_leftovers_for_the_next_batch`：第一批遗留暂存修改、
  第二批清理写入失败、第三批成功提交时，原残留仍被正确覆盖。

以上属于代码侧验证，本轮未执行真机验证。雷柏暂存行为仍按上节的模型假设记录，
不计入新的真机通过结论。浮窗 DPI 更新、休眠恢复、写入中重扫、立即退出与
同型号换配的剩余限制见 [版本基线](version-baseline.md)。

Release 构建预计耗时较长，按项目规则跳过。未生成 beta.5 可执行程序或安装包；
现有 beta.4 二进制未重包装为新版本。本轮交付本地 Git 基线与对应源码归档。

## 2026-12-12：0.3.0-beta.5 Release 构建与启动检查

取得构建授权后执行 `cargo build --release --locked --offline`，一次成功，
耗时 2 分 52 秒。两份程序的 FileVersion / ProductVersion 均为 `0.3.0-beta.5`。

- `PeriphHubDiagnose --help`：正常输出，退出码 0。
- `PeriphHubDiagnose list --json --output ...`：只读元数据报告生成成功，
  报告版本为 `0.3.0-beta.5`；本项不发送厂商设置命令。
- 主程序以 `PERIPHHUB_DEMO=1` 启动：浮窗正常显示四台演示设备，能展开主界面、
  切回浮窗并正常退出。演示配置保存到独立测试目录，原自启动值已恢复。
- 这次窗口检查属于演示模式启动验证，不计入真机读写或持久化验证。

打包携带完整 `docs` 目录，包含 README 界面图片、支持矩阵说明和下一批 GPW 计划。

产物：`PeriphHub-v0.3.0-beta.5-win-x64.zip` 与
`PeriphHub-v0.3.0-beta.5-win-x64-setup.exe`。便携包文件齐全，包内两份程序
SHA256 与已检查的 Release 程序一致；两份产物的 SHA256SUMS 均核对通过。
安装器的数字资源版本为 `0.3.0.0`，产品版本为 `0.3.0-beta.5`。
未执行实际安装或真机读写；本地构建与打包完成，未推送或创建 GitHub Release。

## 2026-12-12：0.3.0-beta.6 GPW 有线运行态适配（仅代码侧）

范围：Logitech G Pro Wireless 有线 `046D:C088`，运行态 DPI 与设备声明的
`0x8060` 回报率。没有 GPW 真机，未验证真实固件或断电行为。

- `cargo test --locked --offline --quiet`：310 项通过、0 失败、1 项真机枚举忽略，
  测试执行耗时 6.25 秒；包含既有 VT1 Pro / G304 的回归测试。
- GPW 专项 `driver::hidpp::runtime`：13 项通过。覆盖设备范围、步进、离散值、
  参数报文、缺失特性、只读拒写、短帧、超时、回读不一致、身份变化与退出无写。
- `cargo fmt --all --check` 与全目标 Clippy：通过。
- 新 fixture `hidpp/gpw/wired/read_runtime.json`：26 条构造交换，来源为
  `synthetic`，固定参考 libratbag `f77322f9c8fa3d6ef27685628a5bed8080954ac9`。
  请求逐字节匹配；只读回放用具体特性索引检查无 DPI / 回报率写入及板载访问。
- 注册表精确匹配 C088；未将无线逻辑身份 `4079` 注册为接收器 USB PID。
  `imported` 与运行态写入策略分开，通用回退保持只读。

本批完成代码侧适配，不提升 GPW 的本项目真机验证等级。界面明确标注上游适配、
未实测和不承诺断电保存；板载档位与无线模式不在本批范围。

### beta.6 构建与启动

`cargo build --release --locked --offline` 一次成功，用时 3 分 17 秒。
两份 Release 程序的版本均为 `0.3.0-beta.6`。
诊断工具 `--help` 和只读元数据 `list` 执行成功；演示模式主程序能启动、
展开主界面、切回浮窗并正常退出。测试使用独立配置目录，原自启动值已恢复。
演示启动不计入 GPW 真机验证。

beta.6 便携包与安装包生成成功。包内程序与已检查的 Release 程序 SHA256 一致，
文档、图片和第三方许可通知齐全；产物校验和与安装器版本检查通过。
未执行实际安装或 GPW 真机读写。本批为本地预览交付，未公开发布。

## 2026-12-12：0.3.0-beta.7 GPW 接收器运行态适配（仅代码侧）

范围：在 beta.6 有线 `046D:C088` 基础上增加 `046D:C539` 通用 Lightspeed
接收器。扫描槽位 `1..6`，匹配 WPID `4079`、非零且一致的 Unit UUID，
设备声明 USB ID 时还需匹配 `C088`；才开放实际支持的当前 DPI 和
125/250/500/1000 Hz 回报率。C539 本身不证明配对鼠标是 GPW。

- `cargo test --locked --offline --quiet`：347 项通过、0 失败、1 项真机枚举忽略，
  测试执行耗时 6.21 秒，包含既有 VT1 Pro / G304 回归。
- 格式化完成；`cargo clippy --all-targets --locked --offline --quiet -- -D warnings`：
  通过，零警告。
- 假传输与 `synthetic` 回放覆盖多槽位、完整身份字段、UUID 一致性、身份变化、
  短帧与超时、未知/GPX 只读、实际能力授权、只读诊断、写后回读和原值边界。
- 注册表 schema 保持 4，新增可选身份字段；C539 静态元数据为只读，实际匹配
  后由快照开放能力。接收器基线只记录可写且有 UUID 的设备，不迁移旧无 UUID 缓存。
- 只读快照立即撤销权限，不受未结算编辑阻挡；旧快照不能覆盖当前参数、身份或
  重新授权，新的已结算快照才可重授。对应消息通道回归测试通过。
- trace 最多 256 帧；同 UUID 占位稳定，不同 UUID 占位不同，保留多设备关系。
- 来源固定为 Solaar `e7304c4c451cc9bb4f206a914844525e67856a28` 与 libratbag
  `f77322f9c8fa3d6ef27685628a5bed8080954ac9`。Rust 独立编写，Solaar 只核对协议事实，
  不复制 GPL 源码；完整链接见 [gpw-adaptation.md](gpw-adaptation.md)。

已知边界：已打开非 GPW 只读槽位后，不自动切换到另一槽位新配 GPW，需界面
重新扫描或重插。没有板载持久化、配对或固件功能。

### beta.7 构建与交付

最终 `cargo build --release --locked --offline` 成功，用时 2 分 52 秒。
两份程序的 FileVersion / ProductVersion 均为 `0.3.0-beta.7`，复制到本批
独立工作区后 SHA256 一致；未使用旧版本程序重包装。

- `PeriphHubDiagnose --help`：退出码 0。
- `PeriphHubDiagnose list --json --output ...`：退出码 0，报告
  `app_version=0.3.0-beta.7`、`schema_version=3`；只枚举元数据，不发送厂商命令。
- `scripts/package.ps1 -SkipBuild`：生成便携 ZIP 和安装包，Inno Setup 6.7.3
  编译成功；脚本语法检查与 `git diff --check` 通过。
- 便携包内 23 份程序、文档、图片和许可文件齐全，逐文件 SHA256 与本工作区
  的对应文件一致；两份产物的 SHA256SUMS 核对通过。
- 安装器 FileVersion 为 `0.3.0.0`、ProductVersion 为 `0.3.0-beta.7`。

本批以本地 Git tag `v0.3.0-beta.7` 固定源码，配套源码归档由该 tag 导出。
beta.5 与 beta.6 的历史 tag、源码和可运行包保留，便于回退。本批本地交付收尾，
未推送或创建公开 Release。
未执行 GPW 真机读写、GUI 验证或实际安装；构造报文与自动测试不计入真机证据。
本批不提升 GPW 本项目验证等级，界面继续标明“上游适配，本项目未实测”。

## 2026-12-12：beta.7 普通用户试用准备

本批补充试用入口、普通用户指南、可复制反馈模板与 GitHub 软件问题表单。
试用包另带记事本可直接打开的“先读我.txt”和“问题反馈.txt”；反馈文本从同一份
Markdown 模板生成，不需要安装文档阅读工具。
程序仍使用 `v0.3.0-beta.7` 的冻结产物；不改设备驱动或版本号，不重复执行 Rust
构建与全量测试。新增资料通过独立的 `trial-kit` ZIP 交付，保留原包及其校验和。

- 首次使用流程按实际代码核对：默认浮窗、主界面关闭与托盘退出、在线设备显示、
  自启动位置、共享配置与启动路径更新、GUI 元数据导出和 CLI 查询边界。
- 修正 README / RUN 中浮窗 DPI、离线设备展示、GUI 报告含报文、卸载、演示模式
  并行运行和 PowerShell 命令前缀的误导。未执行新的 GUI 或真机读写验证。
- 新文档相对链接存在；反馈表单 11 个字段 ID 无重复，报告非必填，结构人工核对。
  表单尚未推送到 GitHub 默认分支，当前试用用户可以直接提交复制模板和 JSON。
- `scripts/package-trial.ps1` 语法检查通过；预检包生成成功，随机临时目录清理完成。
  首次复制图片目录遇到冲突，已改为逐文件复制文档后验证通过。
- 冻结输入 ZIP 的 SHA256 与版本专用清单一致；试用包两份程序与原 beta.7 程序
  逐字节一致。试用包不会覆盖冻结便携 ZIP、安装包或其校验文件。
- 从预检包解压到中文且带空格的目录，运行 `PeriphHubDiagnose --help` 和
  `list --json --output devices.json` 均成功；报告版本 `0.3.0-beta.7`、schema 3。
  本次仅枚举元数据，没有执行厂商查询或设备设置。

本批仅本地准备，不公开发布、不联系测试者。普通用户无需开发环境；修改参数
属于可选试用，失败时记录已有现象，不要求反复尝试或测试持久化。

## 2026-12-16：beta.8 主线整合稳定性修复（未发布）

源码：基于 `a82b828`（`codex/beta7-trial`）整合 beta.6 冻结线稳定性批次
（快照 `b535c05`），后续 `main` 合并提交 `0cf46ac`，版本号递增为
`0.3.0-beta.8`。GPW 有线 / 接收器继续使用主线运行态实现，重复的旧只读实现
未纳入；尚未冻结或打 tag，未生成新发布产物。

- 合入并保留：控制端点可取消异步 IOCTL 与 500ms 总预算、退出写入收尾与线程
  回收、连续写入失败可见、HID++ 能力随布局/扇区失效收回、配置 CRC 校验与
  异常电量未知、注册表加载期布局校验、配置页/首页/诊断对只读与未知读数的展示。
- `cargo test --locked`：379 通过、0 失败、1 项真机枚举忽略。
- `cargo clippy --all-targets --locked -- -D warnings`、`cargo fmt --all --check`、
  `git diff --check`：通过。
- 未执行：真机通信、读写与断电回读、休眠/拔插/换配、Release 构建与打包。现有
  `dist` 产物属于 `v0.3.0-beta.7` tag，不包含本次整合内容；下次冻结需打
  `v0.3.0-beta.8` tag、导出源码归档并重新构建打包。

## 2026-12-16：beta.8 Release 构建、打包修复与只读冒烟（未发布）

源码：功能提交 `cae9570`，本批打包修复提交 `84d289d`。
环境：Windows 10.0.19045 x64，Rust 1.96.0，Inno Setup 6.7.3。

### 构建

`cargo build --release --locked --offline` 成功，耗时 5 分 39 秒。

- `target\release\PeriphHub.exe`：12,218,880 字节，FileVersion / ProductVersion
  均为 `0.3.0-beta.8`。
- `target\release\PeriphHubDiagnose.exe`：1,198,592 字节，FileVersion /
  ProductVersion 均为 `0.3.0-beta.8`。

### 打包修复

此前 `README.md` 链接到 `TRIAL.md`，但便携包与安装包只携带
README、LICENSE、CONTRIBUTING、CHANGELOG 与 `docs\*`，产物中的链接失效。

- `scripts/package.ps1`：便携包根目录追加复制 `TRIAL.md`、`TRIAL.txt`。
- `installer/periphhub.iss`：`[Files]` 追加 `TRIAL.md`、`TRIAL.txt`。
- 修复后 `README.md` 中 `[试用入口](TRIAL.md)` 在两类产物中均可解析。

### 产物

`pwsh scripts/package.ps1 -SkipBuild` 成功（Inno Setup 6.7.3 编译耗时 4.125 秒）：

- `dist\PeriphHub-v0.3.0-beta.8-win-x64.zip`：6,025,777 字节，
  SHA256 `d627eda99c029e9fb65b34d775c7fc992c6fe8f8c1a6d6d4709410696b895578`。
- `dist\PeriphHub-v0.3.0-beta.8-win-x64-setup.exe`：6,287,100 字节，
  FileVersion `0.3.0.0`、ProductVersion `0.3.0-beta.8`，SHA256
  `1d510432f78bce605859d26adfb33ab7bed80abda05594c461ef971983854a25`。
- `dist\SHA256SUMS.txt` 已更新为上述两份产物；重新计算文件哈希与清单逐项一致。
- 便携包内含 `TRIAL.md`、`TRIAL.txt`；包内两份程序与 `target\release\` 产物的
  SHA256 一致。

### 只读冒烟

将便携包解压到含中文和空格的临时目录后执行（未写入设备、未启动 GUI）：

- `PeriphHubDiagnose --help` 与 `list --json --output`：退出码 0，枚举到
  Rapoo VT1 Pro（有线 `24AE:4414`）与 BY Tech 通用有线键盘（`258A:010C`）。
- `PeriphHubDiagnose inspect --device 1 --json --output`：退出码 0；读到 7 档
  DPI `400/800/1200/1600/3200/6400/26000`、活动档 3、回报率 500 Hz、LOD 2、
  移动同步/直线/波纹修正均为 false、按下/抬起防抖 8/8 ms、休眠 10 分钟；
  `battery` 为 `unknown`（有线模式既有结论）；`trace` 22 帧、`dropped=0`。
- `pwsh scripts/smoke.ps1 -Diagnose <解压目录>\PeriphHubDiagnose.exe
  -RequiredFields dpi,polling_hz`：`PASS: 0.3.0-beta.8 Rapoo VT1 Pro;
  ok reads: 9/10`，退出码 0。

### 未执行

真机写入、回读与断电保存，立即退出、休眠唤醒、写入中拔插/重扫、接收器换配，
G304 / GPW 真机复测，安装器实际安装，GUI 启动与交互，beta.8 试用资料包生成。
上述结果仅为构建、打包与只读路径验证，不计入真机读写验收。

## 2026-12-19：beta.8 传输层加固与产物重建（预览发布）

源码：`84d289d` 之上的本批加固提交 `468fb8c`。
环境：Windows 10.0.19045 x64，Rust 1.96.0，Inno Setup 6.7.3；
VT1 Pro 有线 `24AE:4414` 已连接。

### 改动

- 传输层为取消后未确认完成而放弃的读写设总上限 `MAX_ABANDONED_IO = 32`。
  达到上限后标记句柄停用：`alive()` 返回假交给上层重建，新读写直接返回统一
  原因，不再累积事件句柄与缓冲；读、写共用同一份额度，`BlockingHid::alive()`
  同时检查控制句柄。新增 `abandoned_io_limit_disables_the_handle` 与
  `abandoned_writes_share_the_same_limit`。
- 主题与无边框窗口圆角命中补充 4 项纯逻辑测试：电量阈值与文本封顶、
  `theme::rounded_contains`、`chrome::in_round_rect`。
- 只读诊断句柄权限尝试**已撤回**：曾把 strict 会话改为 `GENERIC_READ` 打开，
  想作为协议层白名单之外的权限边界。真机 VT1 Pro 上 `inspect` 随即失败
  （`snapshot` / `battery` 均为“发送命令失败”，`trace` 仅 2 帧），原因是
  只读诊断仍需发送请求帧。恢复 `GENERIC_READ | GENERIC_WRITE` 后同一命令
  通过；代码注释已记录原因，只读边界继续由协议层白名单与 strict 发送限制保证。

### 自动检查

- `cargo test --locked --offline`：385 通过、0 失败、1 项真机枚举忽略（新增 6 项）。
- `cargo clippy --all-targets --locked --offline -- -D warnings`、`cargo fmt --all --check`、
  `git diff --check`：通过。

### 构建与打包

`cargo build --release --locked --offline` 成功，耗时 3 分 00 秒。

- `PeriphHub.exe`：12,219,392 字节；`PeriphHubDiagnose.exe`：1,199,104 字节；
  FileVersion / ProductVersion 均为 `0.3.0-beta.8`。
- `pwsh scripts/package.ps1 -SkipBuild` 成功（Inno Setup 编译 3.594 秒）：
  - `dist\PeriphHub-v0.3.0-beta.8-win-x64.zip`：5,865,090 字节，SHA256
    `0b4391847d121c461f0e1aafba9b43cc905fdcc62f21b940ae5b2694509b15ae`。
  - `dist\PeriphHub-v0.3.0-beta.8-win-x64-setup.exe`：6,289,755 字节，
    ProductVersion `0.3.0-beta.8`，SHA256
    `628a0332d25455f4bc8fe3149c108710247d67b6de542ffd90d48e30589002a3`。
  - `dist\SHA256SUMS.txt` 已更新，两份产物逐项 `Get-FileHash` 与清单一致。
  - 12-16 的本地 beta.8 产物已被本次重建覆盖；12-16 记录中的旧哈希不再对应
    `dist\` 当前文件。

### 真机只读冒烟

- 加固后的调试构建（撤回只读句柄尝试后）：`PASS: 0.3.0-beta.8 Rapoo VT1 Pro;
  ok reads: 9/10`，`trace` 22 帧、`dropped=0`，退出码 0。
- 新 Release 程序：同样 `PASS`（9/10），`trace` 22 帧。
- 将新 ZIP 解压到含中文和空格的临时目录：含 `TRIAL.md` / `TRIAL.txt`；包内
  两份程序 SHA256 与 `target\release\` 产物一致；从解压目录执行
  `scripts/smoke.ps1 -RequiredFields dpi,polling_hz` 退出码 0，临时目录已清理。
- `battery` 仍为 `unknown`（有线模式既有结论），不计入失败。

### 未执行

真机写入、回读与断电保存，立即退出、休眠唤醒、写入中拔插/重扫、接收器换配，
G304 / GPW 真机复测，安装器实际安装，GUI 启动与交互，beta.8 试用资料包生成。
本轮只验证读取路径与构建打包，不计入真机读写验收。2026-12-19 已推送 tag
`v0.3.0-beta.8`，由 release 工作流在 GitHub runner 重新构建并创建 Pre-release；
其资产哈希以 Release 随附的 `SHA256SUMS.txt` 为准，与本地构建可能不同。

### 预览发布

- 推送 `main`（`d8b1c44`）与附注标签 `v0.3.0-beta.8` 后，release 工作流
  run [50458204190](https://github.com/qiuyongjun/PeriphHub/actions/runs/50458204190)
  全部成功（Format / Clippy / Test / Package / Create GitHub Release）。
- Release：<https://github.com/qiuyongjun/PeriphHub/releases/tag/v0.3.0-beta.8>
  （Pre-release，published 2026-12-19T07:18:05Z），由 GitHub 托管 runner 重新
  构建，产物哈希与本地 `dist\` 不同：
  - `PeriphHub-v0.3.0-beta.8-win-x64.zip`：6,038,968 字节，
    `sha256:058baf098fc47b7c5d7f62d835ca9fb332afabae99dc1e6ebfe17d43c08f58b1`
  - `PeriphHub-v0.3.0-beta.8-win-x64-setup.exe`：6,297,816 字节，
    `sha256:473da683fb5be16da145439621e8b9b91341cf6848bdf8450e00678c6741263f`
  - `SHA256SUMS.txt`：212 字节，
    `sha256:3ea72342421c4844cc5364567ef4a20c83a3053f7c0d8244c84616895f796146`
- 发布未包含真机读写验收；`periphhub` 仓库此前公开的最新标签为
  `v0.3.0-beta.3`，本次同时推动了积累的 `main` 提交。

## 2026-12-25：未发布主线代码侧复核与测试稳定化（未执行真机验证）

环境：Windows 10.0.19045 x64，Rust 1.96.0；对象为 `v0.3.0-beta.8` tag 之后
的主线提交（`main`，复核开始时尚未推送或递增版本号；推送与 CI 适配见本节末尾）。

- 复核运行：`cargo fmt --all --check`、`cargo clippy --all-targets --locked
  --offline -- -D warnings` 通过；`cargo test --locked --offline` 402 通过、
  0 失败、1 项真机枚举忽略。
- 冷启动并行首次全量运行时，两个时序用例偶发失败
  （`shutdown_waits_for_pending_writes_before_the_worker_is_busy`、
  `stalled_writes_are_settled_instead_of_hanging`），单独重跑均通过。
- 修复测试同步方式：退出收尾用例先用通道确认 worker 已取到排队命令，并把
  空闲/写入预算与延迟进入 busy 的间隔拉开（100ms / 3s / 250ms）；写超时用例
  改为循环持续推进虚拟时钟，不再依赖“线程先收到命令”的 50ms 真实睡眠。
  断言条件未放宽。
- 修复后两用例各连续 5 次通过；全量复跑 3 次均为 402 通过、0 失败、1 忽略。
- 本机未安装 `cargo-deny`，许可证/来源/公告门禁未本地执行；CI 的 `deny` job
  仍覆盖该项。未执行除上述代码侧检查外的真机读写、GUI 交互与构建打包。
- 推送 `main` 后 CI run 51780109047（Rust stable 1.101.0）：`deny` 通过；
  `check` 在 Clippy 步骤失败于新 lint `unnecessary_lazy_evaluations`
  （`src/app.rs:1767` 的 `.then(|| ...)`）。改用 `then_some` 后重推，CI run
  51781490947 的 `check`（Format / Clippy / Test 均通过）与 `deny` 全部成功。
  这提示本地默认 1.96.0 与 CI 1.101.0 存在 lint 版本差，后续发版前需用新版
  工具链复核一次。

### 2026-12-25：VT1 Pro 有线 P0 写入与保存真机测试（修复后工作树）

环境：Windows 10.0.19045 x64，Rust 1.96.0；设备 Rapoo VT1 Pro 有线 `24AE:4414`
（产品串 `Rapoo Gaming Device`）。对象为工作树修复后的 debug 构建，通过临时测试
程序调用产品驱动（`driver::open` + `apply` + `confirm`，与采集线程同一路径），
未走 GUI、未重新打包。

基线：DPI `[400, 800, 1200, 1600, 3200, 6400, 26000]`、活动档第 4 档（索引 3）、
回报率 500 Hz、LOD raw 2、移动同步关、防抖 8/8 ms、休眠 10 分钟、直线/波纹修正关；
电量 `unknown`（有线模式既有结论）。

- **发现并修复**：控制端点读取 `IOCTL_HID_GET_INPUT_REPORT` 原先把输入缓冲传
  null/0，写命令只能读到 30 字节 `02 00…` busy 帧，写/提交应答 `01 00` / `01 7d`
  收不到，所有写入报 `Unconfirmed("设备无响应（超时）")`，但设备实际执行了前两项
  写入。改为输入缓冲带报告 ID、长度用实际报告长度（32）；同时把 `Reply::Write`
  的应答下限从 4 改为 2（控制端点只回 `01 <ack>`）。
- **基本读写**：PASS。DPI、回报率、LOD、移动同步、防抖按下/抬起、休眠、直线/波纹
  修正、当前档位切换共 10 项逐项写入 → `confirm` Verified → 回读 → 恢复，全部通过；
  最终配置与基线一致。
- **连续失败**：PASS。非法回报率 2000 Hz 被协议层拒绝，设备回报率保持 500 Hz；
  随后合法 DPI 写入与恢复成功。采集线程“原失败仍可见”的界面行为仍由自动测试覆盖，
  本次未做 GUI 交互。
- **立即退出**：PASS。DPI 1600→1700 后不等待确认、不调用 `flush` 直接退出进程；
  新进程读回 1700，随后恢复 1600。
- **持久化**：PASS。DPI 1600→1700 并确认后正常退出；物理拔掉 USB 线并重新插回；
  新进程读回 1700，随后恢复 1600。
- **设备恢复**：测试结束后 DPI `[400, 800, 1200, 1600, 3200, 6400, 26000]`、
  500 Hz、LOD 2、移动同步关、防抖 8/8、休眠 10、修正关，与基线一致。
- **未覆盖**：G304、GPW（有线/C539）、未登记罗技回退、GUI 交互、安装器；
  本次未重新执行 release 构建与打包。
- 自动检查：`cargo test --locked --offline` 402 通过、0 失败、1 忽略；
  `cargo fmt --all --check`、`cargo clippy --all-targets --locked --offline -- -D warnings`
  通过。
