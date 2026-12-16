# 真机验证记录

按日期追加。自动测试不能代替这里的真机结论；没有执行的项目明确写“未验证”。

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
- **范围更正**：本节的“修复后”结果对应提交 `f07b534`。同日 18:30 的
  beta.5 冻结提交 `2a47cbc` 随后引入短应答回归；冻结代码的同一命令重新
  超时。回归与修复见文末“修复 beta.5 短应答回归（真机）”。

## 2026-12-12：可靠性边界补齐（代码侧，**未执行真机验证**）

环境：未接设备；`cargo test --lib` 284 项通过、1 项真机枚举测试
（`enumerates_the_captured_hardware`）忽略，`cargo clippy --all-targets` 干净。

- **短应答不再补零。** 控制端点读取按 `DeviceIoControl` /
  `GetOverlappedResult` 返回的实际字节数截取；此前用预分配的全长缓冲区裁剪，
  短帧被补零成 32 字节"合法帧"。短帧的完整性由协议层按本次请求所需长度
  判定（见文末修复记录）。回归用例：
  `short_control_reply_keeps_its_actual_length`、
  `oversized_control_reply_without_report_id_is_dropped`、
  `short_complete_reply_is_accepted_and_padded`。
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

## 2026-12-12：修复 beta.5 短应答回归（真机）

环境：Windows 10.0.19045，VT1 Pro 有线 `24AE:4414`；命令
`PeriphHubDiagnose inspect --device 1`，全程只读。

**回归 A/B：**

- `f07b534` 构建：15 帧，`snapshot` 读到 7 档 DPI、回报率 500 Hz、LOD 2、
  防抖 8/8、休眠 10 分钟；`battery` 为 `unknown`（有线模式既有结论）。
- beta.5 冻结构建（`dea572c`，含 dist 里的便携包）：同一命令 `snapshot` /
  `battery` 均 `unknown / 设备无响应（超时）`；轨迹只有 5 帧，设备实际返回的
  8 字节应答 `01 00 00 00 02 00 01 FF` 被传输层按“不足 32 字节”丢弃。
- 根因：`2a47cbc` 把控制端点读取改为按实际长度截取后，`normalize_reply` 仍要求
  恰好 32 字节，短但完整的应答无法进入协议层。

**修复后：**

- 传输层只剥可选报告 ID 并挡超长帧；雷柏协议层按本次请求所需长度判定完整性
  （读 `4 + len`、写 4、提交 2、电量 3），短但完整的应答补零到定长帧后接受。
- 同一命令读到全部字段：7 档 DPI（400/800/1200/1600/3200/6400/26000）、
  回报率 500 Hz、LOD 2、移动同步/直线/波纹均为 false、防抖 8/8、休眠 10 分钟；
  `battery` 仍为 `unknown`（有线模式，不计失败）。
- 轨迹 22 帧：7 条 8 字节应答标为 `short-ok`，对应 7 条补零后的 `accepted`
  定长帧；24 字节 DPI 读仍要求至少 28 字节，没有被短帧放行。
- 自动检查：`cargo test --lib` 288 项通过、0 失败、1 项真机枚举忽略；
  `cargo clippy --all-targets -- -D warnings` 与 `cargo fmt --all --check` 通过。

**未覆盖：** 本轮没有执行真机写入，写应答 4 字节、提交应答 2 字节的下限只有
单测覆盖；其他雷柏型号的控制端点短应答长度需要用户反馈确认。

## 2026-12-12：轮询节奏自适应（代码侧，未做真机计时）

- 配置页窗口失焦/最小化时，当前设备从 4s 全量读降为摘要的 20s；重新聚焦时
  `set_read_mode` 发一次只读 Refresh，worker 立即补读。
- 电量心跳：读数连续 3 次不变后从 20s 退到 60s；设备明确不提供电量
  （`battery()` 返回 `None`）时退到 5 分钟；读数变化或手动/聚焦刷新回到 20s。
  配置页（`Full`）保持 20s。
- Refresh 不再重建编辑器，避免窗口重新聚焦时覆盖用户尚未结算的编辑。
- 自动测试：`battery_heartbeat_backs_off_only_while_the_value_is_stable`、
  `battery_handler_applies_the_heartbeat_backoff`、
  `entering_full_mode_requests_an_immediate_refresh`；`cargo clippy` 与
  `cargo fmt --check` 通过。
- **未验证**：真实设备上的唤醒次数与耗电变化、GUI 失焦/聚焦的刷新时延。
  建议在 VT1 Pro / G304 上各观察 10 分钟，并记录配置页失焦前后 HID 读取次数；
  当前没有内置计数器，可用系统 ETW 或逻辑分析仪，或临时加诊断日志。

## 2026-12-12：0.3.0-beta.6 构建、打包与冒烟

环境：Windows 10.0.19045，VT1 Pro 有线 `24AE:4414`；源码基线 `de71fe8`
（`release: 0.3.0-beta.6`）。

- `cargo build --release --locked`：成功，3 分 06 秒；两份程序的
  FileVersion / ProductVersion 均为 `0.3.0-beta.6`。
- `pwsh scripts/package.ps1 -SkipBuild`：成功；生成
  `PeriphHub-v0.3.0-beta.6-win-x64.zip` 与 `-setup.exe`。
  SHA256：zip `6bd5f8c3...1c3d8b2`，setup `d85b8a69...f87ce4d32b`。
- `pwsh scripts/smoke.ps1 -RequiredFields dpi,polling_hz`（release 产物）：
  PASS，9/10 读取 ok，`battery` unknown 按允许项处理，trace 22 帧、
  dropped=0。
- 解压便携包后用包内 `PeriphHubDiagnose.exe` 再跑同一冒烟：PASS。
- 未推送 tag、未创建 GitHub Release；`v0.3.0-beta.6` tag 待确认后创建。
- **工作树提醒**：`dist` 里仍有并行工作的 beta.7 产物（20:55–21:12），本次
  未改动它们。beta.6 source 归档已从 `6690086` 重新导出（旧文件来自
  `e6ccc91`，已替换），SHA256 `4b0a318a...d2639291b`；若后续在更晚的提交上
  打 tag，需要按 tag 再导出一次。

## 2026-12-13：稳定性修复（未发布，仅代码侧验证）

源码：基于 `4a20ab3` 的工作树；沿用 `0.3.0-beta.6` 版本号，未生成新发布产物。

- 控制端点发送使用 overlapped IOCTL，与中断发送共享 500ms 总预算；仅立即明确
  不支持原通道时切换。超时或结果未定的发送不会换通道重发，诊断 strict 边界保留。
- 退出直接回收已有线程，按待写状态或活动可写会话预留最多 6 秒总收尾时间；
  包括界面已确认、驱动仍有延迟保存的情况，线程完成后立即返回。
- 连续在途写入的失败保持可见，新的一段写入才清除旧错误。
- HID++ 无已验证板载布局时只公布实际可用能力；配置 CRC 错误不更新缓存，
  异常百分比不再夹成 100%。尾读去重，布局长度错误返回结构化失败。
- 注册表拒绝缺少型号限制的可写 HID++ 布局、非 16 字节读写块、错误尾读重叠和
  超出协议范围或溢出的参数。现有 G304/VT1 Pro 注册项与正常业务范围未改动。
- `cargo test --lib --locked --offline --quiet`：312 通过、0 失败、1 项真机枚举忽略，
  较原基线新增 20 项回归测试。
- `cargo clippy --all-targets --locked --offline -- -D warnings`、
  `cargo fmt --all --check`、`git diff --check`：通过。
- 未执行：真机通信、写入与断电回读、休眠/拔插/换设备、轮询耗电；Release 构建和
  打包预计明显耗时，按项目规则跳过。既有 `dist` 产物不包含本批修复。

真机步骤与稳定版发布标准见 [stability-checklist.md](stability-checklist.md)。
本节自动测试结果不提升任何型号或功能的真机验证等级。

## 2026-12-13：GPW 有线只读代码接入（未发布）

在上一批稳定性修复工作树上继续实现，未生成新 Release 产物，版本号仍为
`0.3.0-beta.6`。本节状态为代码完成、自动执行与真机验收待完成。

- `046D:C088` 精确匹配命名运行态策略：索引 1、非空型号条件、`imported` 与全字段
  只读。不登记上游逻辑身份 `046D:4079` 为 Windows 接收器，不查询 G304 板载布局。
- DPI 范围/步进与当前值、回报率及可用电量按设备特性读取；缺失特性关闭能力，
  异常值或通信失败不返回猜测值。运行态快照没有板载档位。
- UI 区分可配置、可读取参数与仅识别，能力文案不将本项目只读限制归因于固件；
  诊断透传相同运行态策略并输出空档位、未知活动档。
- 新增完整 `synthetic` fixture：22 条请求、44 个完整 20 字节报告。元数据、报文
  长度与差异检查通过；名称、DPI、回报率、电量和时延都为构造值。
- 已加入范围与步进、完整帧、支持列表、缺失特性、短帧/超时、错误型号/传感器、
  身份变化、只读命令与 UI/诊断语义的回归用例；没有把用例存在视为执行通过。
- `cargo test --lib --locked --offline --quiet` 在编译阶段失败：新增两处断言误将
  `expected_requests()` 返回的数量当成集合调用 `.len()`，已修正。
- 当时启动的 Clippy 也中止：上述测试错误，以及运行态步进检查的取模写法，均已
  修正。按项目“构建失败不反复尝试”规则，本轮未重跑构建或测试。
- 修正后 `cargo fmt --all --check` 和 `git diff --check` 通过；代码交叉审查未发现
  确定阻断问题。上一节 312 项通过属于上一批源码，不能用于证明本批执行通过。
- 未执行：真机协议查询、GUI 真机观察、写入、Release 构建及打包。现有 `dist`
  产物不包含本批修改；上游来源与许可见 [third-party-notices.md](third-party-notices.md)。

手动自动验证命令：`cargo test --lib --locked`、
`cargo clippy --all-targets --locked -- -D warnings`。
真机只读步骤见 [gpw-adaptation.md](gpw-adaptation.md)，结果按型号/固件/连接方式追加。
