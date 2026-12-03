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

use crate::driver::{
    profile, DeviceType, Hidpp, HidppLayout, Limits, Protocol, Rapoo, RapooLayout, Snapshot,
};
use crate::hid::{self, ConnectionType, HidDevice};

/// 报告结构版本。新增字段不要求旧消费方升级；改变已有字段语义时递增。
/// v2：`dpi` 增加 `current`；运行态 DPI 无法匹配档位时 `active` 为 `null`。
pub const SCHEMA_VERSION: u32 = 2;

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
    /// 是否有厂商配置通道。不代表写入能力已经验证。
    pub writable: bool,
    /// 只读模式下的逐项读取结果；元数据模式不输出这个字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reads: Option<Vec<ReadEntry>>,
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

    /// 超时/无应答保留为“未知”，其它错误才算失败。
    fn from_error(field: &'static str, error: String) -> Self {
        let unknown = ["超时", "无应答", "没有应答", "未应答"]
            .iter()
            .any(|k| error.contains(k));
        Self {
            field,
            status: if unknown { "unknown" } else { "failed" },
            value: None,
            error: Some(error),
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
            .map(|(i, dev)| device_report(i as u32 + 1, dev, None))
            .collect(),
    })
}

/// 显式只读查询：重新枚举并选中会话编号对应的设备。
///
/// 未知型号保持纯元数据（不发厂商命令）。查询期间持有与 GUI 共用的
/// 单实例互斥体：GUI 正在运行、或另一个诊断进程正在查询时拒绝执行，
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
    let reads = read_device(dev);
    Ok(Report {
        schema_version: SCHEMA_VERSION,
        app_version: env!("CARGO_PKG_VERSION"),
        os: os_info(),
        mode: "read_only",
        devices: vec![device_report(session, dev, Some(reads))],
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
    std::fs::write(&path, json).map_err(|e| format!("写入报告失败：{e}"))?;
    Ok(path)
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

fn device_report(session: u32, dev: &HidDevice, reads: Option<Vec<ReadEntry>>) -> DeviceReport {
    let matched = profile(dev.vid, dev.pid);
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
            protocol: p.driver.map(|spec| match spec.protocol {
                Protocol::Rapoo(_) => "rapoo",
                Protocol::Hidpp(_) => "hidpp",
            }),
        }),
        writable: dev.driver.is_some(),
        reads,
    }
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

fn read_device(dev: &HidDevice) -> Vec<ReadEntry> {
    let Some(spec) = dev.driver else {
        // 未知型号与只读键盘都没有厂商配置通道：零厂商请求。
        return vec![ReadEntry::skipped(
            "vendor_query",
            "没有可用的厂商配置通道，未发送厂商命令",
        )];
    };
    match spec.protocol {
        Protocol::Rapoo(layout) => read_rapoo(dev, layout, spec.limits),
        Protocol::Hidpp(layout) => read_hidpp(dev, layout, spec.limits),
    }
}

fn read_rapoo(dev: &HidDevice, layout: &'static RapooLayout, limits: Limits) -> Vec<ReadEntry> {
    let mut out = Vec::new();
    let mut driver = match Rapoo::open_read_only(&dev.path, layout, limits) {
        Ok(driver) => driver,
        Err(e) => return vec![ReadEntry::from_error("open", e)],
    };
    match driver.read_only_snapshot() {
        Ok(snap) => push_snapshot(&mut out, &snap),
        Err(e) => out.push(ReadEntry::from_error("snapshot", e)),
    }
    if layout.caps.battery.read {
        match driver.read_only_battery() {
            Ok(Some(level)) => out.push(ReadEntry::ok("battery", json!(level))),
            Ok(None) => out.push(ReadEntry::from_error(
                "battery",
                "设备未返回有效电量".into(),
            )),
            Err(e) => out.push(ReadEntry::from_error("battery", e)),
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
) -> Vec<ReadEntry> {
    let mut out = Vec::new();
    let mut driver = match Hidpp::open_read_only(&dev.path, layout, limits) {
        Ok(driver) => driver,
        Err(e) => return vec![ReadEntry::from_error("open", e)],
    };
    match driver.read_only_snapshot() {
        Ok(snap) => push_snapshot(&mut out, &snap),
        Err(e) => out.push(ReadEntry::from_error("snapshot", e)),
    }
    if driver.has_battery_feature() {
        match driver.read_only_battery() {
            Ok(Some(level)) => out.push(ReadEntry::ok("battery", json!(level))),
            Ok(None) => out.push(ReadEntry::from_error(
                "battery",
                "设备未应答电量查询".into(),
            )),
            Err(e) => out.push(ReadEntry::from_error("battery", e)),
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
        // `current: null` 标明未经运行态确认。
        let active = match snap.dpi_current {
            Some(current) => (snap.dpi.get(snap.stage_active as usize) == Some(&current))
                .then_some(snap.stage_active),
            None => Some(snap.stage_active),
        };
        out.push(ReadEntry::ok(
            "dpi",
            json!({
                "stages": snap.dpi,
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
            limits: Limits::default(),
            reason: None,
        }
    }

    /// 报告只带会话编号和脱敏元数据：HID 路径、实例与物理身份一个都不能
    /// 出现，测试也不依赖真实机器的路径或序列号。
    #[test]
    fn report_omits_device_paths_and_instance_ids() {
        let dev = fake_device();
        let report = device_report(1, &dev, None);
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
        let report = device_report(1, &dev, None);
        assert_eq!(report.collections.len(), 2);
        assert_eq!(report.collections[0].usage_page, "0001");
        assert_eq!(report.collections[1].usage_page, "FF00");
        assert_eq!(report.collections[1].input_report_len, 20);
    }

    /// 没有厂商通道的设备（未知型号 / 只读键盘）不发任何厂商命令。
    #[test]
    fn devices_without_vendor_channel_send_no_queries() {
        let mut dev = fake_device();
        dev.driver = None;
        let reads = read_device(&dev);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].field, "vendor_query");
        assert_eq!(reads[0].status, "skipped");
    }

    /// 超时归“未知”，其它错误归“失败”，两者在报告里可区分。
    #[test]
    fn timeouts_are_unknown_not_failed() {
        let timeout = ReadEntry::from_error("battery", "读取超时".into());
        assert_eq!(timeout.status, "unknown");
        let broken = ReadEntry::from_error("battery", "设备返回错误 0x01".into());
        assert_eq!(broken.status, "failed");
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
