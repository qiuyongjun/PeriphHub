# 报文 fixtures

只读诊断与驱动测试的原始报文回放资料。每份 fixture 都是**一次完整会话**
的请求/应答序列，由 `src/driver/replay.rs` 的 `ReplayTransport` 逐字节匹配
回放；任何不在表里的请求（包括写入/提交）都会让测试失败。

## 目录

```text
tests/fixtures/
  hidpp/<型号>/<连接方式>/*.json
  rapoo/<型号>/<连接方式>/*.json
```

固件版本已知时在型号与连接方式之间加一层 `<固件版本>/`；未知时省略这一层，
在 `device.firmware` 里写 `null`。

## 格式

```json
{
  "schema": 1,
  "device": {
    "brand": "Rapoo",
    "model": "VT1 Pro",
    "vid": "24AE",
    "pid": "4414",
    "connection": "wired",
    "firmware": null
  },
  "source": {
    "kind": "derived",
    "ref": "docs/protocol.md §1.1/§4（真机数据）；请求帧按 §2 格式构造"
  },
  "session": "read_only_snapshot_and_battery",
  "exchanges": [
    {
      "request": "BA A5 A4 04 80 08 00 00 …（32 字节）",
      "responses": ["01 00 00 01 01 00 01 FF …（32 字节）"],
      "delay_ms": 12,
      "note": "读 0x0880 回报率块"
    }
  ]
}
```

- `request`：驱动实际发出去的完整帧（含报告 ID 前缀字节，如雷柏的 `BA`、
  HID++ 的 `11`），十六进制、空格分隔。
- `responses`：这次请求之后按到达顺序交给驱动的原始帧；空数组表示设备
  没有应答（超时）。可以放短帧、旧应答、错误帧来复现异常。
- `delay_ms`：录制时的应答时延，只作记录与校验，单测不会真的等待。
- `responses` 里的元素也可以写成对象
  `{"frame": "…", "delay_ms": 40}`，给这一帧单独指定到达时延（不写则沿用
  交换级的 `delay_ms`）。用来复现“陈旧帧在预算内到达、真正的应答超出预算”
  这类时序：回放按虚拟时钟排期，驱动也按同一根时钟算总预算（见
  `src/driver/clock.rs`）。
- `note`：这一帧在真机上的含义，匹配失败时原样出现在错误里。

## 来源标注

`source.kind` 只有三种，不能混用：

| kind | 含义 |
| --- | --- |
| `capture` | 请求与应答都是本项目真机抓包 |
| `derived` | 数据区来自真机笔记，帧头/时序按协议格式重构 |
| `synthetic` | 为复现延迟、busy、短帧、丢应答等异常，或按真实帧格式生成完整会话构造；不对应真机时序 |

上游项目（libratbag、rivalcfg 等）推导的数据在 `ref` 里注明来源与提交版本，
并与本项目真机采集分开标注。

## 从诊断报告转成 fixture

`PeriphHubDiagnose inspect --json` 的报告带 `trace.frames`（`dir` / `at_ms` /
`data` / `outcome`）。转换规则：

- 一条 `out` 开始一次 `exchange`，紧随其后的 `in` 都算它的 `responses`；
  下一条 `out` 开新条目。
- 只有 `outcome = "accepted"` 或 `short-ok` 的 `in` 才能写进正常回放用例；
  `short` / `late` / `stale` / `busy` / `error` / `other-device` / `malformed`
  用来解释现场，要复现异常时另建 `synthetic` fixture。`short-ok` 表示短于
  协议定长帧但已覆盖本次请求所需数据：写 fixture 时保留原始短帧，不要用
  后面补零成定长的 `accepted` 帧（那是协议层的视图，不是设备实际返回）。
- `delay_ms` = 第一条应答的 `at_ms` 减去请求的 `at_ms`；没有应答就写空数组。
- 帧里的十六进制已经是大写、空格分隔，和本文件格式一致，不需要重排。
- `trace.dropped` 不为 0 时前面的帧已经缺失，只能截取后半段，并在
  `session` 里说明。

这类 fixture 的 `source.kind` 是 `capture`；如果报告是用 `derived` 数据构造
的，保持 `derived`。

## 脱敏

fixture 只保留协议帧。设备实例路径、ContainerId、序列号、用户名和通用
键鼠输入报文一律不写入；设备用 `device` 元数据描述。

诊断 trace 最多保留 256 帧。Unit UUID 使用占位脱敏：同一编号的占位稳定，
不同编号使用不同占位。转成 fixture 时，每个占位分别换成不同的测试编号，
不要全部换成同一个值，否则会丢失接收器槽位和身份变化的关系。

GPW 的有线与 C539 接收器 fixtures 目前均为 `synthetic`，不是本项目真机抓包。
来源固定为 libratbag `f77322f9c8fa3d6ef27685628a5bed8080954ac9` 和 Solaar
`e7304c4c451cc9bb4f206a914844525e67856a28`；协议事实与独立实现的边界见
[GPW 适配说明](../../docs/gpw-adaptation.md)。
