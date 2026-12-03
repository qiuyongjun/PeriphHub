//! 型号注册表：枚举识别、驱动选择和首页支持文案的唯一代码来源。
//!
//! 型号差异（VID/PID、协议、布局、取值范围、资料来源）按厂商分文件注册；
//! 本模块只负责汇总顺序、统一查询和注册项检查。新增同协议型号时，在对应
//! 厂商文件里加一条，不改驱动。

mod logitech;
mod rapoo;
mod readonly;

pub use rapoo::VT1_PRO_LIMITS;

use super::{DeviceType, DriverSpec};

/// 一条型号/模式达到的验证等级（执行方案 §6）。
///
/// 允许写入哪些字段由布局和能力位决定；这里记录该条目整体达到的最高等级，
/// 逐功能的证据见 `docs/devices.md`。条目达到更高等级（读取/写入/持久化）
/// 时在这里补上对应变体，没有条目使用的等级不预置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    /// 已识别：有实机元数据与准确匹配；参数只读或未知。
    Identified,
    /// 持久化已验证：按协议完成保存，断电/重连后值仍正确。
    PersistVerified,
}

impl Verification {
    /// 诊断报告里的稳定代码；完整等级与证据见 `docs/devices.md`。
    pub fn label(self) -> &'static str {
        match self {
            Self::Identified => "identified",
            Self::PersistVerified => "persist_verified",
        }
    }
}

/// 一条注册项：一种连接方式就是一个 USB 身份，接收器和有线各占一条。
///
/// 接收器的 VID/PID 只代表协议通道，不代表鼠标型号；配对设备的布局由
/// 驱动在打开和写入前按设备身份复核。
#[derive(Clone, Copy, Debug)]
pub struct DeviceProfile {
    pub vid: u16,
    pub pid: u16,
    pub brand: &'static str,
    pub model: &'static str,
    /// 物理形态：首页卡片与配置页头部的图标都取自这里。
    pub kind: DeviceType,
    /// 这条 profile 是否只在插线时出现。接收器和鼠标都枚举成 USB 设备，
    /// 光看实例路径分不出"无线接收器"和"有线直连"，所以由型号表声明：
    /// 同一个鼠标插线和走接收器是两个不同的 PID。
    pub wired: bool,
    /// `None` = 只读设备：没有可写的厂商通道，只识别不配置。
    /// 键盘目前一律为 `None`；配置域只覆盖鼠标（含承载鼠标的接收器）。
    pub driver: Option<DriverSpec>,
    /// 只读设备在配置页显示的原因（写给用户看的，不是给日志看的）。
    pub reason: Option<&'static str>,
    /// 资料来源：本项目实测笔记或上游协议资料。诊断报告会原样输出，
    /// 逐功能的证据见 `docs/devices.md`。
    pub source: &'static str,
    /// 该条目整体达到的最高验证等级；一个字段通过不推广到整组功能，
    /// 诊断报告与首页支持文案都按它标注。
    pub evidence: Verification,
}

/// 支持的设备总表。识别（`hid::enumerate`）、驱动选择、首页"支持范围"
/// 文案都从这里派生；新增同协议型号只需要在对应厂商文件里加一条。
///
/// 顺序就是首页"支持范围"的朗诵顺序，拆分注册表时不要重排。
pub const PROFILES: &[DeviceProfile] = &[
    rapoo::VT1_PRO_WIRELESS,
    rapoo::VT1_PRO_WIRED,
    logitech::LIGHTSPEED_RECEIVER,
    readonly::AULA_F87,
    readonly::RK98,
    readonly::BYTECH_WIRED_KEYBOARD,
];

/// Lookup by VID/PID; `None` for devices outside the table.
///
/// 每条注册项必须有唯一的 VID/PID：`profile()` 返回第一个匹配，
/// 重叠的注册项会让后面的条目永远不可达。
pub fn profile(vid: u16, pid: u16) -> Option<&'static DeviceProfile> {
    PROFILES.iter().find(|d| d.vid == vid && d.pid == pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{hidpp, Kind, LodScale, Protocol};

    /// 型号差异全部落在 profile 里：协议、布局、范围都能从同一处查表。
    #[test]
    fn profiles_carry_driver_spec_and_limits() {
        let vt1 = profile(0x24AE, 0x1214).expect("VT1 Pro profile");
        let spec = vt1.driver.expect("writable");
        assert_eq!(spec.protocol.kind(), Kind::Rapoo);
        let Protocol::Rapoo(layout) = spec.protocol else {
            panic!("VT1 Pro 必须带 Rapoo 布局");
        };
        assert_eq!(layout.model, "VT1 Pro");
        assert!(layout.supports(0x24AE, 0x1214));
        assert!(layout.supports(0x24AE, 0x4414));
        assert_eq!(spec.limits.dpi, (100, 26000));
        assert_eq!(spec.limits.polling_hz, &[125, 250, 500, 1000]);
        assert_eq!(
            spec.limits.lod_scale,
            LodScale {
                base_tenths: 9,
                step_tenths: 1
            }
        );
        assert_eq!(spec.limits.lod_recommended, Some((1, 3)));

        let logitech = profile(0x046D, 0xC53F).expect("Lightspeed profile");
        let spec = logitech.driver.expect("writable");
        assert_eq!(spec.protocol, Protocol::Hidpp(Some(&hidpp::G304)));
        assert_eq!(spec.limits.dpi, (200, 12000));

        assert!(profile(0x25A7, 0xFA70).is_some_and(|p| p.driver.is_none()));
    }

    /// 配置域目前只覆盖鼠标：带驱动的 profile 只能是鼠标，或以接收器身份
    /// 承载鼠标的设备；键盘必须保持只读并说明原因。要加键盘灯效/改键，先
    /// 建立独立的设置模型，再改这条不变量。
    #[test]
    fn keyboard_profiles_stay_read_only() {
        for p in PROFILES {
            if p.driver.is_some() {
                assert!(
                    matches!(p.kind, DeviceType::Mouse | DeviceType::Receiver),
                    "{} 带驱动但不是鼠标/接收器；配置域只覆盖鼠标",
                    p.model
                );
            }
            if p.kind == DeviceType::Keyboard {
                assert!(p.driver.is_none(), "{} 是键盘，必须保持只读", p.model);
                assert!(p.reason.is_some(), "{} 只读但没写原因", p.model);
            }
        }
    }

    /// 每台设备都要有明确的形态，首页图标不能退化成“未知设备”。
    #[test]
    fn profiles_declare_device_type() {
        assert_eq!(
            profile(0x24AE, 0x1214).map(|p| p.kind),
            Some(DeviceType::Mouse)
        );
        assert_eq!(
            profile(0x24AE, 0x4414).map(|p| p.kind),
            Some(DeviceType::Mouse)
        );
        assert_eq!(
            profile(0x046D, 0xC53F).map(|p| p.kind),
            Some(DeviceType::Receiver)
        );
        for (vid, pid) in [(0x3554u16, 0xFA09u16), (0x25A7, 0xFA70), (0x258A, 0x010C)] {
            assert_eq!(
                profile(vid, pid).map(|p| p.kind),
                Some(DeviceType::Keyboard)
            );
        }
    }

    /// 插线是另一个 PID：不登记它，用户拔掉接收器改用线连时设备会整个从
    /// 列表里消失（`hid::enumerate` 只保留表里的设备）。
    #[test]
    fn wired_variants_are_registered_next_to_the_receiver() {
        let wireless = profile(0x24AE, 0x1214).expect("2.4G profile");
        let wired = profile(0x24AE, 0x4414).expect("wired profile");
        assert!(!wireless.wired);
        assert!(wired.wired);
        assert_eq!((wireless.brand, wireless.model), (wired.brand, wired.model));
        assert!(wired
            .driver
            .is_some_and(|s| s.protocol.kind() == Kind::Rapoo));
        assert_eq!(wired.driver.map(|s| s.limits), Some(VT1_PRO_LIMITS));
    }

    /// 匹配表必须无重复、顺序稳定：首页"支持范围"按表顺序念，拆分注册表
    /// 或新增条目时不能把已有设备挤到别的顺序。
    #[test]
    fn match_table_has_unique_ids_and_a_stable_order() {
        let expected = [
            (0x24AEu16, 0x1214u16),
            (0x24AE, 0x4414),
            (0x046D, 0xC53F),
            (0x3554, 0xFA09),
            (0x25A7, 0xFA70),
            (0x258A, 0x010C),
        ];
        let actual: Vec<(u16, u16)> = PROFILES.iter().map(|p| (p.vid, p.pid)).collect();
        assert_eq!(actual, expected, "注册表顺序变化会改变首页支持文案");

        let mut unique = std::collections::BTreeSet::new();
        for (vid, pid) in actual {
            assert!(unique.insert((vid, pid)), "{vid:04X}:{pid:04X} 重复注册");
        }
    }

    /// 可写条目的范围必须是界面能安全生成的：区间有序、回报率落在当前协议
    /// 已实现的编码集合里、推荐 LOD 不越界。2000 Hz 以上等新编码由单位模型
    /// 阶段扩展，这里先只认已发包回归过的 125/250/500/1000 Hz。
    #[test]
    fn writable_entries_declare_sane_limits() {
        for p in PROFILES {
            let Some(spec) = p.driver else { continue };
            let limits = spec.limits;
            assert!(
                limits.dpi.0 > 0 && limits.dpi.0 <= limits.dpi.1,
                "{} 的 DPI 范围非法",
                p.model
            );
            assert!(!limits.polling_hz.is_empty(), "{} 没有回报率选项", p.model);
            for &hz in limits.polling_hz {
                assert!(
                    [125, 250, 500, 1000].contains(&hz),
                    "{} 的 {hz} Hz 不在已发包回归的 125–1000 Hz 范围",
                    p.model
                );
                // 现有两个协议都用整数毫秒编码；注册项必须能无损下发。
                assert!(
                    crate::driver::interval_ms_from_hz(hz).is_some(),
                    "{} 的 {hz} Hz 不能编码成毫秒间隔",
                    p.model
                );
            }
            assert!(
                limits.debounce.0 >= 1 && limits.debounce.0 <= limits.debounce.1,
                "{} 的防抖范围非法",
                p.model
            );
            assert!(
                limits.sleep.0 >= 1 && limits.sleep.0 <= limits.sleep.1,
                "{} 的休眠范围非法",
                p.model
            );
            assert!(limits.lod.0 <= limits.lod.1, "{} 的 LOD 范围非法", p.model);
            if let Some((lo, hi)) = limits.lod_recommended {
                assert!(
                    limits.lod.0 <= lo && lo <= hi && hi <= limits.lod.1,
                    "{} 的推荐 LOD 超出可写范围",
                    p.model
                );
            }
        }
    }

    /// 注册项引用布局时必须自洽：Rapoo 布局要认这条 VID/PID，否则驱动打开
    /// 后会立刻以“布局不匹配”拒绝；HID++ 布局的扇区/档位偏移要落在扇区内。
    #[test]
    fn protocol_layouts_match_their_entries() {
        for p in PROFILES {
            let Some(spec) = p.driver else { continue };
            match spec.protocol {
                Protocol::Rapoo(layout) => {
                    assert!(
                        layout.supports(p.vid, p.pid),
                        "{} 引用的布局不认这条 VID/PID",
                        p.model
                    );
                    assert_eq!(layout.model, p.model, "布局型号与注册项不一致");
                }
                Protocol::Hidpp(Some(layout)) => {
                    assert!(!layout.name_contains.is_empty());
                    assert!(
                        layout.stages >= 1 && layout.stages <= 8,
                        "{} 的档位数越界",
                        p.model
                    );
                    assert!(
                        layout.dpi_at + layout.stages * 2 <= layout.sector_len,
                        "{} 的 DPI 表超出扇区",
                        p.model
                    );
                    assert!(
                        layout.tail_read_at < layout.sector_len
                            && layout.tail_read_at + layout.read_chunk >= layout.sector_len,
                        "{} 的尾读规则覆盖不到扇区末尾",
                        p.model
                    );
                    assert!(
                        layout.read_chunk > 0 && layout.write_chunk > 0,
                        "{} 的分块大小为 0",
                        p.model
                    );
                }
                Protocol::Hidpp(None) => {}
            }
        }
    }

    /// 每条注册项都要能追溯到证据：没有资料来源的条目不能进表；带驱动的
    /// 条目至少要有读取验证记录。
    #[test]
    fn every_entry_cites_its_evidence() {
        for p in PROFILES {
            assert!(!p.source.is_empty(), "{} 没有资料来源", p.model);
            if p.driver.is_some() {
                assert_ne!(
                    p.evidence,
                    Verification::Identified,
                    "{} 带驱动但只有识别记录",
                    p.model
                );
            }
        }
    }
}
