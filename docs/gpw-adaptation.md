# Logitech G Pro Wireless 适配记录

状态：2026-12-13 已完成有线 `046D:C088` 的只读代码接入，尚未执行本项目真机验证。
保留已有 VT1 Pro/G304 行为；GPW 的写入、板载档位和断电保存仍未开放。

## 本批实现

- 注册项标为 `imported`，仅声明 DPI、电量和回报率读取。
- 命名 `hidpp_runtime` 配置使用设备索引 1 和非空型号条件；不套用 G304 板载布局。
- `0x2201` 读取传感器数量及第一个传感器的 DPI 列表，解析范围、离散值和步进；
  读取当前 DPI 时核对完整报告、传感器索引和声明取值。
- `0x8060` 读取支持位图与当前间隔，精确换算 Hz；不能精确表示的间隔报读取失败，
  不近似成另一档回报率。缺失该特性时不显示回报率能力。
- 电量沿用已实现的 `0x1000` 百分比读取；无百分比特性时返回未知，不推算电压曲线。
- GUI 和诊断工具共享运行态策略。运行态快照不伪造板载档位，未知 DPI 显示 `--`；
  页面明确本项目只读策略，不将未开放写入归因于设备固件。

## 协议来源

固定参考 libratbag `f77322f9c8fa3d6ef27685628a5bed8080954ac9`：

- [GPW 型号定义](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/data/devices/logitech-g-pro-wireless.device)。
- [HID++ 协议实现](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)。
- [通用驱动](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/driver-hidpp20.c)。

署名与 MIT 全文见 [第三方声明](third-party-notices.md)。上游型号定义没有本项目
逐固件的真机证据；Linux 的索引重映射不能当作 Windows 的统一直连策略。

## 自动验证与真机边界

`tests/fixtures/hidpp/gpw/wired/read_session.json` 是 22 条请求的完整 `synthetic`
会话，覆盖型号与索引、特性发现、范围和步进、身份复核、当前 DPI、回报率与电量。
所有数据和时延都是构造值，不是真机抓包。

回归测试覆盖明确缺失特性、错误型号/传感器、短报告、超时、异常间隔、身份变化、
桌面和诊断只读边界；原有设备测试继续执行。最新结果见 [verification.md](verification.md)。

本轮测试编译因两个计数断言错误中止，Clippy 同时发现一处取模写法；均已修正。
按项目“构建失败不反复尝试”规则未重跑，当前仅格式、差异检查与代码审查完成，
不能将这些用例计为通过。手动验证可执行 `cargo test --lib --locked` 和
`cargo clippy --all-targets --locked -- -D warnings`。

代码侧交付不以购买设备为前提，实际用户反馈另行追加，不提升为真机验证等级。
获得真机后先退出厂商软件与主程序，用 `PeriphHubDiagnose list` 找到 C088，再运行
`inspect --device N --json`；对照官方工具检查 DPI 范围、当前值、回报率、电量与型号，
保留脱敏报告并按 [稳定性清单](stability-checklist.md) 验证拔插与休眠恢复。

## 后续工作

- 运行态 DPI 设置应使用三字节 `[sensor, dpi_hi, dpi_lo]`，不复用 G304 的五字节参数；
  写后回读与原值恢复通过后，才考虑逐项开放写入。
- 运行态回报率写入需要单独完成回读、失败结果与恢复验证，不承诺断电保存。
- 板载档位需要 GPW 自身布局与持久化证据；接收器模式另行验证 Windows 身份，
  上游 `046D:4079` 是逻辑身份，未登记为接收器 USB PID。
- `0x1001` 电压和 `0x1004` 电量特性另行研究，当前不会套用 `0x1000` 解析器。
