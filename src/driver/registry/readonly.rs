//! 已识别、但没有可写配置通道的设备：保留在列表里，只显示身份与连接状态。
//!
//! 键盘目前一律只读；要加键盘灯效/改键，先建立独立的设置模型（见执行
//! 方案 §1），不要往鼠标配置域里加字段。

use crate::driver::DeviceType;

use super::{DeviceProfile, Verification};

pub(crate) const AULA_F87: DeviceProfile = DeviceProfile {
    vid: 0x3554,
    pid: 0xFA09,
    brand: "AULA",
    model: "F87",
    kind: DeviceType::Keyboard,
    wired: false,
    // Speaks for the keyboard itself, in the user's terms: the old text
    // compared it to another vendor's protocol, which told nobody anything
    // about the device in their hand.
    driver: None,
    // 文案写"这台设备"而不是分析某个具体型号：面板认不出、协议没接入
    // 就照实说，用户手里的可能只是尚未适配的型号。
    reason: Some(
        "已识别到这台键盘，但它的配置协议尚未适配；灯效、按键等参数暂时无法读写，仅显示连接状态。",
    ),
    source: "docs/aula-f87.md（2.4G 接收器枚举与只读探测）",
    evidence: Verification::Identified,
};

pub(crate) const RK98: DeviceProfile = DeviceProfile {
    vid: 0x25A7,
    pid: 0xFA70,
    brand: "RK",
    model: "RK98",
    kind: DeviceType::Keyboard,
    wired: false,
    driver: None,
    reason: Some(
        "已识别到这台键盘，但它所在的接收器通道是单向的：读不到设备参数，也无法下发配置，仅显示连接状态。",
    ),
    source: "docs/rk98.md（2.4G 接收器枚举与只读探测）",
    evidence: Verification::Identified,
};

// 键盘插线后的身份：接收器是 3554:FA09，线连走的是键盘自己的控制器
// （258A:010C，BY Tech）。厂商集合是 0xFF00 的 feature 报表，与接收器那套
// 20 字节帧不同，所以仍然只读；登记它至少能让有线状态下的键盘出现在列表里。
// 排在具体型号之后：首页"支持范围"是按表顺序念的。
pub(crate) const BYTECH_WIRED_KEYBOARD: DeviceProfile = DeviceProfile {
    vid: 0x258A,
    pid: 0x010C,
    brand: "BY Tech",
    // 型号故意写通用名：只读探测（`cargo run --example probe -- 258a`）
    // 显示这个控制器的每条接口都自报 product="Gaming Keyboard"、
    // 厂商"BY Tech"、无序列号，而 F87 和 RK98 插线后都变成它。写具体
    // 型号只能是猜——猜错比不猜更糟，用户会以为面板认出了他的键盘。
    model: "通用有线键盘",
    kind: DeviceType::Keyboard,
    wired: true,
    driver: None,
    reason: Some(
        "设备以通用控制器模式接入，未上报具体型号，也没有发现可写的配置通道；仅显示连接状态。",
    ),
    source: "examples/probe.rs 枚举与只读探测（F87 / RK98 插线后）",
    evidence: Verification::Identified,
};
