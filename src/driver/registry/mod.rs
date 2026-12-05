//! 型号注册表：数据在 [`devices.toml`](devices.toml)，本模块只负责解析、校验
//! 和查询。
//!
//! 把"哪些 VID/PID 支持、允许什么范围、证据在哪"从代码搬到数据，是为了让
//! 新增同协议型号只改一处配置就能评审——不用读 Rust，也不用碰驱动。协议布局
//! （寄存器地址、报文格式）仍在 `driver::rapoo` / `driver::hidpp` 里，数据文件
//! 只按名字引用它们。
//!
//! 数据在编译期嵌入（`include_str!`），解析一次后泄漏成 `&'static`，因此上层
//! 的 `&'static DeviceProfile` 签名不用跟着改。校验失败会在首次查询时 panic
//! 并指出是哪一条——内置数据坏了属于构建缺陷，单元测试会先拦住。

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde::Deserialize;

use super::{hidpp, rapoo, DeviceType, DriverSpec, Limits, LodScale, Protocol};

/// 数据文件格式版本。改字段含义时递增，并在这里明确拒绝旧版本。
const SCHEMA: u32 = 1;

/// 编译期嵌入的注册表；改这里也要同步 `docs/devices.md`。
const DEVICES_TOML: &str = include_str!("devices.toml");

/// 一条型号/模式达到的验证等级（执行方案 §6）。
///
/// 允许写入哪些字段由布局和能力位决定；这里记录该条目整体达到的最高等级，
/// 逐功能的证据见 `docs/devices.md`。条目达到更高等级（读取/写入/持久化）
/// 时在这里补上对应变体，没有条目使用的等级不预置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    /// 已识别：有实机元数据与准确匹配；参数只读或未知。
    Identified,
    /// 协议来自其他开源项目或厂商资料，本机没有真机验证。
    ///
    /// 这类条目允许读取：电量、当前 DPI 等在协议层是通用的，读错了只是
    /// 数字不对。写入一律关闭——未验证的布局写到用户设备上，可能静默改掉
    /// 他原来的档位或传感器参数，代价远大于收益。
    Imported,
    /// 持久化已验证：按协议完成保存，断电/重连后值仍正确。
    PersistVerified,
}

impl Verification {
    /// 诊断报告里的稳定代码；完整等级与证据见 `docs/devices.md`。
    pub fn label(self) -> &'static str {
        match self {
            Self::Identified => "identified",
            Self::Imported => "imported",
            Self::PersistVerified => "persist_verified",
        }
    }

    /// 该等级是否允许向设备写入。只有完成真机写入与持久化验证的条目才算。
    pub fn allows_writes(self) -> bool {
        matches!(self, Self::PersistVerified)
    }

    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "identified" => Ok(Self::Identified),
            "imported" => Ok(Self::Imported),
            "persist_verified" => Ok(Self::PersistVerified),
            other => Err(format!(
                "未知的 evidence {other:?}；可用：identified / imported / persist_verified"
            )),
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

/// 厂商级回退：不声明具体型号，只声明"这个厂商的未登记设备可以按某个协议
/// 尝试只读访问"。
///
/// 与 [`DeviceProfile`] 分开，是因为它不该参与 `identity()`：未登记设备的
/// 品牌与型号来自设备自报的产品串，用回退条目覆盖等于告诉用户一个假型号。
/// 回退只负责"用哪个协议去读"，读到什么由 feature discovery 现场决定。
#[derive(Clone, Copy, Debug)]
pub struct VendorFallback {
    pub vid: u16,
    pub spec: DriverSpec,
    pub evidence: Verification,
    /// 为什么只能读；写进设备页，用用户能看懂的话说。
    pub reason: &'static str,
    /// 资料来源：上游项目还是本项目的协议笔记。
    pub source: &'static str,
}

/// 解析后的完整注册表。只初始化一次，之后全部按 `&'static` 借用。
#[derive(Debug)]
struct Registry {
    devices: Vec<DeviceProfile>,
    fallbacks: Vec<VendorFallback>,
}

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        parse(DEVICES_TOML).unwrap_or_else(|e| {
            panic!("内置设备注册表无效：{e}\n数据文件：src/driver/registry/devices.toml")
        })
    })
}

/// 设备总表。识别（`hid::enumerate`）、驱动选择、首页"支持范围"文案都从
/// 这里派生；新增同协议型号只需要在 `devices.toml` 里加一条。
///
/// 顺序就是首页"支持范围"的朗读顺序，新增条目时不要重排已有条目。
pub fn profiles() -> &'static [DeviceProfile] {
    &registry().devices
}

/// 回退表。顺序只影响同厂商多条回退的优先级，目前一厂商一条。
///
/// 只有设备真的暴露出该协议的厂商集合时才会用到它（见 `hid::enumerate_once`）：
/// 表里有条目不代表同厂商的所有设备都会被接管。
pub fn fallbacks() -> &'static [VendorFallback] {
    &registry().fallbacks
}

/// Lookup by VID/PID; `None` for devices outside the table.
///
/// 每条注册项必须有唯一的 VID/PID：`profile()` 返回第一个匹配，
/// 重叠的注册项会让后面的条目永远不可达。
pub fn profile(vid: u16, pid: u16) -> Option<&'static DeviceProfile> {
    profiles().iter().find(|d| d.vid == vid && d.pid == pid)
}

/// 按厂商查回退条目。`None` 表示该厂商没有通用通道，设备只能列身份。
pub fn fallback(vid: u16) -> Option<&'static VendorFallback> {
    fallbacks().iter().find(|f| f.vid == vid)
}

// ---------------------------------------------------------------------------
// 数据文件结构（与 devices.toml 一一对应；`deny_unknown_fields` 让拼错的键
// 直接报错，而不是被静默忽略）
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: u32,
    #[serde(default)]
    device: Vec<DeviceEntry>,
    #[serde(default)]
    fallback: Vec<FallbackEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceEntry {
    vid: u16,
    pid: u16,
    brand: String,
    model: String,
    kind: String,
    #[serde(default)]
    wired: bool,
    protocol: Option<String>,
    layout: Option<String>,
    evidence: String,
    source: String,
    reason: Option<String>,
    limits: Option<LimitsEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FallbackEntry {
    vid: u16,
    protocol: String,
    layout: Option<String>,
    evidence: String,
    source: String,
    reason: String,
    limits: LimitsEntry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsEntry {
    dpi: [u16; 2],
    polling_hz: Vec<u16>,
    debounce: [u8; 2],
    sleep: [u8; 2],
    lod: [u8; 2],
    lod_scale: Option<ScaleEntry>,
    lod_recommended: Option<[u8; 2]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScaleEntry {
    base_tenths: u16,
    step_tenths: u16,
}

// ---------------------------------------------------------------------------
// 解析与校验
// ---------------------------------------------------------------------------

fn parse(text: &str) -> Result<Registry, String> {
    let file: File = toml::from_str(text).map_err(|e| format!("TOML 解析失败：{e}"))?;
    if file.schema != SCHEMA {
        return Err(format!(
            "不支持的 schema {}（本程序只认 {SCHEMA}）",
            file.schema
        ));
    }
    if file.device.is_empty() {
        return Err("没有任何 device 条目".into());
    }

    let mut devices = Vec::with_capacity(file.device.len());
    let mut seen: BTreeSet<(u16, u16)> = BTreeSet::new();
    for (i, entry) in file.device.iter().enumerate() {
        let at = |msg: String| {
            format!(
                "第 {} 条 device（{:04X}:{:04X}）：{msg}",
                i + 1,
                entry.vid,
                entry.pid
            )
        };
        if !seen.insert((entry.vid, entry.pid)) {
            return Err(at("VID:PID 重复".into()));
        }
        devices.push(build_device(entry).map_err(at)?);
    }

    let mut fallbacks = Vec::with_capacity(file.fallback.len());
    let mut seen_vid: BTreeSet<u16> = BTreeSet::new();
    for (i, entry) in file.fallback.iter().enumerate() {
        let at = |msg: String| format!("第 {} 条 fallback（VID {:04X}）：{msg}", i + 1, entry.vid);
        if !seen_vid.insert(entry.vid) {
            return Err(at("同一厂商只能有一条回退".into()));
        }
        fallbacks.push(build_fallback(entry).map_err(at)?);
    }

    Ok(Registry { devices, fallbacks })
}

fn build_device(entry: &DeviceEntry) -> Result<DeviceProfile, String> {
    let evidence = Verification::parse(&entry.evidence)?;
    let kind = device_kind(&entry.kind)?;
    if entry.source.trim().is_empty() {
        return Err("source 不能为空（要能追溯到实测笔记或上游资料）".into());
    }
    if entry.brand.trim().is_empty() || entry.model.trim().is_empty() {
        return Err("brand / model 不能为空".into());
    }
    let reason = entry
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(leak);

    let driver = match (&entry.protocol, &entry.layout) {
        (Some(name), layout) => {
            let protocol = protocol(name, layout.as_deref())?;
            let limits = entry
                .limits
                .as_ref()
                .ok_or("写了 protocol 就必须写 [device.limits]")?
                .build()?;
            Some(DriverSpec {
                protocol,
                limits,
                writable: evidence.allows_writes(),
            })
        }
        (None, None) => None,
        (None, Some(_)) => return Err("没有 protocol 却写了 layout".into()),
    };

    // persist_verified 是“写入并持久化”的最高等级：没有已验证布局就只能改
    // 运行态，无法兑现这个等级，也不该由数据文件单方面开放写入。
    if evidence.allows_writes() {
        let has_layout = matches!(
            driver.map(|spec| spec.protocol),
            Some(Protocol::Rapoo(_)) | Some(Protocol::Hidpp(Some(_)))
        );
        if !has_layout {
            return Err(
                "evidence = persist_verified 必须引用已验证的 layout（hidpp 不能用 none）".into(),
            );
        }
    }

    // 配置域只覆盖鼠标（含承载鼠标的接收器）：键盘拿到驱动就会渲染一个
    // 改不了任何东西的 DPI 页面。
    if driver.is_some() && !matches!(kind, DeviceType::Mouse | DeviceType::Receiver) {
        return Err("带驱动必须是鼠标或接收器；键盘请保持只读".into());
    }
    if driver.is_none() && reason.is_none() {
        return Err("只读设备必须写 reason，说明为什么不能配置".into());
    }
    // 雷柏布局是按型号验证的：PID 不在白名单里就拒绝，避免把 VT1 Pro 的
    // 地址写到另一款鼠标的 EEPROM 上。
    if let Some(spec) = driver {
        if let Protocol::Rapoo(layout) = spec.protocol {
            if !layout.supports(entry.vid, entry.pid) {
                return Err(format!(
                    "布局 {} 不认这条 VID:PID（{:04X}:{:04X}）",
                    layout.model, entry.vid, entry.pid
                ));
            }
            if layout.model != entry.model {
                return Err(format!(
                    "布局型号 {} 与条目型号 {} 不一致",
                    layout.model, entry.model
                ));
            }
        }
    }

    Ok(DeviceProfile {
        vid: entry.vid,
        pid: entry.pid,
        brand: leak(&entry.brand),
        model: leak(&entry.model),
        kind,
        wired: entry.wired,
        driver,
        reason,
        source: leak(&entry.source),
        evidence,
    })
}

fn build_fallback(entry: &FallbackEntry) -> Result<VendorFallback, String> {
    let evidence = Verification::parse(&entry.evidence)?;
    if evidence.allows_writes() {
        return Err("回退条目不能是 persist_verified：它不声明具体型号，谈不到已验证写入".into());
    }
    if entry.source.trim().is_empty() || entry.reason.trim().is_empty() {
        return Err("回退条目必须写 source 和 reason".into());
    }
    Ok(VendorFallback {
        vid: entry.vid,
        spec: DriverSpec {
            protocol: protocol(&entry.protocol, entry.layout.as_deref())?,
            limits: entry.limits.build()?,
            // 未验证型号一律只读：这条是硬边界，不从数据文件读。
            writable: false,
        },
        evidence,
        reason: leak(&entry.reason),
        source: leak(&entry.source),
    })
}

fn device_kind(text: &str) -> Result<DeviceType, String> {
    match text {
        "mouse" => Ok(DeviceType::Mouse),
        "keyboard" => Ok(DeviceType::Keyboard),
        "receiver" => Ok(DeviceType::Receiver),
        other => Err(format!(
            "未知的 kind {other:?}；可用：mouse / keyboard / receiver"
        )),
    }
}

fn protocol(name: &str, layout: Option<&str>) -> Result<Protocol, String> {
    match name {
        "rapoo" => {
            let layout = layout.ok_or("rapoo 必须写 layout（目前只有 vt1-pro）")?;
            Ok(Protocol::Rapoo(rapoo_layout(layout)?))
        }
        "hidpp" => match layout {
            // `none` = 不套用型号布局，能力由设备自报的特性号决定。
            None | Some("none") => Ok(Protocol::Hidpp(None)),
            Some(name) => Ok(Protocol::Hidpp(Some(hidpp_layout(name)?))),
        },
        other => Err(format!("未知的 protocol {other:?}；可用：rapoo / hidpp")),
    }
}

fn rapoo_layout(name: &str) -> Result<&'static rapoo::RapooLayout, String> {
    match name {
        "vt1-pro" => Ok(&rapoo::VT1_PRO),
        other => Err(format!("未知的雷柏布局 {other:?}；可用：vt1-pro")),
    }
}

fn hidpp_layout(name: &str) -> Result<&'static hidpp::HidppLayout, String> {
    match name {
        "g304" => Ok(&hidpp::G304),
        other => Err(format!("未知的 HID++ 布局 {other:?}；可用：g304 / none")),
    }
}

impl LimitsEntry {
    fn build(&self) -> Result<Limits, String> {
        let [dpi_lo, dpi_hi] = self.dpi;
        if dpi_lo == 0 || dpi_lo > dpi_hi {
            return Err(format!("dpi 区间非法：{dpi_lo}–{dpi_hi}"));
        }
        if self.polling_hz.is_empty() {
            return Err("polling_hz 不能为空".into());
        }
        for &hz in &self.polling_hz {
            if !(125..=1000).contains(&hz) {
                return Err(format!("{hz} Hz 不在已发包回归的 125–1000 Hz 范围"));
            }
            // 两个协议都用整数毫秒编码；2000 Hz 以上无法无损下发。
            if crate::driver::interval_ms_from_hz(hz).is_none() {
                return Err(format!("{hz} Hz 不能编码成毫秒间隔"));
            }
        }
        let ordered = |name: &str, [lo, hi]: [u8; 2]| -> Result<(u8, u8), String> {
            if lo == 0 || lo > hi {
                return Err(format!("{name} 区间非法：{lo}–{hi}"));
            }
            Ok((lo, hi))
        };
        let debounce = ordered("debounce", self.debounce)?;
        let sleep = ordered("sleep", self.sleep)?;
        let lod = ordered("lod", self.lod)?;
        let lod_recommended = match self.lod_recommended {
            Some([lo, hi]) => {
                if lo < lod.0 || hi > lod.1 || lo > hi {
                    return Err(format!(
                        "推荐 LOD {lo}–{hi} 超出可写范围 {}–{}",
                        lod.0, lod.1
                    ));
                }
                Some((lo, hi))
            }
            None => None,
        };
        let lod_scale = match &self.lod_scale {
            Some(s) => LodScale {
                base_tenths: s.base_tenths,
                step_tenths: s.step_tenths,
            },
            None => LodScale::UNKNOWN,
        };
        Ok(Limits {
            dpi: (dpi_lo, dpi_hi),
            polling_hz: leak_hz(&self.polling_hz),
            debounce,
            sleep,
            lod,
            lod_scale,
            lod_recommended,
        })
    }
}

/// 数据文件里的字符串活到进程结束：注册表只解析一次，泄漏量是固定的几百
/// 字节，换来上层不用改 `&'static str` 签名。
fn leak(s: &str) -> &'static str {
    Box::leak(s.to_owned().into_boxed_str())
}

fn leak_hz(hz: &[u16]) -> &'static [u16] {
    Box::leak(hz.to_vec().into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{hidpp, Kind};

    /// 内置数据必须能解析；已知条目的相对顺序不能变（首页支持文案按它生成），
    /// 但允许在任意位置追加合法型号，新增设备不应因此让测试失败。
    #[test]
    fn embedded_data_parses_and_keeps_known_order() {
        let all: Vec<(u16, u16)> = profiles().iter().map(|p| (p.vid, p.pid)).collect();
        assert!(!all.is_empty(), "至少要有内置型号");
        let mut seen = std::collections::BTreeSet::new();
        for &id in &all {
            assert!(seen.insert(id), "VID:PID 重复：{:04X}:{:04X}", id.0, id.1);
        }

        let mut cursor = 0;
        for known in [
            (0x24AE, 0x1214),
            (0x24AE, 0x4414),
            (0x046D, 0xC53F),
            (0x3554, 0xFA09),
            (0x25A7, 0xFA70),
            (0x258A, 0x010C),
        ] {
            let found = all[cursor..]
                .iter()
                .position(|&id| id == known)
                .unwrap_or_else(|| panic!("已知型号 {:04X}:{:04X} 缺失或被重排", known.0, known.1));
            cursor += found + 1;
        }
        assert_eq!(fallbacks().len(), 1);
    }

    /// 型号差异全部来自数据：协议、布局、范围都能从同一处查到。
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

    /// 配置域目前只覆盖鼠标：带驱动的 profile 只能是鼠标或以接收器身份
    /// 承载鼠标的设备；键盘必须保持只读并说明原因。
    #[test]
    fn keyboard_profiles_stay_read_only() {
        for p in profiles() {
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
        assert_eq!(
            wired.driver.map(|s| s.limits),
            wireless.driver.map(|s| s.limits)
        );
    }

    /// 每条注册项都要能追溯到证据：没有资料来源的条目不能进表。
    #[test]
    fn every_entry_cites_its_evidence() {
        for p in profiles() {
            assert!(!p.source.is_empty(), "{} 没有资料来源", p.model);
        }
        for f in fallbacks() {
            assert!(!f.source.is_empty(), "{:04X} 回退没有资料来源", f.vid);
        }
    }

    /// 回退条目只能读：协议走 HID++ 但不套任何型号布局，能力由设备自报的
    /// 特性号决定。它不进 `profiles()`，因此不会参与身份匹配和支持文案。
    #[test]
    fn generic_fallback_is_read_only() {
        let f = fallback(0x046D).expect("罗技必须有无真机也能用的通用通道");
        assert_eq!(f.spec.protocol, Protocol::Hidpp(None));
        assert_eq!(f.evidence, Verification::Imported);
        assert!(!f.spec.writable, "未验证型号不能开写入");
        assert!(!f.evidence.allows_writes());
        assert!(!f.reason.is_empty(), "只读设备必须说明原因");
        assert!(fallback(0x3554).is_none(), "没有协议资料的厂商不该进回退表");
    }

    /// 写入能力必须与验证等级一致：数据文件不能单独声明可写。
    #[test]
    fn write_policy_follows_verification() {
        for p in profiles() {
            let Some(spec) = p.driver else { continue };
            if spec.writable {
                assert!(
                    matches!(spec.protocol, Protocol::Rapoo(_) | Protocol::Hidpp(Some(_))),
                    "{} 可写但没有已验证布局",
                    p.model
                );
            }
            assert_eq!(
                spec.writable,
                p.evidence.allows_writes(),
                "{} 的写入策略与验证等级不一致",
                p.model
            );
        }
        for f in fallbacks() {
            assert!(!f.spec.writable, "{:04X} 回退必须只读", f.vid);
        }
    }

    /// 被引用的 HID++ 布局必须自洽：扇区偏移落在扇区内，尾读规则覆盖末尾。
    /// 布局是代码常量，数据只能按名字引用，所以这里检查常量本身。
    #[test]
    fn referenced_layouts_are_consistent() {
        for p in profiles() {
            let Some(spec) = p.driver else { continue };
            if let Protocol::Hidpp(Some(layout)) = spec.protocol {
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
        }
    }

    fn parse_one(body: &str) -> Result<Registry, String> {
        parse(&format!("schema = 1\n{body}"))
    }

    fn read_only_entry(vid: u16, pid: u16) -> String {
        format!(
            r#"
[[device]]
vid = 0x{vid:04X}
pid = 0x{pid:04X}
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
reason = "测试用只读条目"
source = "单元测试"
"#
        )
    }

    /// 重复 VID:PID 必须在解析阶段拒绝：`profile()` 只返回第一个匹配，重复
    /// 会让后面的条目永远不可达。
    #[test]
    fn rejects_duplicate_ids() {
        let mut body = read_only_entry(0x1111, 0x2222);
        body.push_str(&read_only_entry(0x1111, 0x2222));
        let err = parse_one(&body).expect_err("重复 ID 必须报错");
        assert!(err.contains("重复"), "{err}");
    }

    /// 布局名写错是社区 PR 最容易犯的错：要报出可用取值，而不是静默降级。
    #[test]
    fn rejects_unknown_layouts() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "rapoo"
layout = "vt2"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
        let err = parse_one(body).expect_err("未知布局必须报错");
        assert!(err.contains("未知的雷柏布局"), "{err}");
        assert!(err.contains("vt1-pro"), "错误信息要给出可用取值：{err}");
    }

    /// 键盘带驱动会渲染出一个改不了任何东西的 DPI 页面：数据层直接拒绝。
    #[test]
    fn rejects_keyboards_with_a_driver() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
protocol = "hidpp"
layout = "none"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
        let err = parse_one(body).expect_err("键盘带驱动必须报错");
        assert!(err.contains("键盘"), "{err}");
    }

    /// 区间倒置、越界的取值范围在加载时就拦下，别等到界面画出负步进。
    #[test]
    fn rejects_invalid_limits() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "none"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [26000, 100]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
        let err = parse_one(body).expect_err("倒置区间必须报错");
        assert!(err.contains("dpi 区间非法"), "{err}");
    }

    /// persist_verified 必须是“写入并持久化”的条目：没有已验证布局时只能改
    /// 运行态，数据文件不能自行开放写入。
    #[test]
    fn writable_profiles_must_reference_a_layout() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "none"
evidence = "persist_verified"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
        let err = parse_one(body).expect_err("可写条目没有布局必须报错");
        assert!(err.contains("persist_verified"), "{err}");
        assert!(err.contains("layout"), "{err}");
    }

    /// 追加合法的只读条目不应改变已有型号，也不该让解析或顺序校验失败。
    #[test]
    fn accepts_an_additional_valid_device() {
        let mut body = read_only_entry(0x1111, 0x2222);
        body.push_str(&read_only_entry(0x3333, 0x4444));
        let registry = parse_one(&body).expect("合法新增条目必须可解析");
        assert_eq!(registry.devices.len(), 2);
        assert_eq!(registry.devices[1].vid, 0x3333);
    }

    /// 键名拼错要被发现：否则 PR 里 `poleing_hz` 会被静默忽略，用户拿到
    /// 一个没有回报率选项的型号。
    #[test]
    fn rejects_unknown_fields() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
reason = "测试"
source = "单元测试"
writabel = true
"#;
        let err = parse_one(body).expect_err("未知字段必须报错");
        assert!(err.contains("unknown field"), "{err}");
    }

    /// 只读条目必须写原因：没有原因的空卡片比不列出来更让人困惑。
    #[test]
    fn rejects_read_only_entries_without_reason() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "K"
kind = "keyboard"
evidence = "identified"
source = "单元测试"
"#;
        let err = parse_one(body).expect_err("只读条目缺 reason 必须报错");
        assert!(err.contains("reason"), "{err}");
    }
}
