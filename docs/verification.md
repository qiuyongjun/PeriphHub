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
