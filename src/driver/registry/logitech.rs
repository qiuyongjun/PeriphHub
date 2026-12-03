//! 罗技（Logitech）注册项。
//!
//! 当前只有 G304 所用的 Lightspeed 接收器。接收器是通用 HID++ 通道，
//! 配对设备身份由驱动在打开和写入前复核；布局暂按 G304 验证
//! （见 `docs/logitech-g304.md`）。

use crate::driver::{
    hidpp::{self, G304},
    DeviceType, DriverSpec, Limits, LodScale, Protocol,
};

use super::{DeviceProfile, Verification};

pub const G304_LIMITS: Limits = Limits {
    dpi: (hidpp::DPI_MIN, hidpp::DPI_MAX),
    polling_hz: &[125, 250, 500, 1000],
    // G304 的固件不开放这三项；数值保留，能力位会隐藏对应 UI。
    debounce: (1, 32),
    sleep: (5, 120),
    lod: (1, 11),
    lod_scale: LodScale::UNKNOWN,
    lod_recommended: None,
};

pub(crate) const LIGHTSPEED_RECEIVER: DeviceProfile = DeviceProfile {
    vid: 0x046D,
    pid: 0xC53F,
    brand: "Logitech",
    model: "Lightspeed 接收器",
    // 刚插上时只知道是接收器；配对后设备会报出自己的名字，图标随之换成
    // 真实形态（见 `devices::poll`）。
    kind: DeviceType::Receiver,
    wired: false,
    // 接收器是通用的，布局按 G304 验证；驱动会用设备名再做一次门禁。
    driver: Some(DriverSpec {
        protocol: Protocol::Hidpp(Some(&G304)),
        limits: G304_LIMITS,
    }),
    reason: None,
    source: "docs/logitech-g304.md（真机实测，2026-10-31）；格式对照 libratbag driver-hidpp20.c",
    evidence: Verification::PersistVerified,
};
