# 接一个新协议族的落地流程

制定日期：2026-12-12。适用：`0.3.0-beta.7` 工作树、Windows 10/11 x64、Rust stable。

本文把「新增一个协议族」拆成可单独评审的七步，与 [设备适配执行方案](open-source-adaptation-plan.md)
的 P8 对应。型号准入的证据门槛见同文档第 6 节，用户可读的支持状态见
[设备支持矩阵](devices.md)。

GPW 的本批上游运行态适配复用现有 HID++ 协议族，使用 schema 4 的运行态布局
与独立写入策略；不新增协议族或板载布局，范围见 [gpw-adaptation.md](gpw-adaptation.md)。
beta.7 的 C539 接收器布局还声明无线逻辑身份和可选 USB 身份，扫描槽位后
按完整身份与真实能力授权；不能把通用接收器的 USB PID 当成配对鼠标型号。

## 1. 先决条件：A 组地基

不先做地基就接新协议，结果一定是把第二个协议的硬编码再抄一遍。三块地基与状态：

| 编号 | 内容 | 状态 |
| --- | --- | --- |
| A1 | `caps` 从布局常量搬到 `DriverSpec`，HID++ 布局进数据文件 | 已完成（2026-12-12） |
| A1b | 雷柏布局同样进数据文件；布局改成命名表，接收器与插线共用一份 | 已完成（2026-12-12） |
| A2 | `Verification` 拆到五档（识别 / 导入 / 读已验证 / 写已验证 / 持久化已验证） | 已完成（2026-12-12） |
| A3 | `Limits` 字段可选，纯 DPI 鼠标不必编造防抖/休眠/LOD 范围 | 已完成（2026-12-12） |

A1b 之后，**布局只有一种来源**：`devices.toml` 里的 `[[rapoo_layout]]` /
`[[hidpp_layout]]`。两个协议都没有布局常量了，新增型号（同协议）只改数据。

顺带收掉的重复声明：

- `RapooLayout.supported_ids` 与 `model` 删除。此前同一款鼠标的接收器与插线
  要把 VID/PID 写进常量白名单，现在「哪条注册项用哪套布局」由注册表派发，
  驱动打开时不再比对型号白名单。
- `HidppLayout.model` 删除，身份复核只看布局里的 `name_contains` 与扇区大小。

## 2. 要改的地方

`Kind` 已经删掉：协议族只在 `driver::FAMILIES` 里声明一次，`Protocol` 是
「族 + 布局」的组合。加族要动下面五处，缺任何一处都会出现「设备能列出但打不开」
或「诊断说没通道」：

| 位置 | 现状 | 要加什么 |
| --- | --- | --- |
| `src/driver/<proto>.rs` | 无 | 驱动结构体、`fn with_transport(...)` 测试注入点、`open()` |
| `src/driver/mod.rs` | `Layout` 两个变体、`FAMILIES` 两条 | 一个 `Layout` 变体 + 一个 `open_*()` + `FAMILIES` 里一条（名字、候选集合、无布局兜底） |
| `src/driver/registry/mod.rs` | `resolve_layout()` 按族名查表 | 一条 `[[<proto>_layout]]` 解析函数与对应的布局表；协议名不用再枚举 |
| `src/diagnose.rs` | `read_*()` 按 `Layout` 分派 | 只加只读分支；`protocol_code()` 已改成直接用族名 |
| `src/driver/replay.rs` | `assert_read_only(protocol)`（已通用化） | 不用改：判定规则来自 `Family::writes` |
| `tests/fixtures/<proto>/` | 三套 | 读会话 / 写+回读 / 异常帧 |

第 2 步（`channel()` → `channels()`）已随本次改动一起做完：`Family.channels`
是候选列表，`hid::enumerate_once` 与 `vendor_fallback` 都按声明顺序取第一个
命中的集合，`channels_are_tried_in_declared_order` 钉住了这个行为。

`devices.rs` 的每设备 worker、命令合并、退出排空与协议无关，**不要动**。

## 3. 七步

### 第 1 步：协议边界（只加骨架）

先把类型和分支补齐，不写解析逻辑。编译通过、现有设备零行为变化即算完成。

- `Driver` trait 已有 `snapshot` / `battery` / `apply` / `apply_batch` / `confirm` /
  `next_io_at` / `flush` / `link_alive`，新驱动实现这些即可，不需要扩展 trait。
- 在 `driver/mod.rs` 加一个 `Layout` 变体、一个 `open_*()`、`FAMILIES` 里一条。
  候选集合必须来自抓包（或上游驱动源码里明确写着的 usage），不要猜：
  `families_are_declared_once` 会拒绝空集合——一条选不中任何设备的族
  只是死数据。
- 同时写 `is_write_frame()` 并填进 `writes`，否则只读断言是空转。
- 第一版把 `caps` 写成最保守的集合，宁可少开也不要在这一层猜。

**验收**：`cargo test` 全绿；`families_are_declared_once` 覆盖新族；六条既有
注册项的行为、首页文案、驱动选择不变。

### 第 2 步：候选通道（已完成）

`Family.channels` 是列表，`hid.rs` 按声明顺序取第一个命中的集合；回退判定
（`hid.rs::vendor_fallback`）用同一个 `pick_channel`。

**验收**：既有雷柏/罗技设备的通道选择不变（`picks_the_collection_each_protocol_lives_on`）；
`channels_are_tried_in_declared_order` 覆盖「通道只在第二集合」与「按声明顺序而不是
枚举顺序」。

### 第 3 步：传输先通

- 确认 `REPORT_LEN`（雷柏 32 / HID++ 20）与报告 ID：它们决定读缓冲、短帧判定和
  `transport.rs::normalize_reply` 的裁剪规则。
- 确认发送路径：overlapped `WriteFile` 还是 `HidD_SetOutputReport` 回退。
- 先用 `examples/` 里的探针发一帧、收一帧、打印 hex，不做任何解析。

**验收**：能稳定收到一帧原始应答，超时与短帧有确定结果。

### 第 4 步：只读接入

- 只实现 `snapshot()` 的读路径与 `battery()`；`apply` 一律返回
  `WriteError::Rejected`，`writable = false`。
- 注册表用 `evidence = "read_verified"`，`[device.caps]` 全部写 `"r"`；
  本机核对过读取值之前只能挂 `"imported"`。
- `[device.limits]` 只写这台设备真有的项：`caps` 没开的能力可以整项省略，
  开了可写就必须给范围，否则加载期报错。
- `diagnose.rs` 补只读入口，GUI 与 CLI 共用。

**验收**：卡片显示电量/当前 DPI；`PeriphHubDiagnose inspect` 输出 `trace`；
fixture 回放能复现这份会话。

### 第 5 步：单项写入 + 只读确认

- 每开一个字段，`caps` 才把对应位改成 `"rw"`。
- `apply_batch` 先整批校验再动手，保住 `WriteError::Rejected`「设备状态未变」的语义。
- 需要保护间隔的协议返回 `WriteOutcome::Committed`，由采集线程在 `next_io_at` 之后调
  `confirm` 做只读比对。

**验收**：逐字段「改值 → 回读 → 恢复原值」，记录进 `docs/verification.md`。

### 第 6 步：持久化

断电/重连后值仍在，才把该条从 `write_verified` 升到 `persist_verified`；
两者都要求引用已验证布局，区别只在有没有断电证据；`write_verified` 会在
配置页页首多一句"保存未验证"提示。注册表会强制要求这种条目引用
已验证布局（`hidpp` 不能用 `none`），数据文件不能单方面开放写入。

### 第 7 步：夹具、文档、文案

- fixture 三件套：完整读会话、写+回读、至少一份异常帧（超时/短帧/错误应答）。
- `docs/devices.md` 一行：型号 × 连接方式 × 功能 × 状态 × 证据。
- 首页「支持范围」文案由注册表顺序生成，`registry` 的顺序测试要追加新 ID，不能重排。

## 4. 注册表怎么写（A1 之后）

同协议、已验证布局的新型号，只改 `src/driver/registry/devices.toml`：

```toml
# 1. 布局：一个型号一份，接收器与插线两条注册项共用
[[hidpp_layout]]
name = "g-pro-wireless"
name_contains = "g pro wireless"
sector_len = 255
tail_read_at = 239
tail_overlap = 1
read_chunk = 16
write_chunk = 16
report_rate_at = 0
default_index_at = 1
dpi_at = 3
stages = 5
zeroed_reply_swid = true

# 2. 注册项：引用布局名，声明范围、能力与证据
[[device]]
vid = 0x046D
pid = 0xC548
brand = "Logitech"
model = "G Pro Wireless"
kind = "mouse"
protocol = "hidpp"
layout = "g-pro-wireless"
evidence = "imported"
source = "docs/logitech-gpw.md（只读探测）；libratbag 型号定义对照"

[device.limits]
dpi = [100, 25600]
polling_hz = [125, 250, 500, 1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]

[device.caps]
dpi = "r"
dpi_stages = "r"
battery = "r"
```

约定：

- 布局是**命名表**：`[[rapoo_layout]]` / `[[hidpp_layout]]` 定义一次，`layout = "名字"`
  按名引用。同一型号的接收器与插线各占一条 `[[device]]`，但只写一份布局。
- `caps` 的取值只有 `"r"` / `"rw"`，缺省即「没有这个能力」。声明 `"rw"` 必须
  `evidence` 也允许写，否则加载期报错。
- `name_contains` 可省略：省略表示不按名称设门槛，只用 VID/PID 与扇区大小复核。
- 布局里的数值就是扇区结构/寄存器地址，全部是纯数字，评审时不需要读 Rust。
- 协议与布局族必须一致：`protocol = "hidpp"` 不能引用 `rapoo` 的布局，加载期报错。

新协议族在注册表里长这样：

```toml
[device]
protocol = "steelseries"
layout = "aerox3-wireless"
```

`resolve_layout()` 按族名查 `FAMILIES`，不用再加协议分支；真正要补的是
`src/driver/` 下的模块、`Layout` 变体与注册表里的布局表解析。

## 5. 红线

- 不为新协议重构设备工作循环。
- 第一版不接键盘、接宏、接多 profile：`Cmd` / `Snapshot` 是鼠标配置域。
- 不把「参考上游实现」写成「已验证」：`imported` 与 `persist_verified` 之间隔着真机。
- 一次只推进一个协议族，两个协议同时改会让回归面变成平方。

## 6. 进度

| 日期 | 事项 |
| --- | --- |
| 2026-12-12 | B 组测试基建：只读断言通用化为 `assert_read_only(protocol)`，写帧判定收进各协议模块 |
| 2026-12-12 | B1+B2：`Kind` 删除，协议族改为 `FAMILIES` 表，`Protocol` = 族 + 布局，通道变候选列表 |
| 2026-12-12 | 本文建立；A1/A1b 落地：`caps` 移入 `DriverSpec`，布局改成 `[[rapoo_layout]]` / `[[hidpp_layout]]` 命名表，`G304` 与 `VT1_PRO` 常量都退休 |
| — | 新协议族仍未开始：缺 Aerox 3 / R1 SE+ 的真机与抓包 |
