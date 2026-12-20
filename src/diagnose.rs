//! 只读诊断：元数据枚举与显式只读协议查询，CLI 与 GUI 共用。
//!
//! 边界（执行方案 §5）：
//! * 元数据模式只调用 [`hid::enumerate`]：不创建驱动、不发厂商命令；
//! * 只读模式只对注册表里已知协议走白名单读取：不 `apply`、不 `flush`、
//!   不补写待落盘档位，也不恢复 DPI；
//! * 报告不包含 HID 路径、ContainerId、序列号、用户名或按键输入，
//!   设备用本次运行内的会话编号区分。

use std::path::PathBuf;

use serde::Serialize;
use serde_json::json;

use crate::driver::hidpp::runtime::{HidppRuntime, RuntimeLayout};
use crate::driver::{
    fallback, profile, trace, Caps, DeviceType, Hidpp, HidppLayout, Layout, Limits, Protocol,
    Rapoo, RapooLayout, ReadFailure, Snapshot,
};
use crate::hid::{self, ConnectionType, HidDevice};

/// 报告结构版本。新增字段不要求旧消费方升级；改变已有字段语义时递增。
/// v2：`dpi` 增加 `current`；运行态 DPI 无法匹配档位时 `active` 为 `null`。
/// v3：`writable` 改为"能否写入"（普通未验证型号可读但为 `false`）；新增
/// `fallback` 段记录厂商级只读接管，`trace` 段记录只读查询时的协议帧。
pub const SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub app_version: &'static str,
    pub os: OsInfo,
    /// `metadata`：只列身份；`read_only`：对选中的设备做白名单读取。
    pub mode: &'static str,
    pub devices: Vec<DeviceReport>,
}

#[derive(Debug, Serialize)]
pub struct OsInfo {
    pub family: &'static str,
    /// `major.minor.build`；取不到时为 `null`，不阻断报告生成。
    pub version: Option<String>,
    pub arch: &'static str,
}

#[derive(Debug, Serialize)]
pub struct DeviceReport {
    /// 本次运行内的会话编号（从 1 开始）。报告里不出现 HID 路径。
    pub session: u32,
    /// 十六进制字符串，如 `24AE`。
    pub vid: String,
    pub pid: String,
    pub brand: String,
    pub model: String,
    /// 设备自报的产品字符串（不含序列号）。
    pub product: String,
    /// `mouse` / `keyboard` / `receiver` / `unknown`。
    pub kind: &'static str,
    /// `wireless_2g` / `bluetooth` / `wired` / `unknown`。
    pub connection: &'static str,
    pub usage_page: String,
    pub usage: String,
    pub input_report_len: u16,
    pub output_report_len: u16,
    /// 该物理设备下所有 HID 集合的脱敏元数据，按用途页/用途排序。
    pub collections: Vec<CollectionReport>,
    /// 命中的注册项；未登记型号为 `null`。
    pub profile: Option<ProfileReport>,
    /// 未登记型号被厂商级回退接管时的说明；其余情况不输出这个字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<FallbackReport>,
    /// 面板能否向这台设备写入；明确的上游运行态授权不改变 profile 的证据等级。
    pub writable: bool,
    /// 只读模式下的逐项读取结果；元数据模式不输出这个字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reads: Option<Vec<ReadEntry>>,
    /// 只读查询期间设备实际收发的协议帧；没有上报文时不输出。
    ///
    /// 用户报告"数值不对/读不到"时，这段是唯一能复现现场的原始证据：按
    /// `tests/fixtures/README.md` 的顺序配对就能变成回放用例。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace: Option<TraceReport>,
}

/// 一次只读会话里抓到的协议帧。
#[derive(Debug, Serialize)]
pub struct TraceReport {
    /// 因容量上限被丢掉的最早帧数；非 0 时前面的帧已经缺失。
    pub dropped: usize,
    /// 按时间顺序排列，`dir` 为 `out`（发给设备）或 `in`（设备应答）。
    pub frames: Vec<TraceEntry>,
}

#[derive(Debug, Serialize)]
pub struct TraceEntry {
    pub dir: &'static str,
    /// 距会话开始的毫秒数；`in - out` 就是这次交换的应答时延。
    pub at_ms: u64,
    /// 十六进制、空格分隔；控制端点路径的合法应答已去掉报告 ID 前缀，
    /// 被传输层丢弃的异常帧按原样保留。设备实例编号（Unit UUID）替换为
    /// 非十六进制占位；首个编号为 `XX XX XX XX`，其他编号使用不同占位，
    /// 同一编号跨帧保持一致。
    pub data: String,
    /// 接收帧的处理结果（`accepted` / `stale` / `late` / `short` / `busy` /
    /// `error` / `other-device` / `malformed`）；请求帧不输出这个字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<&'static str>,
}

/// 单个 HID 集合的脱敏元数据；不含路径、实例或序列号。
#[derive(Debug, Serialize)]
pub struct CollectionReport {
    pub usage_page: String,
    pub usage: String,
    pub input_report_len: u16,
    pub output_report_len: u16,
}

#[derive(Debug, Serialize)]
pub struct ProfileReport {
    pub brand: &'static str,
    pub model: &'static str,
    pub wired: bool,
    /// `identified` / `persist_verified`；完整等级见 docs/devices.md。
    pub evidence: &'static str,
    pub source: &'static str,
    /// `rapoo` / `hidpp`；只读设备为 `null`。
    pub protocol: Option<&'static str>,
}

/// 厂商级回退：未登记型号按通用协议只读接管时的来源说明。
#[derive(Debug, Serialize)]
pub struct FallbackReport {
    /// `rapoo` / `hidpp`。
    pub protocol: &'static str,
    pub evidence: &'static str,
    pub source: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ReadEntry {
    pub field: &'static str,
    /// `ok` / `unknown` / `unsupported` / `failed` / `skipped`。
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ReadEntry {
    fn ok(field: &'static str, value: serde_json::Value) -> Self {
        Self {
            field,
            status: "ok",
            value: Some(value),
            error: None,
        }
    }

    fn unsupported(field: &'static str, reason: &str) -> Self {
        Self {
            field,
            status: "unsupported",
            value: None,
            error: Some(reason.to_string()),
        }
    }

    fn skipped(field: &'static str, reason: &str) -> Self {
        Self {
            field,
            status: "skipped",
            value: None,
            error: Some(reason.to_string()),
        }
    }

    /// 无应答（设备可能休眠/关机）：结果未知，不算失败。
    fn unknown(field: &'static str, reason: &str) -> Self {
        Self {
            field,
            status: "unknown",
            value: None,
            error: Some(reason.to_string()),
        }
    }

    /// 明确的打开、协议或 I/O 错误。
    fn failed(field: &'static str, reason: String) -> Self {
        Self {
            field,
            status: "failed",
            value: None,
            error: Some(reason),
        }
    }

    /// 驱动把“没有应答”和“明确失败”分开上报，这里不再猜错误文案。
    fn from_failure(field: &'static str, failure: ReadFailure) -> Self {
        if failure.no_response() {
            Self::unknown(field, failure.message())
        } else {
            Self::failed(field, failure.message().to_string())
        }
    }
}

/// 元数据报告：只枚举 HID 接口，不打开厂商通道，也不发任何命令。
pub fn metadata_report() -> Result<Report, String> {
    let devices = hid::enumerate()?;
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION"),
        os: os_info(),
        mode: "metadata",
        devices: devices
            .iter()
            .enumerate()
            .map(|(i, dev)| device_report(i as u32 + 1, dev, Observation::default()))
            .collect(),
    })
}

/// 显式只读查询：重新枚举并选中会话编号对应的设备。
///
/// 已登记型号按布局读取；未登记的罗技设备若命中 HID++ 回退，只读电量与
/// 当前 DPI；其余未知型号保持纯元数据，不发厂商命令。查询期间持有与 GUI
/// 共用的单实例互斥体：GUI 正在运行、或另一个诊断进程正在查询时拒绝执行，
/// 避免两个进程把请求交错到同一台设备上。
pub fn inspect_report(session: u32) -> Result<Report, String> {
    // 整个查询期间都持锁；只在入口检查的话，查询途中启动 GUI 或再开
    // 一个 inspect 仍会和本进程并行访问设备。
    let _access = acquire_device_access()?;
    let devices = hid::enumerate()?;
    let index = (session as usize)
        .checked_sub(1)
        .ok_or_else(|| "会话编号从 1 开始".to_string())?;
    let dev = devices.get(index).ok_or_else(|| {
        format!(
            "会话 {session} 不存在（当前枚举到 {} 台设备），先运行 list 查看",
            devices.len()
        )
    })?;
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION"),
        os: os_info(),
        mode: "read_only",
        devices: vec![device_report(session, dev, read_device_traced(dev))],
    })
}

/// GUI 的导出入口：生成元数据报告并写到本地日志目录。
///
/// 只做枚举，不查询厂商通道，因此不会与正在运行的设备采集线程抢句柄。
pub fn export_metadata_report() -> Result<PathBuf, String> {
    let report = metadata_report()?;
    let json = to_json(&report)?;
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| "LOCALAPPDATA 未设置，无法确定报告目录".to_string())?
        .join("PeriphHub")
        .join("log");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建报告目录失败：{e}"))?;
    // 毫秒级时间戳：同一秒内连点两次导出不能互相覆盖。
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("diagnostic-{stamp}.json"));
    write_json_file(&path, &json)?;
    Ok(path)
}

/// 先把 JSON 写到同目录临时文件再原子替换，避免中断/磁盘满留下半个报告。
pub fn write_json_file(path: &std::path::Path, json: &str) -> Result<(), String> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, json).map_err(|e| format!("写入报告失败：{e}"))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入报告失败：{e}"));
    }
    Ok(())
}

pub fn to_json(report: &Report) -> Result<String, String> {
    serde_json::to_string_pretty(report).map_err(|e| format!("序列化报告失败：{e}"))
}

/// 设备访问锁：查询期间持有与 `src/main.rs` 单实例同名的互斥体。
///
/// 句柄活到查询结束，Drop 时释放。GUI 启动时会检测同名互斥体，因此
/// 诊断期间 GUI 无法启动；第二个诊断进程也会拿到“已存在”而拒绝执行。
struct DeviceAccess(windows_sys::Win32::Foundation::HANDLE);

impl Drop for DeviceAccess {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: 句柄由 CreateMutexW 创建，且只在这里关闭一次。
        unsafe { CloseHandle(self.0) };
    }
}

fn acquire_device_access() -> Result<DeviceAccess, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "PeriphHub-SingleInstance\0".encode_utf16().collect();
    // SAFETY: 创建命名互斥体是常规 Win32 调用；GetLastError 必须紧跟
    // CreateMutexW 之后读取，中间不能插入其它可能改写 last-error 的调用。
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            return Err("无法创建设备访问互斥体，已取消只读查询".into());
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return Err("PeriphHub 或另一个诊断进程正在访问设备：请先退出，再执行只读查询".into());
        }
        Ok(DeviceAccess(handle))
    }
}

/// 只读会话的观察结果；元数据模式不包含查询或动态写能力。
#[derive(Default)]
struct Observation {
    reads: Option<Vec<ReadEntry>>,
    frames: Vec<trace::Frame>,
    dropped: usize,
    /// 绑定接收器只在只读查询确认配对型号和功能后报告正常会话的写能力。
    writable: Option<bool>,
}

impl Observation {
    fn trace_report(&self) -> Option<TraceReport> {
        if self.frames.is_empty() && self.dropped == 0 {
            return None;
        }
        Some(TraceReport {
            dropped: self.dropped,
            frames: self
                .frames
                .iter()
                .map(|f| TraceEntry {
                    dir: f.dir,
                    at_ms: f.at_ms,
                    data: f.hex.clone(),
                    outcome: f.outcome,
                })
                .collect(),
        })
    }
}

fn device_report(session: u32, dev: &HidDevice, observed: Observation) -> DeviceReport {
    let matched = profile(dev.vid, dev.pid);
    // 先算轨迹再移动 `reads`：`trace_report` 借的是同一结构体。
    let trace = observed.trace_report();
    let writable = dev.driver
        .filter(|spec| matches!(spec.protocol.layout(), Layout::HidppRuntime(layout) if layout.wireless_pid.is_some()))
        .map_or(dev.writable, |spec| spec.writable && observed.writable.unwrap_or(false));
    DeviceReport {
        session,
        vid: format!("{:04X}", dev.vid),
        pid: format!("{:04X}", dev.pid),
        brand: dev.brand.clone(),
        model: dev.model.clone(),
        product: dev.product.clone(),
        kind: kind_code(dev.kind),
        connection: connection_code(dev.connection),
        usage_page: format!("{:04X}", dev.usage_page),
        usage: format!("{:04X}", dev.usage),
        input_report_len: dev.input_report_len,
        output_report_len: dev.output_report_len,
        collections: dev
            .collections
            .iter()
            .map(|c| CollectionReport {
                usage_page: format!("{:04X}", c.usage_page),
                usage: format!("{:04X}", c.usage),
                input_report_len: c.input_report_len,
                output_report_len: c.output_report_len,
            })
            .collect(),
        profile: matched.map(|p| ProfileReport {
            brand: p.brand,
            model: p.model,
            wired: p.wired,
            evidence: p.evidence.label(),
            source: p.source,
            protocol: p.driver.map(|spec| protocol_code(spec.protocol)),
        }),
        fallback: dev.driver.and_then(|spec| {
            // 只在"有驱动但没有注册项"时输出：已登记型号有 profile 段，
            // 两者同时出现会让报告的来源看起来有两套。
            matched.is_none().then(|| FallbackReport {
                protocol: protocol_code(spec.protocol),
                evidence: dev.evidence.map(|e| e.label()).unwrap_or("imported"),
                source: fallback(dev.vid).map(|f| f.source).unwrap_or(""),
            })
        }),
        writable,
        trace,
        reads: observed.reads,
    }
}

/// 协议名直接用注册表里的族名：新增协议族不用回来补一行 match。
fn protocol_code(protocol: Protocol) -> &'static str {
    protocol.name()
}

fn kind_code(kind: DeviceType) -> &'static str {
    match kind {
        DeviceType::Mouse => "mouse",
        DeviceType::Keyboard => "keyboard",
        DeviceType::Receiver => "receiver",
        DeviceType::Unknown => "unknown",
    }
}

fn connection_code(connection: ConnectionType) -> &'static str {
    match connection {
        ConnectionType::Wireless24G => "wireless_2g",
        ConnectionType::Bluetooth => "bluetooth",
        ConnectionType::Wired => "wired",
        ConnectionType::Unknown => "unknown",
    }
}

/// 跑一次只读查询，并把协议层收到的帧一起带回来。
///
/// 轨迹在线程内收集，因此必须和读取在同一条线程：诊断是同步执行的，天然满足。
fn read_device_traced(dev: &HidDevice) -> Observation {
    trace::begin();
    let (reads, writable) = match dev.driver {
        Some(spec) => match spec.protocol.layout() {
            Layout::HidppRuntime(layout) if layout.wireless_pid.is_some() => {
                let (reads, writable) = observe_hidpp_runtime(dev, layout, spec.limits, spec.caps);
                (reads, Some(spec.writable && writable))
            }
            _ => (read_device(dev), None),
        },
        None => (read_device(dev), None),
    };
    let (frames, dropped) = trace::take();
    Observation {
        reads: Some(reads),
        frames,
        dropped,
        writable,
    }
}

fn read_device(dev: &HidDevice) -> Vec<ReadEntry> {
    let Some(spec) = dev.driver else {
        // 没有驱动（完全未登记且无回退、或只读键盘）：零厂商请求。
        return vec![ReadEntry::skipped(
            "vendor_query",
            "没有可用的厂商配置通道，未发送厂商命令",
        )];
    };
    // 只读入口是驱动的固有方法（不在 `Driver` trait 上），所以这里必须按
    // 布局变体分派。新协议族要在这一步补一个分支——见 onboarding 第 1 步。
    match spec.protocol.layout() {
        Layout::Rapoo(layout) => read_rapoo(dev, layout, spec.limits, spec.caps),
        Layout::Hidpp(layout) => read_hidpp(dev, layout, spec.limits, spec.caps),
        Layout::HidppRuntime(layout) => read_hidpp_runtime(dev, layout, spec.limits, spec.caps),
    }
}

/// 上游运行态驱动也通过独立只读会话诊断，不继承 GUI 的写入授权。
fn read_hidpp_runtime(
    dev: &HidDevice,
    layout: &'static RuntimeLayout,
    limits: Limits,
    caps: Caps,
) -> Vec<ReadEntry> {
    observe_hidpp_runtime(dev, layout, limits, caps).0
}

/// 只读观察型号和功能，写能力描述正常会话，不授权本次诊断发送设置。
fn observe_hidpp_runtime(
    dev: &HidDevice,
    layout: &'static RuntimeLayout,
    limits: Limits,
    caps: Caps,
) -> (Vec<ReadEntry>, bool) {
    let mut out = Vec::new();
    let mut driver = match HidppRuntime::open_read_only(&dev.path, layout, limits, caps) {
        Ok(driver) => driver,
        Err(e) => return (vec![ReadEntry::from_failure("open", e)], false),
    };
    match driver.read_only_snapshot() {
        Ok(snap) => push_snapshot(&mut out, &snap),
        Err(e) => out.push(ReadEntry::from_failure("snapshot", e)),
    }
    if driver.has_battery_feature() {
        match driver.read_only_battery() {
            Ok(Some(level)) => out.push(ReadEntry::ok("battery", json!(level))),
            Ok(None) => out.push(ReadEntry::unknown("battery", "设备未应答电量查询")),
            Err(e) => out.push(ReadEntry::from_failure("battery", e)),
        }
    } else {
        out.push(ReadEntry::unsupported("battery", "设备没有电量功能"));
    }
    (out, driver.supports_runtime_writes())
}

fn read_rapoo(
    dev: &HidDevice,
    layout: &'static RapooLayout,
    limits: Limits,
    caps: Caps,
) -> Vec<ReadEntry> {
    let mut out = Vec::new();
    let mut driver = match Rapoo::open_read_only(&dev.path, layout, limits, caps) {
        Ok(driver) => driver,
        Err(e) => return vec![ReadEntry::from_failure("open", e)],
    };
    match driver.read_only_snapshot() {
        Ok(snap) => push_snapshot(&mut out, &snap),
        Err(e) => out.push(ReadEntry::from_failure("snapshot", e)),
    }
    if caps.battery.read {
        match driver.read_only_battery() {
            Ok(Some(level)) => out.push(ReadEntry::ok("battery", json!(level))),
            Ok(None) => out.push(ReadEntry::unknown("battery", "设备未返回有效电量")),
            Err(e) => out.push(ReadEntry::from_failure("battery", e)),
        }
    } else {
        out.push(ReadEntry::unsupported("battery", "该型号不读取电量"));
    }
    out
}

fn read_hidpp(
    dev: &HidDevice,
    layout: Option<&'static HidppLayout>,
    limits: Limits,
    caps: Caps,
) -> Vec<ReadEntry> {
    let mut out = Vec::new();
    let mut driver = match Hidpp::open_read_only(&dev.path, layout, limits, caps) {
        Ok(driver) => driver,
        Err(e) => return vec![ReadEntry::from_failure("open", e)],
    };
    match driver.read_only_snapshot() {
        Ok(snap) => push_snapshot(&mut out, &snap),
        Err(e) => out.push(ReadEntry::from_failure("snapshot", e)),
    }
    if driver.has_battery_feature() {
        match driver.read_only_battery() {
            Ok(Some(level)) => out.push(ReadEntry::ok("battery", json!(level))),
            Ok(None) => out.push(ReadEntry::unknown("battery", "设备未应答电量查询")),
            Err(e) => out.push(ReadEntry::failed("battery", e)),
        }
    } else {
        out.push(ReadEntry::unsupported("battery", "设备没有电量功能"));
    }
    out
}

/// 只输出快照里能力位允许读取的字段，顺序固定，方便报告 diff。
fn push_snapshot(out: &mut Vec<ReadEntry>, snap: &Snapshot) {
    // 接收器后挂的配对设备名；顶层 model 仍是枚举到的接收器型号。
    if !snap.model.is_empty() {
        out.push(ReadEntry::ok("device_model", json!(snap.model)));
    }
    if snap.caps.dpi.read {
        // 有运行态读数时，档位值必须与它一致才算确认的活动档。鼠标侧
        // DPI 键改过值又没落到任何档位时，活动档报“未知”，不能回退成
        // 默认档。只读配置区的驱动没有运行态值，保留配置档位，用
        // `current: null` 标明未经运行态确认；运行态驱动不声明板载档位，
        // 不能把运行值伪装成档位。
        let active = if !snap.caps.dpi_stages.read {
            None
        } else {
            match snap.dpi_current {
                Some(current) => (snap.dpi.get(snap.stage_active as usize) == Some(&current))
                    .then_some(snap.stage_active),
                None => Some(snap.stage_active),
            }
        };
        out.push(ReadEntry::ok(
            "dpi",
            json!({
                "stages": if snap.caps.dpi_stages.read { snap.dpi.clone() } else { Vec::new() },
                "active": active,
                "current": snap.dpi_current,
                "min": snap.dpi_min,
                "max": snap.dpi_max,
            }),
        ));
    }
    if snap.caps.polling.read {
        out.push(ReadEntry::ok("polling_hz", json!(snap.polling_hz)));
    }
    if snap.caps.lod.read {
        out.push(ReadEntry::ok("lod", json!(snap.lod)));
    }
    if snap.caps.motion_sync.read {
        out.push(ReadEntry::ok("motion_sync", json!(snap.motion)));
    }
    if snap.caps.line_corr.read {
        out.push(ReadEntry::ok("line_corr", json!(snap.line_corr)));
    }
    if snap.caps.wave_corr.read {
        out.push(ReadEntry::ok("wave_corr", json!(snap.wave_corr)));
    }
    if snap.caps.debounce_press.read {
        out.push(ReadEntry::ok("debounce_press", json!(snap.debounce_press)));
    }
    if snap.caps.debounce_release.read {
        out.push(ReadEntry::ok(
            "debounce_release",
            json!(snap.debounce_release),
        ));
    }
    if snap.caps.sleep.read {
        out.push(ReadEntry::ok("sleep_min", json!(snap.sleep_min)));
    }
}

fn os_info() -> OsInfo {
    OsInfo {
        family: std::env::consts::OS,
        version: os_version(),
        arch: std::env::consts::ARCH,
    }
}

/// `major.minor.build`，来自 `RtlGetVersion`。
///
/// 不用 `GetVersionExW`：未声明兼容性的进程在 Win10+ 会拿到 6.2 的假版本。
#[repr(C)]
struct OsVersionInfoW {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform_id: u32,
    csd_version: [u16; 128],
}

#[link(name = "ntdll", kind = "raw-dylib")]
extern "system" {
    fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
}

fn os_version() -> Option<String> {
    let mut info = OsVersionInfoW {
        size: std::mem::size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform_id: 0,
        csd_version: [0; 128],
    };
    // SAFETY: 结构体按 RtlGetVersion 的约定初始化，`size` 字段先写好。
    let status = unsafe { RtlGetVersion(&mut info) };
    (status == 0).then(|| format!("{}.{}.{}", info.major, info.minor, info.build))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_device() -> HidDevice {
        HidDevice {
            // 这些身份字段绝不能出现在报告里。
            id: r"\\?\HID#VID_046D&PID_C53F&MI_02#8&2f4c1a0&0&0000".into(),
            physical: r"USB\VID_046D&PID_C53F\5&3b2a9c1f&0&2".into(),
            path: r"\\?\hid#vid_046d&pid_c53f&mi_02&col02#7&1a2b3c&0&0001"
                .encode_utf16()
                .collect(),
            vid: 0x046D,
            pid: 0xC53F,
            brand: "Logitech".into(),
            model: "Lightspeed 接收器".into(),
            product: "USB Receiver".into(),
            usage_page: 0xFF00,
            usage: 0x0002,
            input_report_len: 20,
            output_report_len: 20,
            collections: vec![
                crate::hid::CollectionInfo {
                    usage_page: 0x0001,
                    usage: 0x0002,
                    input_report_len: 12,
                    output_report_len: 0,
                },
                crate::hid::CollectionInfo {
                    usage_page: 0xFF00,
                    usage: 0x0002,
                    input_report_len: 20,
                    output_report_len: 20,
                },
            ],
            kind: DeviceType::Receiver,
            connection: ConnectionType::Wireless24G,
            driver: crate::driver::profile(0x046D, 0xC53F).and_then(|p| p.driver),
            evidence: Some(crate::driver::Verification::PersistVerified),
            writable: true,
            limits: Limits::default(),
            reason: None,
        }
    }

    /// 运行态读数不代表板载档位，即使旧缓存中还有档位数据。
    #[test]
    fn runtime_dpi_reports_no_onboard_stages() {
        let snap = Snapshot {
            caps: Caps::MOUSE_DPI.read_only(),
            dpi_current: Some(800),
            dpi: vec![400, 800],
            stage_active: 1,
            dpi_min: 100,
            dpi_max: 25600,
            ..Snapshot::default()
        };
        let mut entries = Vec::new();
        push_snapshot(&mut entries, &snap);
        let dpi = entries
            .iter()
            .find(|entry| entry.field == "dpi")
            .unwrap()
            .value
            .as_ref()
            .unwrap();
        assert_eq!(dpi["current"], 800);
        assert_eq!(dpi["stages"], json!([]));
        assert!(dpi["active"].is_null());
        assert!(!entries.iter().any(|entry| entry.field == "polling_hz"));
    }

    /// `trace` 段只在真的抓到帧时输出：元数据报告（`list`）不该凭空多一段
    /// 空数组，用户贴报告时也不用猜这段是什么意思。
    #[test]
    fn report_includes_trace_only_when_frames_exist() {
        let dev = fake_device();
        let mut observed = Observation::default();
        observed.frames.push(trace::Frame {
            dir: "out",
            at_ms: 0,
            hex: "11 FF 00 00".into(),
            outcome: None,
        });
        observed.frames.push(trace::Frame {
            dir: "in",
            at_ms: 3,
            hex: "11 FF 00 00".into(),
            outcome: Some("error"),
        });
        let json = serde_json::to_string(&device_report(1, &dev, observed)).expect("序列化");
        assert!(json.contains("\"trace\""), "{json}");
        assert!(json.contains("\"dir\":\"out\""), "{json}");
        assert!(json.contains("\"outcome\":\"error\""), "{json}");
        assert!(json.contains("\"dropped\":0"), "{json}");

        let json =
            serde_json::to_string(&device_report(1, &dev, Observation::default())).expect("序列化");
        assert!(!json.contains("\"trace\""), "没有帧就不该输出 trace 段");
    }

    /// 报告只带会话编号和脱敏元数据：HID 路径、实例与物理身份一个都不能
    /// 出现，测试也不依赖真实机器的路径或序列号。
    /// 未验证型号的报告必须自洽：没有注册项、标了回退来源、写入为 false。
    /// 用户提交报告时，这三项决定了维护者能判断"读得到"和"能写"是两回事。
    #[test]
    fn unverified_devices_report_read_only_with_fallback_source() {
        let mut dev = fake_device();
        dev.pid = 0x0007; // 未登记的罗技型号
        dev.driver = Some(crate::driver::fallback(0x046D).expect("罗技通用回退").spec);
        dev.evidence = Some(crate::driver::Verification::Imported);
        dev.writable = false;

        let report = device_report(1, &dev, Observation::default());
        assert!(report.profile.is_none(), "未登记型号不该有注册项");
        assert!(!report.writable, "未验证型号不能报告为可写");
        let fb = report.fallback.expect("必须标出回退来源");
        assert_eq!(fb.protocol, "hidpp");
        assert_eq!(fb.evidence, "imported");
        assert!(!fb.source.is_empty());
    }

    /// 上游运行态授权保持 imported 来源，不伪装为真机验证，也不混入通用回退。
    #[test]
    fn runtime_device_report_keeps_imported_evidence_and_explicit_profile() {
        let mut dev = fake_device();
        let gpw = crate::driver::profile(0x046D, 0xC088).expect("GPW 有线注册项");
        dev.pid = gpw.pid;
        dev.model = gpw.model.into();
        dev.kind = gpw.kind;
        dev.connection = ConnectionType::Wired;
        dev.driver = gpw.driver;
        dev.evidence = Some(gpw.evidence);
        dev.writable = gpw.driver.expect("运行态驱动").writable;
        let report = device_report(1, &dev, Observation::default());
        let matched = report.profile.expect("必须有准确型号来源");
        assert_eq!(matched.evidence, "imported");
        assert_eq!(matched.protocol, Some("hidpp"));
        assert!(matched
            .source
            .contains("f77322f9c8fa3d6ef27685628a5bed8080954ac9"));
        assert!(report.writable);
        assert!(report.fallback.is_none());
        assert_eq!(report.connection, "wired");
    }

    /// 只枚举接收器无法确认配对鼠标，报告保留来源并保持静态只读。
    #[test]
    fn receiver_metadata_report_does_not_claim_paired_device_writes() {
        let mut dev = fake_device();
        let receiver = crate::driver::profile(0x046D, 0xC539).expect("C539 注册项");
        dev.pid = receiver.pid;
        dev.model = receiver.model.into();
        dev.driver = receiver.driver;
        dev.evidence = Some(receiver.evidence);
        dev.writable = false;
        let report = device_report(1, &dev, Observation::default());
        let matched = report.profile.expect("接收器有明确的来源");
        assert_eq!(matched.evidence, "imported");
        assert!(matched
            .source
            .contains("e7304c4c451cc9bb4f206a914844525e67856a28"));
        assert!(!report.writable);
        assert!(report.fallback.is_none());
        assert_eq!(report.connection, "wireless_2g");
    }

    /// 接收器权限来自本次身份和功能观察，不能沿用枚举时的旧权限。
    #[test]
    fn receiver_report_requires_current_binding_observation() {
        let mut dev = fake_device();
        let receiver = crate::driver::profile(0x046D, 0xC539).expect("C539 注册项");
        dev.pid = receiver.pid;
        dev.driver = receiver.driver;
        dev.writable = true;
        for (observed, expected) in [(None, false), (Some(false), false), (Some(true), true)] {
            let report = device_report(
                1,
                &dev,
                Observation {
                    writable: observed,
                    ..Observation::default()
                },
            );
            assert_eq!(report.writable, expected);
        }
        dev.driver.as_mut().expect("运行态规格").writable = false;
        let report = device_report(
            1,
            &dev,
            Observation {
                writable: Some(true),
                ..Observation::default()
            },
        );
        assert!(!report.writable, "观察结果不能覆盖只读规格");
    }

    /// 原 G304 权限策略不依赖新接收器的动态观察字段。
    #[test]
    fn g304_report_keeps_existing_write_policy() {
        let dev = fake_device();
        let report = device_report(
            1,
            &dev,
            Observation {
                writable: Some(false),
                ..Observation::default()
            },
        );
        assert!(report.writable);
    }

    #[test]
    fn report_omits_device_paths_and_instance_ids() {
        let dev = fake_device();
        let report = device_report(1, &dev, Observation::default());
        let json = serde_json::to_string(&report).expect("序列化设备报告");
        assert!(!json.contains("HID#"), "不能包含设备实例路径：{json}");
        assert!(!json.contains("hid#"), "不能包含 HID 接口路径：{json}");
        assert!(!json.contains("USB\\"), "不能包含父设备实例：{json}");
        assert!(json.contains("\"session\":1"));
        assert!(json.contains("\"vid\":\"046D\""));
        assert!(json.contains("\"usage_page\":\"FF00\""));
        assert!(json.contains("\"evidence\":\"persist_verified\""));
        assert!(!json.contains("reads"), "元数据模式不输出 reads 字段");
        // 复合设备的每个集合都要保留；厂商配置集合可能不是主接口。
        assert!(json.contains("\"collections\""));
        assert!(json.contains("\"usage_page\":\"0001\""));
        assert!(json.contains("\"usage_page\":\"FF00\""));
    }

    /// 查询锁覆盖整个查询期间：第二个会话拿不到，释放后才能再次进入。
    #[test]
    fn device_access_lock_covers_the_whole_session() {
        // 本机正在跑 GUI 时锁已由 GUI 持有，跳过互斥断言，避免误报。
        let Ok(first) = acquire_device_access() else {
            return;
        };
        assert!(
            acquire_device_access().is_err(),
            "查询进行中不能再开第二个会话"
        );
        drop(first);
        acquire_device_access().expect("释放后可以再次获取设备访问锁");
    }

    /// 主接口取 group[0] 时，其余集合不能因此从报告里消失。
    #[test]
    fn report_keeps_every_hid_collection() {
        let dev = fake_device();
        let report = device_report(1, &dev, Observation::default());
        assert_eq!(report.collections.len(), 2);
        assert_eq!(report.collections[0].usage_page, "0001");
        assert_eq!(report.collections[1].usage_page, "FF00");
        assert_eq!(report.collections[1].input_report_len, 20);
    }

    /// 没有驱动的设备（无回退的未知型号 / 只读键盘）不发任何厂商命令。
    #[test]
    fn devices_without_vendor_channel_send_no_queries() {
        let mut dev = fake_device();
        dev.driver = None;
        let reads = read_device(&dev);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].field, "vendor_query");
        assert_eq!(reads[0].status, "skipped");
    }

    /// 无应答归“未知”，明确错误归“失败”，两者在报告里可区分。
    #[test]
    fn no_response_is_unknown_and_explicit_errors_are_failed() {
        let timeout = ReadEntry::from_failure(
            "battery",
            ReadFailure::NoResponse("接收器上没有设备应答（鼠标可能已关机或休眠）".into()),
        );
        assert_eq!(timeout.status, "unknown");
        let broken =
            ReadEntry::from_failure("battery", ReadFailure::Failed("设备返回错误 0x01".into()));
        assert_eq!(broken.status, "failed");
        let open = ReadEntry::failed("open", "打开设备失败".into());
        assert_eq!(open.status, "failed");
    }

    /// 快照只输出能力位允许读取的字段，顺序稳定。
    #[test]
    fn snapshot_entries_follow_capabilities() {
        let snap = Snapshot {
            caps: crate::driver::Caps::MOUSE_STAGES,
            dpi: vec![400, 800],
            dpi_min: 200,
            dpi_max: 12000,
            polling_hz: 1000,
            lod: 3,
            ..Snapshot::default()
        };
        let mut out = Vec::new();
        push_snapshot(&mut out, &snap);
        let fields: Vec<&str> = out.iter().map(|e| e.field).collect();
        assert_eq!(fields, vec!["dpi", "polling_hz"]);
        assert!(out.iter().all(|e| e.status == "ok"));
    }

    /// 接收器读到的配对设备名单独输出，顶层仍是接收器型号。
    #[test]
    fn snapshot_reports_paired_device_model() {
        let snap = Snapshot {
            model: "G304".into(),
            ..Snapshot::default()
        };
        let mut out = Vec::new();
        push_snapshot(&mut out, &snap);
        let entry = out
            .iter()
            .find(|e| e.field == "device_model")
            .expect("输出配对设备名");
        assert_eq!(entry.status, "ok");
        assert_eq!(entry.value, Some(serde_json::json!("G304")));
    }

    /// 运行态 DPI 不落在任何档位时活动档为未知；匹配或读不到时才给档位。
    #[test]
    fn snapshot_marks_unmatched_active_stage_unknown() {
        let mut snap = Snapshot {
            caps: crate::driver::Caps::MOUSE_STAGES,
            dpi: vec![400, 800, 1600],
            stage_active: 1,
            dpi_current: Some(1200),
            ..Snapshot::default()
        };
        let dpi_value = |snap: &Snapshot| {
            let mut out = Vec::new();
            push_snapshot(&mut out, snap);
            out.into_iter()
                .find(|e| e.field == "dpi")
                .expect("dpi 项")
                .value
                .expect("dpi 值")
        };

        let value = dpi_value(&snap);
        assert_eq!(value["current"], 1200);
        assert!(
            value["active"].is_null(),
            "不匹配任何档位的运行态 DPI 不能报成默认活动档"
        );

        snap.dpi_current = Some(800);
        let value = dpi_value(&snap);
        assert_eq!(value["current"], 800);
        assert_eq!(value["active"], 1);

        // 只读配置区的驱动没有运行态值：保留配置档位，current 为 null。
        snap.dpi_current = None;
        let value = dpi_value(&snap);
        assert!(value["current"].is_null());
        assert_eq!(value["active"], 1);
    }
}
