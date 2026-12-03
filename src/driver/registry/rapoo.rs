//! 雷柏（Rapoo）注册项。
//!
//! 布局与帧格式实现在 `crate::driver::rapoo`；这里只放"哪几个 VID/PID 用
//! 哪套布局、允许什么范围、证据在哪"。VT1 Pro 的接收器与有线是两个 USB
//! 身份，共用同一套寄存器布局（见 `docs/protocol.md` §1.1）。

use crate::driver::{rapoo::VT1_PRO, DeviceType, DriverSpec, Limits, LodScale, Protocol};

use super::{DeviceProfile, Verification};

/// VT1 Pro 的界面允许写入范围（值编码，不是物理单位）。
pub const VT1_PRO_LIMITS: Limits = Limits {
    dpi: (100, 26000),
    polling_hz: &[125, 250, 500, 1000],
    debounce: (1, 32),
    sleep: (5, 120),
    lod: (1, 11),
    lod_scale: LodScale {
        base_tenths: 9,
        step_tenths: 1,
    },
    // 编码 1..3 对应 1.0–1.2 mm，是 VT1 Pro 的常用抬鼠高度。
    lod_recommended: Some((1, 3)),
};

/// VT1 Pro 走 2.4G 接收器。布局在 2026-11-09 真机上验证（`docs/protocol.md`）。
pub(crate) const VT1_PRO_WIRELESS: DeviceProfile = DeviceProfile {
    vid: 0x24AE,
    pid: 0x1214,
    brand: "Rapoo",
    model: "VT1 Pro",
    kind: DeviceType::Mouse,
    wired: false,
    driver: Some(DriverSpec {
        protocol: Protocol::Rapoo(&VT1_PRO),
        limits: VT1_PRO_LIMITS,
    }),
    reason: None,
    source: "docs/protocol.md（真机抓包与读写验证，2026-11-09）",
    evidence: Verification::PersistVerified,
};

// 同一个鼠标插线后的身份：PID 换成 0x4414，命令通道仍是 0xFF00/0x0E，
// 帧格式与接收器完全一致（读 0x0880/0x0884/0x08C0/DPI 表、写块 + 0xA3
// 提交都在有线模式下实测通过）。不认这个 PID，插着线时设备会整个消失。
pub(crate) const VT1_PRO_WIRED: DeviceProfile = DeviceProfile {
    vid: 0x24AE,
    pid: 0x4414,
    brand: "Rapoo",
    model: "VT1 Pro",
    kind: DeviceType::Mouse,
    wired: true,
    driver: Some(DriverSpec {
        protocol: Protocol::Rapoo(&VT1_PRO),
        limits: VT1_PRO_LIMITS,
    }),
    reason: None,
    source: "docs/protocol.md §1.1（有线模式真机实测，2026-11-09）",
    evidence: Verification::PersistVerified,
};
