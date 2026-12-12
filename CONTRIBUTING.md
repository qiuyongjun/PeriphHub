# 参与贡献

PeriphHub 是非官方工具：直接通过 USB HID 厂商协议读写外设参数，不装厂商
驱动。设备支持按资料来源与本项目验证程度分别记录；没有明确协议依据的型号
与字段默认只读。明确引用上游实现的具体有线鼠标，以及绑定明确无线身份的
接收器，可通过独立的
`upstream_runtime` 策略开放 DPI / 回报率运行态调整，并标明“本项目未实测”；
该策略不能用于通用回退、板载档位或持久化设置。已验证接收器上配对的未知
鼠标仍沿用现有运行态 DPI 边界。适配路线与验收标准见
[docs/open-source-adaptation-plan.md](docs/open-source-adaptation-plan.md)。

当前 `0.3.0-beta.7` 的 C539 路径只在匹配 GPW 的 WPID `4079`、非零且一致的
Unit UUID，并核对设备声明的可选 USB ID `C088` 后，按实际特性开放运行态
DPI 和 125/250/500/1000 Hz；其他配对鼠标只读。维护者无需购买设备或亲测，
代码侧使用 `synthetic` 验证，不能据此提升本项目真机验证等级。

## 环境

普通用户不需要准备开发环境。使用 [试用指南](docs/trial-guide.md) 检查已有设备，
按 [问题反馈模板](docs/problem-feedback.md) 记录问题即可；不要求先完成真机写入或持久化测试。
GitHub 表单上线后，软件问题选“软件问题反馈”，新型号选“设备适配申请”，主动测试结果选“设备测试记录”。
本地试用可直接把模板和 JSON 发给提供试用包的人。

- Windows 10/11 x64，Rust stable（MSVC 工具链）
- Visual Studio 生成工具里的“使用 C++ 的桌面开发”
- 无需管理员权限，构建过程不联网（依赖已锁定）

日常检查与 CI 一致：

```powershell
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

## 模块职责

| 路径 | 职责 |
| --- | --- |
| `src/hid.rs` | SetupAPI 枚举、接口识别、设备元数据（不做厂商读写） |
| `src/driver/` | 协议实现；`registry/devices.toml` 是型号注册表与支持矩阵的唯一数据来源 |
| `src/devices.rs` | 设备生命周期：扫描、每设备一个采集线程、写入合并与退出排空 |
| `src/diagnose.rs` | 只读诊断：元数据报告与白名单读取，GUI/CLI 共用 |
| `src/ui/` | egui 界面；不直接访问 HID |
| `src/bin/diagnose.rs` | `PeriphHubDiagnose` CLI 入口 |

型号差异（VID/PID、协议、布局、能力、取值范围、资料来源）只写在
`src/driver/registry/devices.toml`，不要把寄存器偏移或能力假设写回通用层。
两个协议的寄存器/扇区结构都是数据：`[[rapoo_layout]]` / `[[hidpp_layout]]`
命名表，注册项用 `layout = "名字"` 引用；同一个型号的接收器与插线共用一份。
GPW 使用 schema 4 的 `[[hidpp_runtime_layout]]`；有线与接收器各自引用布局，
接收器明确填写 `wireless_pid` / `usb_pid`，不要把无线逻辑 ID 当成 USB PID。

## 两条贡献路径

### 1. 同一协议族的新型号

1. 先用只读诊断拿到设备身份与元数据：
   `PeriphHubDiagnose list --json --output devices.json`。
2. 在 `src/driver/registry/devices.toml` 里加一条 `[[device]]`（必要时再加一条
   `[[hidpp_layout]]` / `[[rapoo_layout]]`），并在 `docs/devices.md` 登记证据与状态。
   同协议新型号不需要改 Rust：能力位写 `[device.caps]`（只认 `"r"` / `"rw"`），
   布局按名字引用；`cargo test` 会校验重复 VID:PID、能力与证据是否一致、
   布局是否自洽、取值范围、键盘只读等约束。
3. 复用现有协议布局前，必须完成真机验证；不能仅凭型号名、VID/PID 或同系列
   名称认定布局相同。独立的上游运行态适配按明确来源、精确身份与实际能力
   单独验收；不套用已验证设备的板载布局，始终标明本项目未实测。
4. 一次只开放已经验证的字段：先身份/电量/当前 DPI 等读取，再单项写入，
   最后才是持久化。

### 2. 新的协议族

完整流程（六处改动点、七步、验收门槛）见
[docs/protocol-onboarding.md](docs/protocol-onboarding.md)。要点：

1. 在 `src/driver/` 下新建协议模块，再在 `driver/mod.rs` 加一个 `Layout`
   变体、一个 `open_*()` 和 `FAMILIES` 里的一条（族名、候选集合），最后在
   `registry/mod.rs` 加对应的布局表；一次只推进一个协议族。
2. 在 `tests/fixtures/<协议>/<型号>/<连接方式>/` 放原始报文，按
   [tests/fixtures/README.md](tests/fixtures/README.md) 标注来源
   （`capture`/`derived`/`synthetic`），确保脱敏。
3. 在该协议模块里实现 `is_write_frame()` 并填进 `FAMILIES` 的 `writes`：
   回放测试用它证明只读会话没有写过设备，判错则断言永远通过。
4. 协议解码、异常帧与只读边界都要有回放或假传输测试，不能只靠真机试。
5. `read_only_snapshot` / `read_only_battery` 是驱动固有方法，不在 `Driver`
   trait 上，`diagnose.rs` 按 `Layout` 的分派要一起补，否则诊断会报
   "没有可用的厂商配置通道"。

## 从诊断报告生成回放测试

`PeriphHubDiagnose inspect --json` 的报告里有 `trace` 段：按时间顺序排列的
协议帧。把它变成 `tests/fixtures/` 里的回放用例，是"没有设备也能修 bug"的
关键一步：

1. 按顺序扫描 `frames`：一条 `out` 开始一次交换，后续连续的 `in` 都是它的
   应答；遇到下一条 `out` 就换下一次交换。只有 `outcome = "accepted"` 的
   应答写进正常用例，`short` / `late` / `stale` / `busy` / `error` 用于
   解释现场，复现异常时另建 `synthetic` fixture。
2. `delay_ms` 取第一条 `in` 的 `at_ms` 减去该条 `out` 的 `at_ms`；没有应答
   （超时）写 `[]` 并把 `delay_ms` 留空。
3. `source.kind` 填 `capture`（帧来自用户真机）；如果报告本身来自
   `derived` 的数据，保持 `derived` 并写清楚依据。
4. 跑一遍 `cargo test`：回放测试会逐字节比对请求，任何不在表里的帧都会失败。

## 真机验证要求

状态按 **型号 × 固件/已验证固件范围 × 连接方式 × 功能** 记录，一个模式
通过不自动推广到其他模式：

1. 关闭会同时通信的厂商工具，记录固件版本与连接方式，导出初始只读报告。
2. 读取当前值并保存原值；设备身份与报告是否一致由测试者确认。
3. 每次只改一个已实现字段，回读并核对实际行为；未编辑字段保持原值。
4. 对声称可保存的字段完成协议提交，再断电/重连验证。
5. 恢复原值并回读；失败附报文与结果，不重复写入尝试。

无法完成的检查项保持“未验证”，不影响其他已验证功能。逐项流程见
[docs/open-source-adaptation-plan.md](docs/open-source-adaptation-plan.md) 第 6 节。

## 资料来源与许可

本项目使用 MIT。移植或参考上游实现时，逐文件确认许可证与署名要求，并在
PR 里注明来源与提交版本：

- [libratbag](https://github.com/libratbag/libratbag)：MIT
- [Solaar 固定参考](https://github.com/pwr-Solaar/Solaar/tree/e7304c4c451cc9bb4f206a914844525e67856a28)：GPL；GPW 接收器只核对协议事实，Rust 独立编写，不复制源码
- [rivalcfg](https://github.com/flozz/rivalcfg)：WTFPL
- [OpenRazer](https://github.com/openrazer/openrazer)、[ckb-next](https://github.com/ckb-next/ckb-next)：GPL

“参考协议文档”和“复制代码”是两种不同的复用方式，GPL 代码不能直接搬进
MIT 项目。

GPW 来源固定为 Solaar `e7304c4c451cc9bb4f206a914844525e67856a28` 与 libratbag
`f77322f9c8fa3d6ef27685628a5bed8080954ac9`，详细链接与范围见
[docs/gpw-adaptation.md](docs/gpw-adaptation.md)。

## 提交与 PR

- 一个 PR 只做一件事：新协议、新型号、界面修复、测试补充分开提交。
- PR 里写清：问题/行为、支持范围、资料来源、自动验证结果、真机验证记录
  和未覆盖项。
- 设备申请与测试记录请用对应的 issue 模板；诊断报告默认不含 HID 路径、
  序列号或按键输入，提交前再确认一次。
