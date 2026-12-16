# Logitech G Pro Wireless 上游适配

状态：当前为 `0.3.0-beta.8`（未发布），在 beta.7 的 GPW 有线与 C539 接收器路径上
整合 beta.6 线稳定性修复。主线自动检查：`cargo test --locked` 379 项通过、0 失败、
1 项真机枚举忽略，格式检查与全目标 Clippy 通过，详见 [verification.md](verification.md)。
本次整合后未重跑 Release 构建与本地打包（现有 `dist/` 仍为 beta.7 产物，不包含稳定性
修复）。本项目没有 GPW 真机，未验证真实固件、无线读写或断电行为。beta.5 冻结基线
与 beta.6 有线版本保留。

## 本批目标

保留 GPW 有线 `046D:C088` 运行态适配，新增 `046D:C539` 通用 Lightspeed
接收器路径。只调整当前 DPI，以及设备声明支持的 125/250/500/1000 Hz
回报率；电量按实际特性提供。

C539 是接收器的 USB PID，不能凭它认定配对鼠标是 GPW。`4079` 是 GPW
无线逻辑 ID（WPID），不是接收器 USB PID。不提供板载档位、持久化写入、
配对操作或固件功能，不承诺断电保存。

## 固定参考

参考 libratbag 提交 `f77322f9c8fa3d6ef27685628a5bed8080954ac9`：

- [GPW 型号定义](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/data/devices/logitech-g-pro-wireless.device)：核对有线 C088 与无线 4079 身份。
- [HID++ DPI 与回报率实现](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c)。
- [通用驱动](https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/driver-hidpp20.c)。

参考 Solaar 提交 `e7304c4c451cc9bb4f206a914844525e67856a28`：

- [接收器 USB 定义](https://github.com/pwr-Solaar/Solaar/blob/e7304c4c451cc9bb4f206a914844525e67856a28/lib/logitech_receiver/base_usb.py)：明确列出 C539 为通用 Lightspeed Receiver，USB 接口为 2。
- [HID++ 身份字段](https://github.com/pwr-Solaar/Solaar/blob/e7304c4c451cc9bb4f206a914844525e67856a28/lib/logitech_receiver/hidpp20.py)：核对 Unit UUID、传输标志和型号 ID 的排列。

Rust 接收器实现独立编写，Solaar 仅用于核对 USB 标识与协议事实，不复制 GPL
源码。libratbag MIT 来源与署名见 [third-party-notices.md](third-party-notices.md)。
这些来源不是本项目的真机抓包，不能作为本项目已实测的证据。

## 接收器身份与权限

1. 枚举 C539 的 HID++ 厂商集合 `0xFF00/0x0002`，初始保持只读。
2. 扫描配对槽位 `1..6`，优先选择身份符合 GPW 的槽位；没有匹配时保留只读路径。
3. `0x0003` function 0 的完整信息必须包含非零 Unit UUID 和 WPID `4079`。
   若设备声明 USB ID，还必须匹配 `C088`；这里的 C088 是配对鼠标身份，
   不用于替代接收器的 C539。
4. 能力发现前后 UUID 必须一致；每批写入前再核对完整身份，换配、短帧、
   身份缺失或不符不能成为写入依据。仅凭设备名或 UUID 残片不开放写入。
5. 界面只按已接受快照中的真实写能力开放设置，不以接收器注册项的潜在能力
   直接授权。其他配对鼠标（包括 GPX）、未匹配设备继续只读，通用回退不变。

身份信息参数区的 `[1:5]` 是 Unit UUID，`[6]` 是传输标志低字节，
`[7:13]` 最多包含三个两字节型号 ID。按 BT `1`、BLE `2`、WPID `4`、
USB `8` 的顺序解释已声明的 ID；完整应答至少 17 字节，短应答不能授权写入。

如果当前已打开另一只只读鼠标所在槽位，再在别的槽位新配 GPW，程序不会自动
切换；需在界面重新扫描或重插接收器。这只是重新选择设备，不提供配对功能。

## 运行态范围

- HID++ `0x2201` 读取传感器数量、DPI 范围、步进或离散值；DPI 请求使用
  三字节参数 `[sensor, DPI高字节, DPI低字节]`，保留 G304 现有行为。
- `0x8060` 的功能 0 读取支持列表，功能 1 读取当前间隔，功能 2 设置间隔。
  只有实际支持的 125/250/500/1000 Hz 可写，特性缺失时不开放。
- 注册表 schema 保持 4，运行态布局新增可选 `wireless_pid` / `usb_pid`。
  有线旧布局缺省为空；接收器布局明确绑定 GPW 身份，不能借通用回退开放写入。
- 不调用 G304 的板载布局或 `0x8100` 扇区写入。接收器初值只在有 UUID 且
  可写时采集，不迁移旧的无 UUID 接收器级缓存，避免恢复到另一只鼠标的旧值。
- `list` 只枚举元数据，C539 静态 `writable` 为 false；`inspect` 始终只读，
  即使已匹配 GPW 也不会发送 DPI、回报率或板载写入。

## 无设备验收与收尾

自动验证使用假传输和 `synthetic` 回放，覆盖槽位选择、完整身份解析、UUID
一致性、身份变化、缺失特性、取值范围、逐字节请求、写后回读、短帧与超时，
以及只读诊断和原有设备回归。结果记录在 [verification.md](verification.md)，
不把构造应答写成真机证据。

诊断 trace 最多保留 256 帧；同一 UUID 使用稳定占位，不同 UUID 使用不同占位。
转为 fixture 时，各占位分别换成不同的测试编号，保留槽位与设备的对应关系。

本批收尾条件是代码侧验证通过、文档和界面准确标明范围及未实测状态，并保留
可回退版本。维护者无需购买设备或亲自测试。用户真机反馈可另行补充，不作为
本批交付的前提，也不因此宣称支持所有 C539 配对设备。
