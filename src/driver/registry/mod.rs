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
    // 读帧数据区只有 [4..32]（28 字节）；超过时运行期读配置必然失败。
    if entry.dpi_read_len > 28 {
        return Err(format!(
            "dpi_read_len {} 超出 32 字节读帧的数据区上限 28",
            entry.dpi_read_len
        ));
    }
    // 写后确认与读块都按 4 字节块比对；非对齐长度会丢掉末尾残块，确认
    // 永远找不到写入目标。
    if !entry.dpi_read_len.is_multiple_of(4) {
        return Err(format!(
            "dpi_read_len {} 必须是 4 的倍数（按 4 字节块回读确认）",
            entry.dpi_read_len
        ));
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
    let dpi_bytes = entry.max_stages as usize * 2;
    for (field, value) in [
        ("stage_count_at", entry.stage_count_at),
        ("active_stage_at", entry.active_stage_at),
    ] {
        if value < dpi_bytes {
            return Err(format!(
                "{field} {value} 落在 DPI 档位数据区 0..{dpi_bytes} 内，会与档位字节混读"
            ));
        }
    }
    if !entry.dpi_x_addr.is_multiple_of(4) || !entry.dpi_y_addr.is_multiple_of(4) {
        return Err(format!(
            "dpi_x_addr 0x{:08X} / dpi_y_addr 0x{:08X} 必须按 4 字节对齐（回读按块比对）",
            entry.dpi_x_addr, entry.dpi_y_addr
        ));
    }
    for (field, addr, span) in [
        ("poll_addr", entry.poll_addr, 4u32),
        ("lod_addr", entry.lod_addr, 4),
        ("dpi_x_addr", entry.dpi_x_addr, entry.dpi_read_len as u32),
        ("dpi_y_addr", entry.dpi_y_addr, entry.dpi_read_len as u32),
        ("active_stage_addr", entry.active_stage_addr, 4),
        ("debounce_addr", entry.debounce_addr, 4),
    ] {
        if addr.checked_add(span).is_none() {
            return Err(format!("{field} 0x{addr:08X} 加读取长度后溢出 32 位地址"));
        }
    }
    let x_end = entry.dpi_x_addr + entry.dpi_read_len as u32;
    let active_in_x = entry.active_stage_addr >= entry.dpi_x_addr
        && entry.active_stage_addr <= x_end - 4
        && (entry.active_stage_addr - entry.dpi_x_addr).is_multiple_of(4);
    if !active_in_x {
        return Err(format!(
            "active_stage_addr 0x{:08X} 必须是 dpi_x 读块 0x{:08X}..0x{:08X} 内的 4 字节对齐块",
            entry.active_stage_addr, entry.dpi_x_addr, x_end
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
    if entry.line_flag == 0 || entry.wave_flag == 0 {
        return Err("line_flag / wave_flag 不能为 0（置位表示关闭，0 会让开关失效）".into());
    }
    if entry.line_flag == entry.wave_flag {
        return Err(format!(
            "line_flag 与 wave_flag 不能相同（0x{:02X}），否则两项修正共用同一位",
            entry.line_flag
        ));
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
    // 扇区最后两字节是重算后的 CRC，可编辑字段不能被它覆盖，否则写入
    // 回读比对永远看不到该字段，却可能把 CRC 当数据“确认通过”。
    let content_end = entry.sector_len - 2;
    let dpi_end = entry
        .stages
        .checked_mul(2)
        .and_then(|len| entry.dpi_at.checked_add(len))
        .ok_or("DPI 表越界：dpi_at / stages 计算溢出")?;
    if dpi_end > content_end {
        return Err(format!(
            "DPI 表越界：dpi_at {} + {} 档 × 2 > 可编辑区末尾 {}（CRC 占最后 2 字节）",
            entry.dpi_at, entry.stages, content_end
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
    for (field, value) in [
        ("report_rate_at", entry.report_rate_at),
        ("default_index_at", entry.default_index_at),
    ] {
        if value >= content_end {
            return Err(format!(
                "{field} {value} 落在 CRC 尾区 {}..{} 内",
                content_end, entry.sector_len
            ));
        }
    }
    if entry.report_rate_at == entry.default_index_at
        || (entry.dpi_at..dpi_end).contains(&entry.report_rate_at)
        || (entry.dpi_at..dpi_end).contains(&entry.default_index_at)
    {
        return Err(format!(
            "可编辑区重叠：report_rate_at {} / default_index_at {} / DPI 表 {}..{}",
            entry.report_rate_at, entry.default_index_at, entry.dpi_at, dpi_end
        ));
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
        let caps = Caps {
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
        };
        // 两个协议都没有电量写入命令；数据不能声明一个做不到的可写能力。
        if caps.battery.write {
            return Err("caps.battery 只能为 \"r\"：协议没有电量写入命令".into());
        }
        Ok(caps)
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
        if let Some(s) = &self.lod_scale {
            let max = (lod.1 as u32)
                .checked_mul(s.step_tenths as u32)
                .and_then(|v| v.checked_add(s.base_tenths as u32));
            if max.is_none_or(|v| v > u16::MAX as u32) {
                return Err("lod_scale 换算超出 u16 显示范围".into());
            }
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
mod tests;
