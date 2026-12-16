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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

use super::{
    family, hidpp, rapoo, Access, Caps, DeviceType, DriverSpec, Layout, Limits, LodScale, Protocol,
};

/// 数据文件格式版本。改字段含义时递增，并在这里明确拒绝旧版本。
///
/// 2：`caps` 从布局常量搬到 `[device.caps]`；HID++ 布局改为数据。
/// 3：布局改成命名表（`[[rapoo_layout]]` / `[[hidpp_layout]]`），接收器与
///    插线两条注册项引用同一份，雷柏布局也不再是 Rust 常量。
/// 4：运行态 HID++ 布局与上游写入策略独立声明，不提升真机证据等级。
const SCHEMA: u32 = 4;
const HIDPP_PAYLOAD_LEN: usize = 16;

/// 编译期嵌入的注册表；改这里也要同步 `docs/devices.md`。
const DEVICES_TOML: &str = include_str!("devices.toml");

/// 一条型号/模式达到的验证等级（执行方案 §6）。
///
/// 允许写入哪些字段由布局和能力位决定；这里记录该条目整体达到的最高等级，
/// 逐功能的证据见 `docs/devices.md`。上游适配仍标为 Imported，运行态写入
/// 通过独立策略授权；加入注册表不能提升本项目的真机验证等级。
///
/// 五个等级构成一条只能向上走的证据链：识别 → 上游导入 → 读取已验证 →
/// 写入已验证 → 持久化已验证。每上一级都要新的证据，不能靠型号名或同系列
/// 推断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verification {
    /// 已识别：有实机元数据与准确匹配；参数只读或未知。
    Identified,
    /// 协议来自其他开源项目或厂商资料，本机没有真机验证。
    ///
    /// 默认只读；精确型号的运行态功能可单独声明上游写入策略，但不因此
    /// 获得本项目真机验证或板载保存证据。
    Imported,
    /// 读取已验证：真机上核对了字段值（或跨工具对照），写入仍关闭。
    ///
    /// 与 `Imported` 的区别是证据来源：这里的应答来自本机真机，而不是上游
    /// 资料。它只说明"这个字段读得对"，不说明写得进去。
    ReadVerified,
    /// 写入已验证：真机完成单项写入与回读，但**没有**断电/重连证据。
    ///
    /// 开放写入，但不宣称持久化：有些固件收下命令只改运行态，重启后回到
    /// 旧值。界面照常允许改，用户看到的实际效果以设备行为为准。
    WriteVerified,
    /// 持久化已验证：按协议完成保存，断电/重连后值仍正确。
    PersistVerified,
}

impl Verification {
    /// 诊断报告里的稳定代码；完整等级与证据见 `docs/devices.md`。
    ///
    /// 这几个字符串是报告里的对外契约：只允许新增取值，不要重命名已有的。
    pub fn label(self) -> &'static str {
        match self {
            Self::Identified => "identified",
            Self::Imported => "imported",
            Self::ReadVerified => "read_verified",
            Self::WriteVerified => "write_verified",
            Self::PersistVerified => "persist_verified",
        }
    }

    /// 该等级是否允许向设备写入。读取、导入与"只验证了读"的条目都不算。
    pub fn allows_writes(self) -> bool {
        matches!(self, Self::WriteVerified | Self::PersistVerified)
    }

    /// 该等级是否已有断电/重连证据。写入路径据此决定要不要宣称持久化。
    pub fn allows_persistence(self) -> bool {
        matches!(self, Self::PersistVerified)
    }

    /// 注册表里所有可用取值，按证据由弱到强排列。错误信息与文档共用。
    pub const ALL: [&'static str; 5] = [
        "identified",
        "imported",
        "read_verified",
        "write_verified",
        "persist_verified",
    ];

    fn parse(text: &str) -> Result<Self, String> {
        match text {
            "identified" => Ok(Self::Identified),
            "imported" => Ok(Self::Imported),
            "read_verified" => Ok(Self::ReadVerified),
            "write_verified" => Ok(Self::WriteVerified),
            "persist_verified" => Ok(Self::PersistVerified),
            other => Err(format!(
                "未知的 evidence {other:?}；可用：{}",
                Self::ALL.join(" / ")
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
    /// 命名布局：一个型号的接收器与插线两条注册项引用同一份，避免抄两遍。
    #[serde(default, rename = "rapoo_layout")]
    rapoo_layouts: Vec<RapooLayoutEntry>,
    #[serde(default, rename = "hidpp_layout")]
    hidpp_layouts: Vec<HidppLayoutEntry>,
    #[serde(default, rename = "hidpp_runtime_layout")]
    hidpp_runtime_layouts: Vec<HidppRuntimeLayoutEntry>,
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
    /// 布局名；`none` 表示不套用型号布局（只用于 HID++ 的特性发现通道）。
    layout: Option<String>,
    /// 该型号真正暴露的能力块。写了 protocol 就必须写。
    caps: Option<CapsEntry>,
    evidence: String,
    /// 写入授权独立于证据来源；缺省沿用已有真机验证策略。
    write_policy: Option<WritePolicy>,
    source: String,
    reason: Option<String>,
    limits: Option<LimitsEntry>,
}

/// 上游适配只开放运行态命令，不借此开放未经验证的板载布局。
#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WritePolicy {
    UpstreamRuntime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FallbackEntry {
    vid: u16,
    protocol: String,
    layout: Option<String>,
    caps: Option<CapsEntry>,
    evidence: String,
    source: String,
    reason: String,
    limits: LimitsEntry,
}

/// 雷柏的 EEPROM 布局。帧格式与对齐规则在 `driver::rapoo`，这里只有地址。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RapooLayoutEntry {
    name: String,
    poll_addr: u32,
    lod_addr: u32,
    dpi_x_addr: u32,
    dpi_y_addr: u32,
    active_stage_addr: u32,
    debounce_addr: u32,
    flags_offset: usize,
    stage_count_at: usize,
    active_stage_at: usize,
    dpi_read_len: usize,
    max_stages: u8,
    battery_link_flags: Vec<u8>,
    write_ack: u8,
    commit_ack: u8,
    debounce_press_at: usize,
    debounce_release_at: usize,
    sleep_at: usize,
    line_flag: u8,
    wave_flag: u8,
}

/// HID++ 板载 profile 的扇区结构。逐项都是纯数字：新增型号不需要写 Rust。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HidppLayoutEntry {
    name: String,
    /// 设备自报名字里必须包含的片段；省略表示不设门槛。
    name_contains: Option<String>,
    sector_len: usize,
    tail_read_at: usize,
    tail_overlap: usize,
    read_chunk: usize,
    write_chunk: usize,
    report_rate_at: usize,
    default_index_at: usize,
    dpi_at: usize,
    stages: usize,
    #[serde(default)]
    zeroed_reply_swid: bool,
}

/// 运行态布局只记录型号身份，不包含板载扇区地址。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HidppRuntimeLayoutEntry {
    name: String,
    name_contains: String,
    /// 接收器只对该无线逻辑身份开放运行态写入；缺省为有线模式。
    wireless_pid: Option<u16>,
    /// 配对鼠标在设备信息里声明的 USB 型号，不是接收器的 USB PID。
    usb_pid: Option<u16>,
}

/// 能力位的数据写法：只认 `"r"` / `"rw"`，缺省表示没有这项能力。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapsEntry {
    dpi: Option<String>,
    dpi_stages: Option<String>,
    polling: Option<String>,
    lod: Option<String>,
    motion_sync: Option<String>,
    line_corr: Option<String>,
    wave_corr: Option<String>,
    debounce_press: Option<String>,
    debounce_release: Option<String>,
    sleep: Option<String>,
    battery: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsEntry {
    /// 与 caps 对应：字段可以省略，但 `caps` 声明了可写就**必须**给范围。
    /// 省略只对"这个型号没有这项能力"成立，见 [`LimitsEntry::build`]。
    dpi: Option<[u16; 2]>,
    polling_hz: Option<Vec<u16>>,
    debounce: Option<[u8; 2]>,
    sleep: Option<[u8; 2]>,
    lod: Option<[u8; 2]>,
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

    // 布局先建、再给设备引用：同一型号的接收器与插线共用一份，改地址只改一处。
    let mut layouts: BTreeMap<&str, Layout> = BTreeMap::new();
    for (i, entry) in file.rapoo_layouts.iter().enumerate() {
        let name = entry.name.trim();
        if name.is_empty() {
            return Err(format!("第 {} 条 rapoo_layout：name 不能为空", i + 1));
        }
        let built = rapoo_layout(entry).map_err(|e| format!("rapoo_layout {name:?}：{e}"))?;
        if layouts.insert(name, Layout::Rapoo(built)).is_some() {
            return Err(format!("布局名 {name:?} 重复"));
        }
    }
    for (i, entry) in file.hidpp_layouts.iter().enumerate() {
        let name = entry.name.trim();
        if name.is_empty() {
            return Err(format!("第 {} 条 hidpp_layout：name 不能为空", i + 1));
        }
        let built = hidpp_layout(entry).map_err(|e| format!("hidpp_layout {name:?}：{e}"))?;
        if layouts.insert(name, Layout::Hidpp(Some(built))).is_some() {
            return Err(format!("布局名 {name:?} 重复"));
        }
    }
    for (i, entry) in file.hidpp_runtime_layouts.iter().enumerate() {
        let name = entry.name.trim();
        if name.is_empty() || entry.name_contains.trim().is_empty() {
            return Err(format!(
                "第 {} 条 hidpp_runtime_layout：name / name_contains 不能为空",
                i + 1
            ));
        }
        if entry.wireless_pid == Some(0) {
            return Err(format!(
                "hidpp_runtime_layout {name:?}：wireless_pid 不能为 0"
            ));
        }
        if entry.usb_pid == Some(0) {
            return Err(format!("hidpp_runtime_layout {name:?}：usb_pid 不能为 0"));
        }
        let built = Box::leak(Box::new(hidpp::runtime::RuntimeLayout {
            name: leak(name),
            name_contains: leak(&entry.name_contains.trim().to_ascii_lowercase()),
            wireless_pid: entry.wireless_pid,
            usb_pid: entry.usb_pid,
        }));
        if layouts.insert(name, Layout::HidppRuntime(built)).is_some() {
            return Err(format!("布局名 {name:?} 重复"));
        }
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
        devices.push(build_device(entry, &layouts).map_err(at)?);
    }

    let mut fallbacks = Vec::with_capacity(file.fallback.len());
    let mut seen_vid: BTreeSet<u16> = BTreeSet::new();
    for (i, entry) in file.fallback.iter().enumerate() {
        let at = |msg: String| format!("第 {} 条 fallback（VID {:04X}）：{msg}", i + 1, entry.vid);
        if !seen_vid.insert(entry.vid) {
            return Err(at("同一厂商只能有一条回退".into()));
        }
        fallbacks.push(build_fallback(entry, &layouts).map_err(at)?);
    }

    Ok(Registry { devices, fallbacks })
}

fn build_device(
    entry: &DeviceEntry,
    layouts: &BTreeMap<&str, Layout>,
) -> Result<DeviceProfile, String> {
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

    let driver = match &entry.protocol {
        Some(name) => {
            let protocol = resolve_layout(name, entry.layout.as_deref(), layouts)?;
            // caps 先于 limits：范围是否可省略由能力位决定。
            let caps = entry
                .caps
                .as_ref()
                .ok_or("写了 protocol 就必须写 [device.caps]")?
                .build()?;
            let upstream_runtime = permits_upstream_runtime(entry, evidence, kind, protocol, caps)?;
            let writable = evidence.allows_writes() || upstream_runtime;
            check_caps_usable(caps, evidence, writable)?;
            let limits = entry
                .limits
                .as_ref()
                .ok_or("写了 protocol 就必须写 [device.limits]")?
                .build(caps)?;
            Some(DriverSpec {
                protocol,
                limits,
                caps,
                writable,
            })
        }
        None => {
            if entry.layout.is_some() || entry.caps.is_some() || entry.write_policy.is_some() {
                return Err("没有 protocol 却写了 layout / caps / write_policy".into());
            }
            None
        }
    };

    // persist_verified 是“写入并持久化”的最高等级：没有已验证布局就只能改
    // 运行态，无法兑现这个等级，也不该由数据文件单方面开放写入。
    if evidence.allows_writes() {
        let has_layout = matches!(
            driver.map(|spec| spec.protocol.layout()),
            Some(Layout::Rapoo(_)) | Some(Layout::Hidpp(Some(_)))
        );
        if !has_layout {
            return Err(format!(
                "evidence = {} 表示可以写入，必须引用已验证的布局（hidpp 不能用 none）",
                evidence.label()
            ));
        }
        // 可写 HID++ 布局必须限定具体型号，不能仅凭接收器通用身份开放写入。
        if let Some(spec) = driver {
            if let Layout::Hidpp(Some(layout)) = spec.protocol.layout() {
                if layout.name_contains.trim().is_empty() {
                    return Err(
                        "可写 HID++ 布局必须提供非空 name_contains，不能仅凭接收器身份开放写入"
                            .into(),
                    );
                }
            }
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

/// 限定上游授权的身份与命令范围，避免它成为板载写入或通用回退的旁路。
fn permits_upstream_runtime(
    entry: &DeviceEntry,
    evidence: Verification,
    kind: DeviceType,
    protocol: Protocol,
    caps: Caps,
) -> Result<bool, String> {
    if entry.write_policy != Some(WritePolicy::UpstreamRuntime) {
        return Ok(false);
    }
    if evidence != Verification::Imported {
        return Err("upstream_runtime 必须保留 evidence = imported，不代表本项目真机验证".into());
    }
    let Layout::HidppRuntime(layout) = protocol.layout() else {
        return Err(
            "upstream_runtime 必须引用 hidpp_runtime_layout，不能使用板载或通用布局".into(),
        );
    };
    if entry.vid == 0 || entry.pid == 0 {
        return Err("upstream_runtime 必须明确 VID:PID".into());
    }
    let bound_transport = match layout.wireless_pid {
        None => kind == DeviceType::Mouse && entry.wired,
        Some(_) => kind == DeviceType::Receiver && !entry.wired,
    };
    if !bound_transport {
        return Err("upstream_runtime 只允许有线鼠标，或绑定无线逻辑身份的接收器".into());
    }
    if !entry.source.contains("https://") {
        return Err("upstream_runtime 的 source 必须包含可追溯的 HTTPS 上游链接".into());
    }
    let permitted = Caps {
        dpi: caps.dpi,
        polling: caps.polling,
        battery: caps.battery,
        ..Caps::default()
    };
    if caps != permitted || caps.battery.write {
        return Err(
            "upstream_runtime 只允许 DPI / 回报率调整和电量读取，不允许档位或传感器设置".into(),
        );
    }
    Ok(true)
}

fn build_fallback(
    entry: &FallbackEntry,
    layouts: &BTreeMap<&str, Layout>,
) -> Result<VendorFallback, String> {
    let evidence = Verification::parse(&entry.evidence)?;
    if evidence.allows_writes() {
        return Err(format!(
            "回退条目不能是 {}：它不声明具体型号，谈不到已验证写入",
            evidence.label()
        ));
    }
    if entry.source.trim().is_empty() || entry.reason.trim().is_empty() {
        return Err("回退条目必须写 source 和 reason".into());
    }
    let caps = entry
        .caps
        .as_ref()
        .ok_or("回退条目必须写 [fallback.caps]（只读）")?
        .build()?;
    // 回退不声明型号，写入一律关闭：数据文件不能单方面给未验证设备开写。
    // 读位也要写清楚，否则界面会显示一个读不到的空卡片。
    if has_write(caps) {
        return Err("回退条目不能声明写入能力（caps 只能写 \"r\"）".into());
    }
    if !caps.has_any_read() {
        return Err("回退条目的 caps 至少要有一项可读，否则这条回退没有意义".into());
    }
    let protocol = resolve_layout(&entry.protocol, entry.layout.as_deref(), layouts)?;
    if matches!(protocol.layout(), Layout::HidppRuntime(_)) {
        return Err("回退条目不能引用运行态型号布局；未登记设备必须保持通用只读".into());
    }
    Ok(VendorFallback {
        vid: entry.vid,
        spec: DriverSpec {
            protocol,
            limits: entry.limits.build(caps)?,
            caps,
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

/// 把注册表里的 `protocol` + `layout` 解析成驱动入口。
///
/// 布局按名字从数据文件查：`none` 表示不套用型号布局（HID++ 仍可用特性
/// 发现改当前 DPI，但不碰板载配置）。协议与布局族必须对得上，否则把雷柏
/// 的寄存器地址当成 HID++ 扇区用，两边都不会报错，只是全部读到垃圾。
fn resolve_layout(
    protocol: &str,
    layout: Option<&str>,
    layouts: &BTreeMap<&str, Layout>,
) -> Result<Protocol, String> {
    let family = family(protocol).ok_or_else(|| {
        format!(
            "未知的 protocol {protocol:?}；可用：{}（见 driver::FAMILIES）",
            super::FAMILIES
                .iter()
                .map(|f| f.name)
                .collect::<Vec<_>>()
                .join(" / ")
        )
    })?;
    let name = layout.map(str::trim).filter(|n| !n.is_empty());
    let layout = match name {
        None | Some("none") => family.layout_none.ok_or_else(|| {
            format!("protocol = {protocol:?} 必须写 layout，引用数据文件里的布局名")
        })?,
        Some(name) => {
            let found = *layouts.get(name).ok_or_else(|| {
                format!("布局 {name:?} 不存在；先写一条 [[rapoo_layout]]、[[hidpp_layout]] 或 [[hidpp_runtime_layout]]")
            })?;
            if found.family() != family.name {
                return Err(format!(
                    "布局 {name:?} 属于 {} 协议，与这里的 protocol = {protocol:?} 不一致",
                    found.family()
                ));
            }
            found
        }
    };
    Protocol::new(family, layout)
}

/// 雷柏布局：只校验下标不越界、标志位落在 4 字节块内。
///
/// 地址本身是实测出来的，代码无法判断"这个地址是不是 DPI"；这里能挡住的
/// 是会让采集线程 panic 的越界下标。
fn rapoo_layout(entry: &RapooLayoutEntry) -> Result<&'static rapoo::RapooLayout, String> {
    if entry.dpi_read_len == 0 {
        return Err("dpi_read_len 不能为 0".into());
    }
    if entry.stage_count_at >= entry.dpi_read_len || entry.active_stage_at >= entry.dpi_read_len {
        return Err(format!(
            "stage_count_at {} / active_stage_at {} 超出 dpi_read_len {}",
            entry.stage_count_at, entry.active_stage_at, entry.dpi_read_len
        ));
    }
    if entry.max_stages == 0 || entry.max_stages as usize * 2 > entry.dpi_read_len {
        return Err(format!(
            "max_stages {} 与 dpi_read_len {} 不匹配（每档 2 字节）",
            entry.max_stages, entry.dpi_read_len
        ));
    }
    for (field, value) in [
        ("flags_offset", entry.flags_offset),
        ("debounce_press_at", entry.debounce_press_at),
        ("debounce_release_at", entry.debounce_release_at),
        ("sleep_at", entry.sleep_at),
    ] {
        if value >= 4 {
            return Err(format!("{field} 必须落在 4 字节块内：{value}"));
        }
    }
    if entry.battery_link_flags.is_empty() {
        return Err("battery_link_flags 不能为空（否则电量永远读不出来）".into());
    }
    Ok(Box::leak(Box::new(rapoo::RapooLayout {
        name: leak(entry.name.trim()),
        poll_addr: entry.poll_addr,
        lod_addr: entry.lod_addr,
        dpi_x_addr: entry.dpi_x_addr,
        dpi_y_addr: entry.dpi_y_addr,
        active_stage_addr: entry.active_stage_addr,
        debounce_addr: entry.debounce_addr,
        flags_offset: entry.flags_offset,
        stage_count_at: entry.stage_count_at,
        active_stage_at: entry.active_stage_at,
        dpi_read_len: entry.dpi_read_len,
        max_stages: entry.max_stages,
        battery_link_flags: Box::leak(entry.battery_link_flags.clone().into_boxed_slice()),
        write_ack: entry.write_ack,
        commit_ack: entry.commit_ack,
        debounce_press_at: entry.debounce_press_at,
        debounce_release_at: entry.debounce_release_at,
        sleep_at: entry.sleep_at,
        line_flag: entry.line_flag,
        wave_flag: entry.wave_flag,
    })))
}

/// 把 `[[hidpp_layout]]` 的数值校验后变成驱动用的布局。
///
/// 校验在这里做而不是在单测里：数据文件是社区 PR 的主要入口，坏数据必须
/// 在加载时指到具体字段，而不是等采集线程读到越界下标才 panic。
fn hidpp_layout(entry: &HidppLayoutEntry) -> Result<&'static hidpp::HidppLayout, String> {
    if entry.sector_len < 4 {
        return Err(format!("sector_len 太小：{}（至少 4）", entry.sector_len));
    }
    if entry.sector_len > u16::MAX as usize {
        return Err("sector_len 超出 HID++ 的 16 位扇区长度".into());
    }
    if entry.read_chunk != HIDPP_PAYLOAD_LEN {
        return Err(format!(
            "read_chunk 必须为 {HIDPP_PAYLOAD_LEN}（当前 HID++ 长报文载荷）"
        ));
    }
    if entry.write_chunk != HIDPP_PAYLOAD_LEN {
        return Err(format!(
            "write_chunk 必须为 {HIDPP_PAYLOAD_LEN}，仅最后一块允许不足载荷长度"
        ));
    }
    if entry.stages == 0 {
        return Err("stages 不能为 0".into());
    }
    if entry.stages > u8::MAX as usize {
        return Err("stages 超出配置命令与快照的 8 位档位范围".into());
    }
    let dpi_end = entry
        .stages
        .checked_mul(2)
        .and_then(|len| entry.dpi_at.checked_add(len))
        .ok_or("DPI 表越界：dpi_at / stages 计算溢出")?;
    if dpi_end > entry.sector_len {
        return Err(format!(
            "DPI 表越界：dpi_at {} + {} 档 × 2 > sector_len {}",
            entry.dpi_at, entry.stages, entry.sector_len
        ));
    }
    for (field, value) in [
        ("tail_read_at", entry.tail_read_at),
        ("report_rate_at", entry.report_rate_at),
        ("default_index_at", entry.default_index_at),
    ] {
        if value >= entry.sector_len {
            return Err(format!("{field} 超出扇区：{value} ≥ {}", entry.sector_len));
        }
    }
    if entry.tail_overlap >= HIDPP_PAYLOAD_LEN {
        return Err("tail_overlap 必须小于 HID++ 载荷长度 16".into());
    }
    let tail_end = entry
        .tail_read_at
        .checked_add(HIDPP_PAYLOAD_LEN)
        .ok_or("tail_read_at 计算溢出")?;
    if tail_end != entry.sector_len {
        return Err(format!(
            "尾读必须恰好覆盖扇区末尾：tail_read_at {} + 16 != sector_len {}",
            entry.tail_read_at, entry.sector_len
        ));
    }
    // 头部不含尾地址；尾读只丢弃确实重复的字节，避免拼接出错位的配置扇区。
    let head_end = entry
        .tail_read_at
        .checked_add(HIDPP_PAYLOAD_LEN - 1)
        .map(|end| end / HIDPP_PAYLOAD_LEN)
        .and_then(|count| count.checked_mul(HIDPP_PAYLOAD_LEN))
        .ok_or("tail_read_at 头部覆盖长度计算溢出")?;
    if entry.tail_overlap != head_end - entry.tail_read_at {
        return Err("tail_overlap 与头部实际重叠长度不一致".into());
    }
    let assembled_len = head_end
        .checked_add(HIDPP_PAYLOAD_LEN - entry.tail_overlap)
        .ok_or("扇区拼接长度计算溢出")?;
    if assembled_len != entry.sector_len {
        return Err("扇区拼接长度与 sector_len 不一致".into());
    }
    Ok(Box::leak(Box::new(hidpp::HidppLayout {
        name_contains: leak(entry.name_contains.as_deref().map(str::trim).unwrap_or("")),
        sector_len: entry.sector_len,
        tail_read_at: entry.tail_read_at,
        tail_overlap: entry.tail_overlap,
        read_chunk: entry.read_chunk,
        write_chunk: entry.write_chunk,
        report_rate_at: entry.report_rate_at,
        default_index_at: entry.default_index_at,
        dpi_at: entry.dpi_at,
        stages: entry.stages,
        zeroed_reply_swid: entry.zeroed_reply_swid,
    })))
}

impl CapsEntry {
    fn build(&self) -> Result<Caps, String> {
        fn access(field: &str, raw: Option<&String>) -> Result<Access, String> {
            match raw.map(|s| s.trim()) {
                None | Some("none") => Ok(Access::NONE),
                Some("r") => Ok(Access::READ_ONLY),
                Some("rw") => Ok(Access::READ_WRITE),
                Some(other) => Err(format!(
                    "caps.{field} 的取值 {other:?} 无效；可用：\"r\" / \"rw\"（不写表示没有这项能力）"
                )),
            }
        }
        let access = |field: &str, raw: Option<&String>| access(field, raw);
        Ok(Caps {
            dpi: access("dpi", self.dpi.as_ref())?,
            dpi_stages: access("dpi_stages", self.dpi_stages.as_ref())?,
            polling: access("polling", self.polling.as_ref())?,
            lod: access("lod", self.lod.as_ref())?,
            motion_sync: access("motion_sync", self.motion_sync.as_ref())?,
            line_corr: access("line_corr", self.line_corr.as_ref())?,
            wave_corr: access("wave_corr", self.wave_corr.as_ref())?,
            debounce_press: access("debounce_press", self.debounce_press.as_ref())?,
            debounce_release: access("debounce_release", self.debounce_release.as_ref())?,
            sleep: access("sleep", self.sleep.as_ref())?,
            battery: access("battery", self.battery.as_ref())?,
        })
    }
}

/// 能力集里是否有任何一项可写。
fn has_write(caps: Caps) -> bool {
    [
        caps.dpi,
        caps.dpi_stages,
        caps.polling,
        caps.lod,
        caps.motion_sync,
        caps.line_corr,
        caps.wave_corr,
        caps.debounce_press,
        caps.debounce_release,
        caps.sleep,
        caps.battery,
    ]
    .iter()
    .any(|a| a.write)
}

/// 能力位必须与有效写入授权一致：数据文件不能只靠 `caps` 单方面开放写入，
/// 也不能声称"读取已验证"却一项都读不出来。
fn check_caps_usable(caps: Caps, evidence: Verification, writable: bool) -> Result<(), String> {
    if !caps.has_any_read() {
        return Err(
            "caps 里没有任何可读项（\"r\" 或 \"rw\"）；带驱动的条目至少要能读出一样东西".into(),
        );
    }
    if has_write(caps) && !writable {
        return Err(format!(
            "caps 声明了写入（\"rw\"），但 evidence = {} 不允许写入；\
             未验证型号请把可写项改成 \"r\"",
            evidence.label()
        ));
    }
    if !has_write(caps) && writable {
        return Err(format!(
            "evidence = {} 或写入策略允许修改，但 caps 里没有任何 \"rw\"；\
             至少一项能力要声明写入",
            evidence.label()
        ));
    }
    Ok(())
}

impl LimitsEntry {
    /// 把数据文件里的范围变成驱动/界面用的 [`Limits`]。
    ///
    /// 每一项都可以省略，但省略只对"这个型号没有对应能力"成立：`caps` 里
    /// 开了可写就必须给范围，否则界面会拿到一个 0–0 的滑块，驱动器也会把
    /// 用户的值夹成 0。省略的项在 [`Limits`] 里是 `(0, 0)` / 空列表，只有
    /// caps 未开放写入时才会走到这个值。
    ///
    /// 反过来（给了范围但 caps 没有这项能力）只是死数据，不报错：回退条目
    /// 就带着一份完整范围作初始化参数，界面上不会因此多出控件。
    fn build(&self, caps: Caps) -> Result<Limits, String> {
        let missing = |field: &str, why: &str| {
            Err(format!(
                "caps 声明了{why}，但 [device.limits] 没有写 {field}；\
                 只有不支持的能力才可以省略"
            ))
        };
        let dpi = match self.dpi {
            Some([lo, hi]) => {
                if lo == 0 || lo > hi {
                    return Err(format!("dpi 区间非法：{lo}–{hi}"));
                }
                (lo, hi)
            }
            None if caps.dpi.write => return missing("dpi", " dpi"),
            None => (0, 0),
        };
        let polling_hz = match &self.polling_hz {
            Some(hz) => {
                if hz.is_empty() {
                    return Err("polling_hz 不能为空；不支持回报率就整项省略".into());
                }
                for &hz in hz {
                    if !(125..=1000).contains(&hz) {
                        return Err(format!("{hz} Hz 不在已发包回归的 125–1000 Hz 范围"));
                    }
                    // 两个协议都用整数毫秒编码；2000 Hz 以上无法无损下发。
                    if crate::driver::interval_ms_from_hz(hz).is_none() {
                        return Err(format!("{hz} Hz 不能编码成毫秒间隔"));
                    }
                }
                leak_hz(hz)
            }
            None if caps.polling.write => return missing("polling_hz", "回报率"),
            None => &[],
        };
        let ordered =
            |name: &str, value: Option<[u8; 2]>, used: bool| -> Result<(u8, u8), String> {
                match value {
                    Some([lo, hi]) => {
                        if lo == 0 || lo > hi {
                            return Err(format!("{name} 区间非法：{lo}–{hi}"));
                        }
                        Ok((lo, hi))
                    }
                    None if used => Err(format!(
                        "caps 声明了 {name}，但 [device.limits] 没有写 {name}；\
                     只有不支持的能力才可以省略"
                    )),
                    None => Ok((0, 0)),
                }
            };
        let debounce = ordered(
            "debounce",
            self.debounce,
            caps.debounce_press.write || caps.debounce_release.write,
        )?;
        let sleep = ordered("sleep", self.sleep, caps.sleep.write)?;
        let lod = ordered("lod", self.lod, caps.lod.write)?;
        if lod == (0, 0) && (self.lod_scale.is_some() || self.lod_recommended.is_some()) {
            return Err(
                "lod_scale / lod_recommended 需要连同 lod 范围一起写；没有 lod 时删掉".into(),
            );
        }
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
            dpi,
            polling_hz,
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
    use crate::driver::Layout;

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
        assert_eq!(spec.protocol.name(), "rapoo");
        let Layout::Rapoo(layout) = spec.protocol.layout() else {
            panic!("VT1 Pro 必须带 Rapoo 布局");
        };
        assert_eq!(layout.name, "vt1-pro");
        // 两条注册项（接收器 / 有线）引用的必须是同一份布局。
        let wired = profile(0x24AE, 0x4414).expect("VT1 Pro 有线身份");
        let Layout::Rapoo(wired_layout) = wired.driver.expect("writable").protocol.layout() else {
            panic!("有线身份必须带 Rapoo 布局");
        };
        assert!(std::ptr::eq(layout, wired_layout));
        assert_eq!(layout.poll_addr, 0x0880);
        assert_eq!(layout.max_stages, 7);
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
        let Layout::Hidpp(Some(layout)) = spec.protocol.layout() else {
            panic!("G304 必须有已验证的 HID++ 布局");
        };
        // 布局来自 devices.toml 的 [[hidpp_layout]]，不再是 Rust 常量。
        assert_eq!(layout.sector_len, 255);
        assert_eq!(layout.tail_read_at, 239);
        assert_eq!(layout.tail_overlap, 1);
        assert_eq!(layout.read_chunk, 16);
        assert_eq!(layout.write_chunk, 16);
        assert_eq!(layout.report_rate_at, 0);
        assert_eq!(layout.default_index_at, 1);
        assert_eq!(layout.dpi_at, 3);
        assert_eq!(layout.stages, 5);
        assert!(layout.zeroed_reply_swid);
        assert_eq!(layout.name_contains, "g304");
        // 能力也来自数据：这份固件没有传感器调参。
        assert!(spec.caps.dpi.write);
        assert!(spec.caps.dpi_stages.write);
        assert!(spec.caps.polling.write);
        assert_eq!(spec.caps.lod, Access::NONE);
        assert!(spec.caps.battery.read);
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
        assert!(wired.driver.is_some_and(|s| s.protocol.name() == "rapoo"));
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
        assert_eq!(f.spec.protocol.name(), "hidpp");
        assert_eq!(f.spec.protocol.layout(), Layout::Hidpp(None));
        assert_eq!(f.evidence, Verification::Imported);
        assert!(!f.spec.writable, "未验证型号不能开写入");
        assert!(!f.evidence.allows_writes());
        assert!(!f.reason.is_empty(), "只读设备必须说明原因");
        assert!(fallback(0x3554).is_none(), "没有协议资料的厂商不该进回退表");
    }

    /// 既有写入仍由真机证据开放；上游运行态授权必须保持独立布局与证据标记。
    #[test]
    fn write_policy_follows_verification() {
        for p in profiles() {
            let Some(spec) = p.driver else { continue };
            if let Layout::HidppRuntime(layout) = spec.protocol.layout() {
                assert_eq!(p.evidence, Verification::Imported);
                match layout.wireless_pid {
                    None => assert!(p.wired && p.kind == DeviceType::Mouse),
                    Some(_) => assert!(!p.wired && p.kind == DeviceType::Receiver),
                }
                assert!(spec.writable);
                assert!(!spec.caps.dpi_stages.read);
                assert!(!spec.caps.has_sensor_settings());
                continue;
            }
            if spec.writable {
                assert!(
                    matches!(
                        spec.protocol.layout(),
                        Layout::Rapoo(_) | Layout::Hidpp(Some(_))
                    ),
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

    /// 五档是一条证据链：名字稳定（报告对外契约）、只向上开放写入、只有最高
    /// 一档宣称持久化。`ALL` 与变体必须一一对应，加档时漏改一处就会在这里失败。
    #[test]
    fn verification_levels_form_an_evidence_chain() {
        assert_eq!(Verification::ALL.len(), 5);
        let levels = [
            Verification::Identified,
            Verification::Imported,
            Verification::ReadVerified,
            Verification::WriteVerified,
            Verification::PersistVerified,
        ];
        for (level, label) in levels.iter().zip(Verification::ALL) {
            assert_eq!(level.label(), label, "变体与 ALL 的顺序不一致");
            assert_eq!(Verification::parse(label).unwrap(), *level, "标签往返");
        }
        // 写入只有最后两档开放；持久化只有最后一档。
        assert!(!Verification::Identified.allows_writes());
        assert!(!Verification::Imported.allows_writes());
        assert!(!Verification::ReadVerified.allows_writes());
        assert!(Verification::WriteVerified.allows_writes());
        assert!(Verification::PersistVerified.allows_writes());
        assert!(!Verification::WriteVerified.allows_persistence());
        assert!(Verification::PersistVerified.allows_persistence());

        let err = Verification::parse("capture_verified").expect_err("未知等级必须报错");
        assert!(
            err.contains("read_verified"),
            "错误信息要列出全部取值：{err}"
        );
    }

    /// 读取已验证只说明"读得对"，写入仍要关：这条和"导入"一样只读。
    #[test]
    fn read_verified_rejects_write_caps() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "read_verified");
        body.push_str(&mouse_caps("rw"));
        let err = parse_one(&body).expect_err("read_verified + rw 必须报错");
        assert!(err.contains("caps 声明了写入"), "{err}");
    }

    /// 写入已验证与持久化已验证都要求引用布局：没有布局只能改运行态，
    /// 兑现不了这两个等级里的任何一个。
    #[test]
    fn both_write_levels_require_a_layout() {
        for evidence in ["write_verified", "persist_verified"] {
            let mut body = read_only_mouse_entry(0x1111, 0x2222, evidence);
            body.push_str(&mouse_caps("rw"));
            let err = parse_one(&body).expect_err("可写等级没有布局必须报错");
            assert!(err.contains(evidence), "错误信息要写出具体等级：{err}");
            assert!(err.contains("布局"), "{err}");
        }
    }

    /// 带驱动却一项都读不出来，界面上只会有一个空页面。
    #[test]
    fn rejects_caps_without_any_read() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
        body.push_str(
            r#"
[device.caps]
dpi = "none"
"#,
        );
        let err = parse_one(&body).expect_err("没有任何可读项必须报错");
        assert!(err.contains("没有任何可读项"), "{err}");
    }

    /// 只支持 DPI 的鼠标不该被逼着编造回报率/防抖/休眠/LOD 的范围：
    /// 省略的项在 Limits 里是空值，界面也不会渲染对应控件。
    #[test]
    fn limits_may_omit_what_caps_never_claim() {
        let body = format!(
            r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "DPI only"
kind = "mouse"
protocol = "hidpp"
layout = "dpi-only"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]

[device.caps]
dpi = "rw"
dpi_stages = "rw"
battery = "r"
{}"#,
            hidpp_layout_block("dpi-only")
        );
        let registry = parse_one(&body).expect("只声明 DPI 的条目必须可解析");
        let spec = registry.devices[0].driver.expect("带驱动");
        assert_eq!(spec.limits.dpi, (100, 12000));
        assert!(spec.limits.polling_hz.is_empty());
        assert_eq!(spec.limits.debounce, (0, 0));
        assert_eq!(spec.limits.sleep, (0, 0));
        assert_eq!(spec.limits.lod, (0, 0));
        assert_eq!(spec.limits.lod_scale, LodScale::UNKNOWN);
        assert!(spec.limits.lod_recommended.is_none());
    }

    /// 反过来，能力位开了却不给范围，界面就会拿到 0–0 的滑块。
    #[test]
    fn rejects_missing_range_for_claimed_capability() {
        let cases = [
            ("polling_hz", "polling", "回报率"),
            ("debounce", "debounce_press", "debounce"),
            ("sleep", "sleep", "sleep"),
            ("lod", "lod", "lod"),
        ];
        for (field, cap, why) in cases {
            let body = format!(
                r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "ok"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]

[device.caps]
dpi = "rw"
battery = "r"
{cap} = "rw"
{}"#,
                hidpp_layout_block("ok")
            );
            let err = parse_one(&body).expect_err("缺范围必须报错");
            assert!(err.contains(field), "错误信息要点出 {field}：{err}");
            assert!(err.contains(why) || err.contains("caps 声明了"), "{err}");
        }
    }

    /// LOD 的比例尺与推荐值离开 LOD 范围就没有意义。
    #[test]
    fn rejects_lod_metadata_without_lod_range() {
        let body = format!(
            r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
layout = "ok"
evidence = "write_verified"
source = "单元测试"

[device.limits]
dpi = [100, 12000]
lod_scale = {{ base_tenths = 9, step_tenths = 1 }}

[device.caps]
dpi = "rw"
battery = "r"
{}"#,
            hidpp_layout_block("ok")
        );
        let err = parse_one(&body).expect_err("没有 lod 却写 lod_scale 必须报错");
        assert!(err.contains("lod_scale"), "{err}");
    }

    /// 数据文件里解析出来的 HID++ 布局必须自洽：扇区偏移落在扇区内，
    /// 尾读规则覆盖末尾。校验在加载期做，这里再对内置数据兜一层——
    /// 免得有人为了“让它跑起来”把校验删了。
    #[test]
    fn referenced_layouts_are_consistent() {
        for p in profiles() {
            let Some(spec) = p.driver else { continue };
            if let Layout::Hidpp(Some(layout)) = spec.protocol.layout() {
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

    /// 为测试片段补当前 schema，旧 schema 的拒绝另有专门用例。
    fn parse_one(body: &str) -> Result<Registry, String> {
        parse(&format!("schema = {SCHEMA}\n{body}"))
    }

    /// 上游运行态授权的最小片段，能力和身份供边界测试分别修改。
    fn runtime_mouse_entry() -> String {
        r#"
[[hidpp_runtime_layout]]
name = "runtime"
name_contains = "Pro Wireless"

[[device]]
vid = 0x046D
pid = 0xC088
brand = "Logitech"
model = "G Pro Wireless"
kind = "mouse"
wired = true
protocol = "hidpp"
layout = "runtime"
evidence = "imported"
write_policy = "upstream_runtime"
source = "https://github.com/libratbag/libratbag/blob/f77322f9c8fa3d6ef27685628a5bed8080954ac9/src/hidpp20.c"

[device.limits]
dpi = [100, 25600]
polling_hz = [125, 250, 500, 1000]

[device.caps]
dpi = "rw"
polling = "rw"
battery = "r"
"#
        .into()
    }

    /// 真机证据保持 imported，具体有线型号的运行态授权才能打开写入。
    #[test]
    fn gpw_wired_runtime_does_not_register_a_logical_id_as_usb() {
        let gpw = profile(0x046D, 0xC088).expect("GPW 有线型号");
        let spec = gpw.driver.expect("GPW 运行态驱动");
        assert_eq!(gpw.evidence, Verification::Imported);
        assert!(!gpw.evidence.allows_writes());
        assert!(gpw.wired && spec.writable);
        let Layout::HidppRuntime(layout) = spec.protocol.layout() else {
            panic!("GPW 不得借用板载布局");
        };
        assert_eq!(layout.name, "gpw-runtime");
        assert_eq!(layout.name_contains, "pro wireless");
        assert_eq!(layout.wireless_pid, None);
        assert_eq!(layout.usb_pid, None);
        assert!(spec.caps.dpi.write && spec.caps.polling.write);
        assert!(!spec.caps.dpi_stages.read);
        assert!(!spec.caps.has_sensor_settings());
        assert!(
            profile(0x046D, 0x4079).is_none(),
            "逻辑无线 ID 不是接收器 USB PID"
        );
    }

    /// 接收器 USB 身份与无线逻辑身份分开，权限仍由实际配对快照确认。
    #[test]
    fn gpw_receiver_has_a_bound_model_and_potential_runtime_permission() {
        let receiver = profile(0x046D, 0xC539).expect("C539 接收器");
        let spec = receiver.driver.expect("接收器运行态驱动");
        assert_eq!(receiver.evidence, Verification::Imported);
        assert!(receiver.kind == DeviceType::Receiver && !receiver.wired);
        assert!(spec.writable);
        let Layout::HidppRuntime(layout) = spec.protocol.layout() else {
            panic!("接收器不能套用板载布局");
        };
        assert_eq!(layout.wireless_pid, Some(0x4079));
        assert_eq!(layout.usb_pid, Some(0xC088));
        assert!(profile(0x046D, 0x4079).is_none());
        assert!(!spec.caps.dpi_stages.read && !spec.caps.has_sensor_settings());
    }

    /// 基于已有有线测试片段构造接收器，只改变运输方式与明确的逻辑身份。
    fn runtime_receiver_entry() -> String {
        runtime_mouse_entry()
            .replace(
                "name_contains = \"Pro Wireless\"",
                "name_contains = \"Pro Wireless\"\nwireless_pid = 0x4079\nusb_pid = 0xC088",
            )
            .replace("\npid = 0xC088\n", "\npid = 0xC539\n")
            .replace("kind = \"mouse\"", "kind = \"receiver\"")
            .replace("wired = true", "wired = false")
    }

    /// 没有逻辑身份的接收器不能借上游策略给所有配对设备开放写入。
    #[test]
    fn runtime_receiver_policy_requires_a_model_binding() {
        assert!(parse_one(&runtime_receiver_entry()).is_ok());
        for body in [
            runtime_receiver_entry().replace("wireless_pid = 0x4079\n", ""),
            runtime_receiver_entry().replace("kind = \"receiver\"", "kind = \"mouse\""),
            runtime_receiver_entry().replace("wired = false", "wired = true"),
            runtime_receiver_entry().replace("wireless_pid = 0x4079", "wireless_pid = 0"),
            runtime_receiver_entry().replace("usb_pid = 0xC088", "usb_pid = 0"),
        ] {
            assert!(parse_one(&body).is_err(), "缺失或矛盾的身份约束必须拒绝");
        }
    }

    /// 无线上游布局默认仍只读，不能单靠逻辑型号声明写入。
    #[test]
    fn receiver_layout_without_write_policy_stays_read_only() {
        let body = runtime_receiver_entry()
            .replace("write_policy = \"upstream_runtime\"\n", "")
            .replace("\"rw\"", "\"r\"");
        let registry = parse_one(&body).expect("只读接收器布局");
        assert!(!registry.devices[0].driver.unwrap().writable);
    }

    /// 缺少任一身份或证据前提，都不能通过写入策略绕过默认只读。
    #[test]
    fn runtime_write_policy_rejects_other_evidence_or_unbound_identities() {
        for (from, to, expected) in [
            (
                "evidence = \"imported\"",
                "evidence = \"write_verified\"",
                "imported",
            ),
            ("wired = true", "wired = false", "有线鼠标"),
            ("kind = \"mouse\"", "kind = \"receiver\"", "有线鼠标"),
            ("pid = 0xC088", "pid = 0", "VID:PID"),
            (
                "layout = \"runtime\"",
                "layout = \"none\"",
                "hidpp_runtime_layout",
            ),
        ] {
            let body = runtime_mouse_entry().replace(from, to);
            let err = parse_one(&body).expect_err("越过运行态边界必须拒绝");
            assert!(err.contains(expected), "{from}: {err}");
        }
        let body = runtime_mouse_entry().replace("https://", "local:");
        assert!(parse_one(&body).unwrap_err().contains("HTTPS"));
    }

    /// 明确的上游授权不能扩展为档位、传感器或板载保存能力。
    #[test]
    fn runtime_write_policy_rejects_non_runtime_caps() {
        for extra in [
            "dpi_stages = \"rw\"",
            "lod = \"r\"",
            "motion_sync = \"rw\"",
            "sleep = \"r\"",
        ] {
            let body = format!("{}\n{extra}\n", runtime_mouse_entry());
            let err = parse_one(&body).expect_err("非运行态能力必须拒绝");
            assert!(err.contains("只允许 DPI / 回报率"), "{err}");
        }
    }

    /// 运行态布局可以只读导入，写入必须单独声明授权。
    #[test]
    fn runtime_layout_is_read_only_without_explicit_policy() {
        let body = runtime_mouse_entry()
            .replace("write_policy = \"upstream_runtime\"\n", "")
            .replace("\"rw\"", "\"r\"");
        let registry = parse_one(&body).expect("运行态布局允许只读导入");
        assert!(!registry.devices[0].driver.unwrap().writable);
        let invalid = body.replace("dpi = \"r\"", "dpi = \"rw\"");
        assert!(parse_one(&invalid).unwrap_err().contains("caps 声明了写入"));
    }

    /// 厂商回退没有准确型号身份，不能引用运行态型号布局。
    #[test]
    fn generic_fallback_cannot_reference_a_runtime_layout() {
        let body = format!(
            r#"{}
[[fallback]]
vid = 0x046D
protocol = "hidpp"
layout = "runtime"
evidence = "imported"
source = "上游协议"
reason = "通用只读"
[fallback.limits]
dpi = [100, 25600]
[fallback.caps]
dpi = "r"
"#,
            runtime_mouse_entry()
        );
        assert!(parse_one(&body)
            .unwrap_err()
            .contains("不能引用运行态型号布局"));
    }

    /// 新字段改变授权语义，旧 schema 必须明确拒绝。
    #[test]
    fn rejects_schema_before_runtime_write_policy() {
        let old = format!("schema = 3\n{}", runtime_mouse_entry());
        assert!(parse(&old).unwrap_err().contains("不支持的 schema 3"));
    }

    /// 可写鼠标条目的最小合法片段：能力全开、用于验证「数据与证据一致」。
    fn mouse_caps(access: &str) -> String {
        format!(
            r#"
[device.caps]
dpi = "{access}"
dpi_stages = "{access}"
polling = "{access}"
battery = "r"
"#
        )
    }

    /// 一份结构合法、能挂到 HID++ 条目上的扇区布局。
    fn hidpp_layout_block(name: &str) -> String {
        format!(
            r#"
[[hidpp_layout]]
name = "{name}"
name_contains = "test mouse"
sector_len = 255
tail_read_at = 239
tail_overlap = 1
read_chunk = 16
write_chunk = 16
report_rate_at = 0
default_index_at = 1
dpi_at = 3
stages = 5
"#
        )
    }

    /// 从内置合法布局建立边界测试，避免测试数据与真实注册表各自演化。
    fn test_hidpp_layout() -> HidppLayoutEntry {
        let file: File = toml::from_str(DEVICES_TOML).expect("内置注册表语法");
        file.hidpp_layouts
            .into_iter()
            .next()
            .expect("内置 HID++ 布局")
    }

    /// 接收器身份不能证明配对鼠标型号，可写布局必须有明确身份条件。
    #[test]
    fn writable_hidpp_layouts_require_a_name_constraint() {
        for evidence in ["write_verified", "persist_verified"] {
            for name in [None, Some(""), Some("   ")] {
                let mut body = read_only_mouse_entry(0x1111, 0x2222, evidence).replace(
                    "protocol = \"hidpp\"",
                    "protocol = \"hidpp\"\nlayout = \"test\"",
                );
                body.push_str(&mouse_caps("rw"));
                let layout =
                    hidpp_layout_block("test").replace("name_contains = \"test mouse\"\n", "");
                body.push_str(&layout);
                if let Some(name) = name {
                    body.push_str(&format!("name_contains = \"{name}\"\n"));
                }
                let err = parse_one(&body).expect_err("可写布局缺少身份条件必须拒绝");
                assert!(err.contains("非空 name_contains"), "{err}");
            }
        }
    }

    /// 未验证布局只读时不需要写入身份条件，已有通用读取仍可工作。
    #[test]
    fn read_only_hidpp_layouts_may_omit_a_name_constraint() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported").replace(
            "protocol = \"hidpp\"",
            "protocol = \"hidpp\"\nlayout = \"test\"",
        );
        body.push_str(&mouse_caps("r"));
        body.push_str(&hidpp_layout_block("test").replace("name_contains = \"test mouse\"\n", ""));
        let registry = parse_one(&body).expect("只读布局可以没有写入身份条件");
        assert!(!registry.devices[0].driver.expect("只读驱动").writable);
    }

    /// 正常尾读和恰好对齐的尾读都必须完整拼接，型号条件先去除空白。
    #[test]
    fn hidpp_layouts_accept_aligned_tail_reads_and_trim_names() {
        for (sector_len, tail_read_at, tail_overlap) in [(255, 239, 1), (256, 240, 0)] {
            let mut entry = test_hidpp_layout();
            entry.sector_len = sector_len;
            entry.tail_read_at = tail_read_at;
            entry.tail_overlap = tail_overlap;
            entry.name_contains = Some("  G304  ".into());
            let layout = hidpp_layout(&entry).expect("完整覆盖的尾读必须合法");
            assert_eq!(layout.name_contains, "G304");
            assert_eq!(layout.write_chunk, HIDPP_PAYLOAD_LEN);
        }
    }

    /// 非协议载荷大小会造成漏读或写入截断，必须在设备打开前拒绝。
    #[test]
    fn hidpp_layouts_reject_unsupported_chunk_sizes() {
        for read_chunk in [0, 8, 32, usize::MAX] {
            let mut entry = test_hidpp_layout();
            entry.read_chunk = read_chunk;
            let err = hidpp_layout(&entry).expect_err("错误读块大小必须拒绝");
            assert!(err.contains("read_chunk"), "{err}");
        }
        for write_chunk in [0, 1, 8, 15, 17, usize::MAX] {
            let mut entry = test_hidpp_layout();
            entry.write_chunk = write_chunk;
            let err = hidpp_layout(&entry).expect_err("可能补零或截断写入的块大小必须拒绝");
            assert!(err.contains("write_chunk"), "{err}");
        }
    }

    /// 错误的尾读覆盖或重叠不能生成错位扇区，极端值也不能导致算术 panic。
    #[test]
    fn hidpp_layouts_reject_invalid_tail_coverage_and_overlap() {
        for (tail_read_at, tail_overlap) in [
            (238, 2),
            (240, 0),
            (239, 0),
            (239, 16),
            (239, usize::MAX),
            (usize::MAX, 1),
        ] {
            let mut entry = test_hidpp_layout();
            entry.tail_read_at = tail_read_at;
            entry.tail_overlap = tail_overlap;
            assert!(
                hidpp_layout(&entry).is_err(),
                "尾读 {tail_read_at}/{tail_overlap} 必须拒绝"
            );
        }
    }

    /// 社区数据的超大偏移与档位数只能报校验错误，不能溢出或截断成协议长度。
    #[test]
    fn hidpp_layouts_reject_overflowing_sizes_and_offsets() {
        for field in ["stages", "dpi_at", "sector_len"] {
            let mut entry = test_hidpp_layout();
            match field {
                "stages" => entry.stages = usize::MAX,
                "dpi_at" => entry.dpi_at = usize::MAX,
                "sector_len" => entry.sector_len = usize::MAX,
                _ => unreachable!(),
            }
            let err = hidpp_layout(&entry).expect_err("超大布局参数必须拒绝");
            assert!(err.contains(field) || err.contains("DPI 表越界"), "{err}");
        }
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

    /// 带 protocol 的鼠标条目，不含 caps / hidpp：由调用方按测试意图拼。
    fn read_only_mouse_entry(vid: u16, pid: u16, evidence: &str) -> String {
        format!(
            r#"
[[device]]
vid = 0x{vid:04X}
pid = 0x{pid:04X}
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
evidence = "{evidence}"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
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
        let err = parse_one(body).expect_err("引用不存在的布局必须报错");
        assert!(err.contains("布局 \"vt2\" 不存在"), "{err}");
        assert!(
            err.contains("rapoo_layout"),
            "错误信息要指出该写在哪：{err}"
        );
    }

    /// 布局不能跨协议借用：把雷柏地址表挂到 HID++ 上，两边都不会报错，
    /// 只会全部读到垃圾。
    #[test]
    fn rejects_a_layout_from_another_protocol() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
        body.push_str(&mouse_caps("r"));
        body.push_str(
            r#"
[[rapoo_layout]]
name = "shared"
poll_addr = 0x0880
lod_addr = 0x0884
dpi_x_addr = 0x0888
dpi_y_addr = 0x08C8
active_stage_addr = 0x0898
debounce_addr = 0x08C0
flags_offset = 3
stage_count_at = 14
active_stage_at = 16
dpi_read_len = 24
max_stages = 7
battery_link_flags = [1, 2]
write_ack = 0x00
commit_ack = 0x7D
debounce_press_at = 0
debounce_release_at = 1
sleep_at = 2
line_flag = 0x01
wave_flag = 0x02
"#,
        );
        body = body.replace(
            "protocol = \"hidpp\"",
            "protocol = \"hidpp\"\nlayout = \"shared\"",
        );
        let err = parse_one(&body).expect_err("跨协议布局必须报错");
        assert!(err.contains("属于 rapoo 协议"), "{err}");
    }

    /// 键盘带驱动会渲染出一个改不了任何东西的 DPI 页面：数据层直接拒绝。
    #[test]
    fn rejects_keyboards_with_a_driver() {
        let body = format!(
            r#"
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
{}"#,
            mouse_caps("r")
        );
        let err = parse_one(&body).expect_err("键盘带驱动必须报错");
        assert!(err.contains("键盘"), "{err}");
    }

    /// 区间倒置、越界的取值范围在加载时就拦下，别等到界面画出负步进。
    #[test]
    fn rejects_invalid_limits() {
        let body = format!(
            r#"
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
{}"#,
            mouse_caps("r")
        );
        let err = parse_one(&body).expect_err("倒置区间必须报错");
        assert!(err.contains("dpi 区间非法"), "{err}");
    }

    /// persist_verified 必须是“写入并持久化”的条目：没有已验证布局时只能改
    /// 运行态，数据文件不能自行开放写入。
    #[test]
    fn writable_profiles_must_reference_a_layout() {
        let body = format!(
            r#"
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
{}"#,
            mouse_caps("rw")
        );
        let err = parse_one(&body).expect_err("可写条目没有布局必须报错");
        assert!(err.contains("persist_verified"), "{err}");
        assert!(err.contains("布局"), "{err}");
    }

    /// 能力不能由数据文件单方面开放写入：`imported` 条目写 "rw" 必须在
    /// 加载期报错，否则界面会出现一个写了也不生效的控件。
    #[test]
    fn rejects_write_caps_without_writable_evidence() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
        body.push_str(&mouse_caps("rw"));
        let err = parse_one(&body).expect_err("只读证据 + rw 必须报错");
        assert!(err.contains("caps 声明了写入"), "{err}");
    }

    /// 反之，声称可写却没有任何可写能力，同样是数据错误。
    #[test]
    fn rejects_writable_evidence_without_write_caps() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "persist_verified");
        body.push_str(&mouse_caps("r"));
        let err = parse_one(&body).expect_err("可写证据 + 全只读必须报错");
        assert!(err.contains("没有任何 \"rw\""), "{err}");
    }

    /// HID++ 布局是数据：坏偏移要在加载期指到具体字段，而不是等采集线程
    /// 读到越界下标才 panic。
    #[test]
    fn rejects_inconsistent_hidpp_layout() {
        let mut body = read_only_mouse_entry(0x1111, 0x2222, "imported");
        body.push_str(&mouse_caps("r"));
        body.push_str(
            r#"
[[hidpp_layout]]
name = "broken"
sector_len = 255
tail_read_at = 239
tail_overlap = 1
read_chunk = 16
write_chunk = 16
report_rate_at = 0
default_index_at = 1
dpi_at = 3
stages = 200
"#,
        );
        body = body.replace(
            "protocol = \"hidpp\"",
            "protocol = \"hidpp\"\nlayout = \"broken\"",
        );
        let err = parse_one(&body).expect_err("DPI 表越界必须报错");
        assert!(err.contains("DPI 表越界"), "{err}");
    }

    /// 没有 [device.caps] 的条目不能带 protocol：能力是运行期隐藏控件的依据。
    #[test]
    fn rejects_protocol_without_caps() {
        let body = r#"
[[device]]
vid = 0x1111
pid = 0x2222
brand = "Test"
model = "M"
kind = "mouse"
protocol = "hidpp"
evidence = "imported"
source = "单元测试"

[device.limits]
dpi = [100, 26000]
polling_hz = [1000]
debounce = [1, 32]
sleep = [5, 120]
lod = [1, 11]
"#;
        let err = parse_one(body).expect_err("缺 caps 必须报错");
        assert!(err.contains("device.caps"), "{err}");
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
