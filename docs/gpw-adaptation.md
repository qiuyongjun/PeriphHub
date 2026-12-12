# Logitech G Pro Wireless 上游适配

状态：beta.6 代码侧适配完成；本项目未执行 GPW 真机验证。beta.5 冻结基线与可运行包保留。

代码侧检查已通过：全量测试 310 项通过、1 项真机枚举忽略，GPW 专项 13 项通过；
格式检查与全目标 Clippy 通过。

## 本批目标

先适配 GPW 有线模式（USB `046D:C088`），提供设备声明支持的运行态 DPI 调整；
存在 HID++ `0x8060` 特性时增加运行态回报率读取和调整。
电量仍按实际特性提供，未声明的功能不显示为可用。

本批不承诺板载档位编辑或断电保存。接收器模式另批处理：上游的 `046D:4079`
是无线逻辑身份，不能直接当作 Windows 接收器的 USB PID 登记。

## 固定参考

参考 libratbag 提交 `f77322f9c8fa3d6ef27685628a5bed8080954ac9`：

- [GPW 型号定义](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/data/devices/logitech-g-pro-wireless.device)。
- [HID++ DPI 与回报率实现](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)。
- [通用驱动](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/driver-hidpp20.c)。

MIT 来源与署名见 [third-party-notices.md](third-party-notices.md)。上游型号定义没有逐固件的真机报文，不能据此
宣称本项目已完成真机验证。

## 实现范围

1. 精确匹配有线 C088，从设备读取传感器数量、DPI 范围及步进。
2. GPW DPI 设置按上游三字节参数 `[sensor, DPI高字节, DPI低字节]` 实现；
   保留 G304 已验证的现有行为。
3. `0x8060` 的功能 0 读取支持列表，功能 1 读取当前间隔，功能 2 设置间隔。
4. 将证据来源和允许功能分开：GPW 明确标为“上游适配，本项目未实测”，
   只开放有依据的运行态能力；通用未知设备回退继续只读。
5. 运行态会话不调用 G304 的板载布局或 `0x8100` 扇区写入。

## 无设备验收与收尾

自动验证覆盖型号匹配、特性缺失、范围与步进、逐字节请求、写后回读、
短帧、超时和身份变化；构造的应答标为 `synthetic`。
既有 VT1 Pro/G304 回归通过，页面准确说明运行态与未实测状态，即完成代码侧交付。

维护者无需购买 GPW 或亲自测试。实际用户的真机反馈另行记录，不把自动测试
当成真机证据，也不把等待反馈作为本批代码交付的前提。
