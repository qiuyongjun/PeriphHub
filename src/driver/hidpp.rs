//! Logitech HID++ 2.0：Lightspeed 板载配置与已登记有线型号的运行态读取。
//!
//! Frames are 20 bytes on the `0xFF00/0x0002` collection:
//! `11 devIdx featureIdx (func<<4 | swid) params…`. The receiver answers with
//! the same header; `featureIdx == 0xFF` marks an error frame.
//!
//! Only the *long* channel works here: on the 7-byte `0xFF00/0x0001`
//! collection the receiver just replies with HID++ 1.0 `0x8F` error frames.
//!
//! Settings come from two places:
//! * `0x1000` battery, `0x2201` the DPI the sensor is running *right now*;
//! * `0x8100` onboard profiles — the flash sector that holds the five DPI
//!   stages and the report rate, i.e. everything that survives a power cycle.
//!   Writing it means recomputing the sector's CRC16, see `write_sector`.
//!
//! Verified sector layouts are data: `[device.hidpp]` in
//! `registry/devices.toml`. Models without one use `None` until their layout
//! has been checked on real hardware. Raw bytes, CRCs and the experiments
//! behind them: `docs/logitech-g304.md`, `docs/protocol-onboarding.md`.

use std::sync::Arc;
use std::time::{Duration, Instant};

mod runtime;
pub use runtime::HidppRuntime;
use runtime::{parse_current_report_rate, parse_report_rates, parse_sensor_count, DpiRange};

use super::clock::{Clock, SystemClock};
use super::transport::{HidTransport, OverlappedHid, SendError};
use super::{
    hz_from_interval_ms, interval_ms_from_hz, Access, Caps, Cmd, ConfirmResult, Driver, Limits,
    ReadFailure, Snapshot, WriteError, WriteOutcome,
};

const REPORT_LEN: usize = 20;
/// 错误帧里错误码的位置（`params[1]`）。短于这个位置的一截只是被截断的
/// 应答：缺少错误码时不能拿 0 冒充设备的结论。
const ERROR_CODE_AT: usize = 5;
/// 一次请求至少要收到多长的应答才算数：4 字节头部 + 1 字节载荷。
///
/// 长通道上的应答固定 20 字节，短帧只可能是上一帧的残片或设备插进来的
/// 异常帧；头部恰好匹配时也不能拿它当结论，否则后到的完整应答会被漏掉
/// （见 `await_reply`）。需要读数据的请求各自声明更大的下限。
const REPLY_MIN: usize = 5;
const SW_ID: u8 = 0x0A;
const TIMEOUT_MS: u32 = 600;
/// 整扇区读的总预算。单块 600ms × 16 块会把采集线程拖住近 10 秒，
/// 设备休眠时必须尽快失败，交给 worker 的退避/重连。
const SECTOR_BUDGET_MS: u64 = 1500;
/// 设备名读取的总预算与长度上限；长度来自设备应答，必须有上界。
const NAME_BUDGET_MS: u64 = 2000;
const NAME_MAX: usize = 64;
/// 接收器可能在运行期换配另一只鼠标；周期性用设备名复核，避免拿旧布局
/// 写新设备的扇区。
const IDENTITY_EVERY: Duration = Duration::from_secs(30);

/// Feature ids this driver knows. The index is resolved at open time: a device
/// reports a feature as "not present" by answering with index 0.
const F_DEVICE_NAME: u16 = 0x0005;
/// 设备固件信息。function 0 的返回里带 **Unit UUID**：每台设备自己的编号，
/// 同一接收器换配另一只同型号鼠标时会变，是名称之外的实例身份。
const F_DEVICE_FW_VERSION: u16 = 0x0003;
const F_BATTERY_LEVEL_STATUS: u16 = 0x1000;
const F_ADJUSTABLE_DPI: u16 = 0x2201;
const F_ONBOARD_PROFILES: u16 = 0x8100;
const F_REPORT_RATE: u16 = 0x8060;

/// `G304`'s HERO sensor: 200–12000 DPI, the whole range the firmware accepts.
pub const DPI_MIN: u16 = 200;
pub const DPI_MAX: u16 = 12000;

/// 未验证型号的当前 DPI 写入范围。传感器上限未知，这里只给一个宽范围；
/// 写超范围时设备会拒绝/回读，不会碰板载配置。
const GENERIC_DPI_MIN: u16 = 100;
const GENERIC_DPI_MAX: u16 = 26000;

/// 一个经过真机验证的 HID++ 板载 profile 布局。
///
/// HID++ 的 feature 发现、报文、CRC 和分块传输是协议层；这里只放某型号
/// 扇区的结构：长度、尾读规则、profile 字段偏移与档位数。
///
/// 这些字段全部来自 `registry/devices.toml` 的 `[device.hidpp]` 表，逐项是
/// 纯数字，新增型号不必再写 Rust 常量。能力位（`Caps`）不在这里：它是
/// 「型号 × 固件」的属性，随 [`crate::driver::DriverSpec`] 一起传进来。
/// 未验证型号用 `None`，只能改当前 DPI，不碰扇区。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidppLayout {
    /// 设备自报名字里必须包含的片段（不区分大小写）；空值不能确认型号身份。
    pub name_contains: &'static str,
    pub sector_len: usize,
    /// 尾部那次读取的起点。G304 拒绝从 240 起读，所以从 239 开始。
    pub tail_read_at: usize,
    /// 尾读开头有多少字节与上一块重复，读取时丢掉。
    pub tail_overlap: usize,
    /// 扇区读取的块大小（每次 `0x50` 读这么多载荷）。
    pub read_chunk: usize,
    /// 扇区写入的块大小（每次 `0x70` 写这么多载荷）。
    pub write_chunk: usize,
    /// Profile sector offsets (little endian), verified against the live sector.
    pub report_rate_at: usize,
    pub default_index_at: usize,
    pub dpi_at: usize,
    pub stages: usize,
    /// 该固件是否把应答里的 `swid` 清零。G304 接收器实测返回 `0x00` 而不是
    /// 请求里的 `0x0A`，此时标准 HID++ 的 swid 校验必须关掉，只按设备索引
    /// 和功能索引匹配；其他型号保持严格校验，挡住接收器上别的软件的应答。
    pub zeroed_reply_swid: bool,
}

impl HidppLayout {
    /// 只有明确的型号条件才能确认接收器后配对设备的布局。
    pub fn supports_name(&self, name: &str) -> bool {
        let expected = self.name_contains.trim();
        !expected.is_empty()
            && name
                .to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase())
    }
}

/// 这一帧是不是写类命令：`func<<4 | swid` 的高半字节 ≥ 6 是扇区写入/提交。
///
/// HID++ 2.0 的板载 profile 功能号里，0–5 是读、6 以上是写。回放测试用它
/// 证明只读会话没有写过设备。
pub(crate) fn is_write_frame(frame: &[u8]) -> bool {
    frame.get(3).is_some_and(|b| b >> 4 >= 6)
}

/// 能力必须同时有注册表声明、实际特性和所需的板载布局支持。
fn caps_for(base: Caps, has_dpi: bool, has_battery: bool, has_profile: bool) -> Caps {
    let pick = |access: Access, present: bool| {
        if present {
            access
        } else {
            Access::NONE
        }
    };
    Caps {
        dpi: pick(base.dpi, has_dpi),
        dpi_stages: pick(base.dpi_stages, has_dpi && has_profile),
        polling: pick(base.polling, has_profile),
        // 电量只看 `0x1000` 是否应答；协议没有写入电量的命令。
        battery: if has_battery {
            Access::READ_ONLY
        } else {
            Access::NONE
        },
        ..Caps::default()
    }
}

/// 会话权限与型号运行态策略共用一处，诊断和桌面驱动不会各自推断。
struct SessionMode {
    read_only: bool,
    writable: bool,
    runtime: Option<&'static HidppRuntime>,
}

pub struct Hidpp {
    io: Box<dyn HidTransport>,
    dev_idx: u8,
    name: String,
    /// Feature indexes, resolved once. `None` = the device does not have it.
    f_name: Option<u8>,
    f_fw: Option<u8>,
    /// 设备实例编号（`0x0003` function 0 的 Unit UUID，十六进制）。名称只
    /// 说明型号：同一接收器换配另一只同型号鼠标时名字一模一样，靠它区分
    /// 实例。读不到时为 `None`，身份复核退回按名字比较。
    unit_id: Option<String>,
    f_battery: Option<u8>,
    f_dpi: Option<u8>,
    f_onboard: Option<u8>,
    runtime: Option<&'static HidppRuntime>,
    runtime_dpi: Option<DpiRange>,
    f_report_rate: Option<u8>,
    runtime_rates: Vec<u16>,
    /// Sector holding the active profile, from the control sector's first entry.
    profile_sector: Option<u16>,
    /// 已验证的板载布局。接收器可以配对其他鼠标，而扇区偏移/CRC 是型号
    /// 专有的；`None` 表示未验证，只能改当前 DPI，不碰扇区。
    layout: Option<&'static HidppLayout>,
    limits: Limits,
    /// 注册表声明的能力块，来自 `[device.caps]`。feature discovery 之后由
    /// [`caps_for`] 与本机实际应答取交集，未验证型号再降级成只读。
    caps: Caps,
    /// Last profile read: DPI stages, report rate, default index. Kept so a
    /// burst of edits does not re-read the whole sector per command.
    stages: Vec<u16>,
    /// 设备扇区里**实际存着**的默认档位。只有写成功了才会变。
    default_index: u8,
    /// 用户刚切到、还没落盘的档位。切档本身立刻作用于传感器，落盘攒到下一次
    /// 周期读取时做一次（见 `flush_default_stage`）。
    pending_default: Option<u8>,
    /// 扇区已写成功、但提交后的实时 DPI 没恢复回去时的目标值。
    ///
    /// 留到下一次周期轮询补偿，不在失败路径里重试：设备休眠或超时时，反复
    /// 读写只会把采集线程卡死在这一个错误上。
    pending_restore: Option<u16>,
    /// 当前回报率，领域单位 Hz；扇区里存的是整数毫秒间隔。
    polling_hz: u16,
    /// 是否校验应答里的 swid。由型号的板载布局决定；未知型号沿用标准行为。
    match_swid: bool,
    /// 周期落盘失败后的重试状态：保留待保存档位，按指数退避再试，避免一次
    /// 休眠超时就把用户的选择丢掉，也避免对永久失败反复写 EEPROM。
    save_failures: u32,
    save_retry_at: Option<Instant>,
    save_error: Option<String>,
    /// 下一次身份复核的时刻。
    identity_due: Instant,
    /// 最近一次复核是否成功。失败时禁止写入，直到复核通过。
    identity_ok: bool,
    /// 已确认接收器上的设备被更换：本会话拒绝读写，等重新插拔重建 worker。
    identity_mismatch: bool,
    /// 只读诊断会话：变更路径在驱动边界一律拒绝，传输层也不做无超时的
    /// 同步发送回退。
    read_only: bool,
    /// 未验证型号：能读不能写。与 `read_only` 分开，因为它仍走普通传输，
    /// 只是把能力位降级并在写入入口拒绝。
    writable: bool,
    /// 请求编号（HID++ swid）。轮转而不是固定值，迟到的上一请求应答不会
    /// 被下一条同 feature/function 的请求吃成自己的数据。
    sw_id: u8,
    /// 协议层的时间来源。生产是墙钟；回放测试注入与传输层共享的虚拟时钟，
    /// 让“总预算耗尽”和应答到达用同一根时间轴（见 `driver::clock`）。
    clock: Arc<dyn Clock>,
}

impl Hidpp {
    pub fn open(
        path: &[u16],
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
    ) -> Result<Hidpp, String> {
        Self::open_with(path, layout, limits, caps, false, true)
    }

    /// 未验证型号的入口：传输与普通会话完全相同（保留同步回退），但能力位
    /// 降级为只读、写入入口直接拒绝。与 [`Self::open_read_only`] 的区别是
    /// 后者是诊断会话，连传输层都不走普通路径。
    pub fn with_policy(
        path: &[u16],
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
        writable: bool,
    ) -> Result<Hidpp, String> {
        Self::open_with(path, layout, limits, caps, false, writable)
    }

    /// 只读诊断入口：打开只做 feature discovery、名称和扇区读取。`apply` /
    /// `apply_batch` / `flush` 在驱动边界直接拒绝，传输层也不回退到无超时
    /// 的同步发送。
    pub fn open_read_only(
        path: &[u16],
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
    ) -> Result<Hidpp, ReadFailure> {
        let io: Box<dyn HidTransport> =
            Box::new(OverlappedHid::open_strict(path, REPORT_LEN).map_err(ReadFailure::Failed)?);
        Self::with_transport(io, Arc::new(SystemClock), layout, limits, caps, true, false)
    }

    /// 已登记运行态型号的桌面读取入口，不接入任何板载扇区。
    pub fn with_runtime_policy(
        path: &[u16],
        runtime: &'static HidppRuntime,
        limits: Limits,
        caps: Caps,
        writable: bool,
    ) -> Result<Hidpp, String> {
        if writable {
            return Err("运行态型号尚未完成写入验证，当前只允许读取".into());
        }
        let io = Box::new(OverlappedHid::open(path, REPORT_LEN)?);
        Self::with_transport_mode(
            io,
            Arc::new(SystemClock),
            None,
            limits,
            caps,
            SessionMode {
                read_only: false,
                writable: false,
                runtime: Some(runtime),
            },
        )
        .map_err(String::from)
    }

    /// 诊断透传同一份型号策略，权限和发送方式继续遵守只读边界。
    pub fn open_runtime_read_only(
        path: &[u16],
        runtime: &'static HidppRuntime,
        limits: Limits,
        caps: Caps,
    ) -> Result<Hidpp, ReadFailure> {
        let io =
            Box::new(OverlappedHid::open_strict(path, REPORT_LEN).map_err(ReadFailure::Failed)?);
        Self::with_transport_mode(
            io,
            Arc::new(SystemClock),
            None,
            limits,
            caps,
            SessionMode {
                read_only: true,
                writable: false,
                runtime: Some(runtime),
            },
        )
    }

    fn open_with(
        path: &[u16],
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
        read_only: bool,
        writable: bool,
    ) -> Result<Hidpp, String> {
        let io: Box<dyn HidTransport> = if read_only {
            Box::new(OverlappedHid::open_strict(path, REPORT_LEN)?)
        } else {
            Box::new(OverlappedHid::open(path, REPORT_LEN)?)
        };
        Self::with_transport(
            io,
            Arc::new(SystemClock),
            layout,
            limits,
            caps,
            read_only,
            writable,
        )
        .map_err(String::from)
    }

    /// 只读快照：不补写待落档位、不恢复 DPI（`prefer_pending = false`）。
    pub fn read_only_snapshot(&mut self) -> Result<Snapshot, ReadFailure> {
        read_snapshot(self, false)
    }

    /// 诊断用：设备是否声明了电量功能。不代表这次查询一定能应答。
    pub fn has_battery_feature(&self) -> bool {
        self.f_battery.is_some()
    }

    /// 只读电量：跳过 `settle_pending_restore` / `settle_default_stage`，
    /// 诊断会话不得触发任何补偿写入。
    pub fn read_only_battery(&mut self) -> Result<Option<u8>, String> {
        self.check_identity(false);
        if self.identity_mismatch {
            return Err("接收器上的设备已更换，请重新插拔接收器".into());
        }
        let Some(fi) = self.f_battery else {
            return Ok(None);
        };
        let Some(r) = self.call(fi, 0, &[])? else {
            return Ok(None);
        };
        // [level%, levelStatus, chargingStatus, externalPower]
        Ok(r.get(4).copied().filter(|&v| v <= 100))
    }

    /// 当前板载默认档索引；未读到扇区时为 `None`。只供诊断/自检读取基线。
    pub fn onboard_default(&self) -> Option<u8> {
        (!self.stages.is_empty()).then_some(self.default_index)
    }

    /// 自检恢复入口的公共边界：只读会话、未验证型号和没有已验证布局的
    /// 会话都不能借这两个方法写设备。
    fn restore_guard(&self, action: &str) -> Result<(), String> {
        if self.read_only {
            return Err(format!("只读诊断会话不能{action}"));
        }
        if !self.writable {
            return Err("该型号尚未完成真机验证，当前只允许读取".into());
        }
        if self.layout.is_none() {
            return Err(format!("没有已验证的板载布局，不能{action}"));
        }
        Ok(())
    }

    /// 自检恢复用：把板载默认档写回 `idx`，运行态 DPI 由调用方另行恢复。
    ///
    /// 返回值只反映“默认档是否已确认落盘”：扇区回读成功、仅提交后的
    /// 实时 DPI 恢复失败时仍按成功返回，运行态由 `pending_restore` 补偿。
    pub fn restore_onboard_default(&mut self, idx: u8) -> Result<(), String> {
        self.restore_guard("恢复默认档")?;
        let Some(layout) = self.layout else {
            return Err("没有已验证的板载布局，无法恢复默认档".into());
        };
        if idx as usize >= layout.stages {
            return Err(format!("默认档位 {idx} 超出布局范围"));
        }
        // 用待保存状态标记这次写默认档：扇区回读成功时 update_profile 会清掉
        // 它；仍然留着就说明没有确认落盘，不能把失败报成成功。
        self.pending_default = Some(idx);
        let result = self.update_profile(layout, |data| {
            if data[layout.default_index_at] == idx {
                return false;
            }
            data[layout.default_index_at] = idx;
            true
        });
        match result {
            Ok(()) => {
                self.pending_default = None;
                self.clear_save_failure();
                Ok(())
            }
            Err(e) if self.pending_default.is_none() => {
                // 扇区已经落盘，只是实时 DPI 恢复失败：持久化基线已达成。
                crate::log::line(
                    "WARN",
                    &format!("恢复默认档后运行态 DPI 未恢复：{}", e.message()),
                );
                Ok(())
            }
            Err(e) => Err(e.message().to_string()),
        }
    }

    /// 把传感器放回提交前的实时值并回读确认；自检恢复也走这里。
    ///
    /// 恢复值必须落在该型号的已证实范围内；内部补偿路径用
    /// [`Self::restore_live_dpi_inner`]，不受自检入口的边界限制。
    pub fn restore_live_dpi(&mut self, live: u16) -> Result<(), String> {
        self.restore_guard("恢复运行态 DPI")?;
        let (min, max) = self.limits.dpi;
        if live < min || live > max {
            return Err(format!("运行态 DPI {live} 超出已证实范围 {min}–{max}"));
        }
        self.restore_live_dpi_inner(live)
    }

    fn restore_live_dpi_inner(&mut self, live: u16) -> Result<(), String> {
        let Some(fi) = self.f_dpi else {
            return Ok(());
        };
        if self.read_dpi(fi)? == live {
            return Ok(());
        }
        self.set_current_dpi(live)
    }

    /// 用任意传输实现构造驱动：生产走 `open`，测试注入假实现。
    fn with_transport(
        io: Box<dyn HidTransport>,
        clock: Arc<dyn Clock>,
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
        read_only: bool,
        writable: bool,
    ) -> Result<Hidpp, ReadFailure> {
        Self::with_transport_mode(
            io,
            clock,
            layout,
            limits,
            caps,
            SessionMode {
                read_only,
                writable,
                runtime: None,
            },
        )
    }

    /// 按显式策略初始化；新型号不会改变已有接收器的探测顺序与报文。
    fn with_transport_mode(
        io: Box<dyn HidTransport>,
        clock: Arc<dyn Clock>,
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
        mode: SessionMode,
    ) -> Result<Hidpp, ReadFailure> {
        let mut dev = Hidpp {
            io,
            clock: clock.clone(),
            dev_idx: 0,
            name: String::new(),
            f_name: None,
            f_fw: None,
            unit_id: None,
            f_battery: None,
            f_dpi: None,
            f_onboard: None,
            runtime: mode.runtime,
            runtime_dpi: None,
            f_report_rate: None,
            runtime_rates: Vec::new(),
            profile_sector: None,
            layout: None,
            limits,
            caps,
            stages: Vec::new(),
            default_index: 0,
            pending_default: None,
            pending_restore: None,
            polling_hz: 1000,
            match_swid: layout.map(|l| !l.zeroed_reply_swid).unwrap_or(true),
            save_failures: 0,
            save_retry_at: None,
            save_error: None,
            identity_due: clock.now(),
            identity_ok: true,
            identity_mismatch: false,
            read_only: mode.read_only,
            writable: mode.writable,
            sw_id: SW_ID,
        };
        dev.dev_idx = dev.find_device()?.ok_or_else(|| {
            ReadFailure::NoResponse("接收器上没有设备应答（鼠标可能已关机或休眠）".into())
        })?;
        // 功能发现失败（超时/错误帧）不能当成“没有这个功能”：那是暂时性
        // 通信问题，交给上层重连；只有设备明确回索引 0 才算不支持。
        dev.f_name = dev.feature(F_DEVICE_NAME)?;
        dev.f_battery = dev.feature(F_BATTERY_LEVEL_STATUS)?;
        dev.f_dpi = dev.feature(F_ADJUSTABLE_DPI)?;
        if dev.runtime.is_none() {
            dev.f_onboard = dev.feature(F_ONBOARD_PROFILES)?;
        }
        // 身份锚点要在读名称、定布局**之前**取：名称和布局是型号相关的，
        // 只在这之后才记编号的话，接收器在中间换配另一只鼠标就会留下
        // “旧设备的布局 + 新设备的编号”这种组合，后续复核只比编号就再也
        // 发现不了型号变化。收尾时用同一个编号再核对一次（见
        // `confirm_identity_after_open`）。
        match dev.feature(F_DEVICE_FW_VERSION) {
            Ok(fi) => dev.f_fw = fi,
            Err(e) => crate::log::line(
                "WARN",
                &format!(
                    "查询设备实例编号功能失败，身份复核退回设备名：{}",
                    e.message()
                ),
            ),
        }
        match dev.read_unit_id() {
            Ok(id) => dev.unit_id = id,
            Err(e) => crate::log::line(
                "WARN",
                &format!("读取设备实例编号失败，身份复核退回设备名：{}", e.message()),
            ),
        }
        if let Some(fi) = dev.f_name {
            dev.name = dev.read_name(fi)?;
        }
        if let Some(runtime) = dev.runtime {
            if !runtime.supports_name(&dev.name) {
                return Err(ReadFailure::Failed("设备型号与运行态配置不匹配".into()));
            }
        }
        // 只有布局存在、型号名匹配、扇区大小一致，并且真的找到了一个
        // 启用的 profile 扇区，才允许写板载配置。`None`（未验证布局）
        // 仍可改当前 DPI，但不碰扇区。
        let layout_ok = match layout {
            Some(l)
                if l.supports_name(&dev.name)
                    && dev.onboard_sector_size()? == Some(l.sector_len as u16) =>
            {
                Some(l)
            }
            _ => None,
        };
        let profile_sector = match layout_ok {
            Some(l) => dev.find_profile_sector(l)?,
            None => None,
        };
        let verified = layout_ok.filter(|_| profile_sector.is_some());
        dev.layout = verified;
        dev.profile_sector = profile_sector;
        if let Some(l) = verified {
            // 首次读扇区可能碰上设备刚休眠；不降级布局，下一次 snapshot
            // 会再试。错误至少留一条日志，别让它静默消失。
            if let Err(e) = dev.load_profile(l) {
                crate::log::line(
                    "WARN",
                    &format!("读取板载配置失败（将由轮询重试）：{}", e.message()),
                );
            }
        } else {
            // 未验证型号没有可信的传感器范围；当前 DPI 不是持久配置。
            // 可写会话给一个宽范围，让读取到的值仍能在编辑器里微调；
            // 只读会话（厂商回退）只展示读到的值。
            dev.limits.dpi = (GENERIC_DPI_MIN, GENERIC_DPI_MAX);
            if dev.f_onboard.is_some() {
                let policy = if mode.writable {
                    "已限制为仅修改当前 DPI"
                } else {
                    "当前会话只读取，不写入"
                };
                crate::log::line(
                    "WARN",
                    &format!(
                        "{} 的板载配置布局未验证，{policy}",
                        if dev.name.is_empty() {
                            "未知型号"
                        } else {
                            &dev.name
                        }
                    ),
                );
            }
        }
        if dev.runtime.is_some() {
            dev.discover_runtime()?;
        }
        // 名称与布局都读完了：用同一个实例编号再核对一次，确认这中间没有
        // 换配过设备。
        dev.confirm_identity_after_open()?;
        Ok(dev)
    }

    /// Sends one request and waits for the answer with the same header.
    ///
    /// `need` 是这次请求要用的最小应答长度：短于此的帧一律不算应答。
    fn xfer(
        &mut self,
        frame: &[u8; REPORT_LEN],
        want_feature: u8,
        need: usize,
        ms: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        self.send_request(frame)
            .map_err(|e| e.message().to_string())?;
        self.await_reply(frame, want_feature, need, ms)
    }

    /// 只负责把请求交给传输层。发送与等待应答拆开后，调用方才能区分
    /// “命令没送达”和“送达后没读到应答”，两者的可恢复性不同。
    fn send_request(&mut self, frame: &[u8; REPORT_LEN]) -> Result<(), SendError> {
        self.io.send(frame)
    }

    /// 等待与请求头匹配的应答；预算按整个请求计算。
    ///
    /// `need` 之外的帧不算应答：长通道上应答是定长 20 字节，比请求需要的
    /// 长度还短的帧是残片，即使设备索引/功能号恰好对得上也要继续等——否则
    /// 先到的 4 字节残片会让紧随其后的完整应答被丢在队列里，查询白白超时。
    /// 真的只见到短帧时，返回“应答过短”而不是超时：那是协议异常，不是设备
    /// 没反应。
    fn await_reply(
        &mut self,
        frame: &[u8; REPORT_LEN],
        want_feature: u8,
        need: usize,
        ms: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let budget = Duration::from_millis(ms as u64);
        let start = self.clock.now();
        // 是否见到过“头部匹配但长度不够”的帧：超时时据此把结论从“没应答”
        // 改成“应答被截断”，两种故障的排查方向完全不同。
        let mut saw_short = false;
        loop {
            // 预算按"整个请求"算，而不是每次读都从头等一遍。只有预算真的用光
            // 才取消这次读：取消会让驱动丢掉已经到达的那一帧，能不用就不用。
            // 剩余预算必须用**注入的时钟**算。`start.elapsed()` 走的是真实
            // 单调时钟：回放推进的是虚拟时间，收下一条陈旧帧后真实时间几乎
            // 没走，预算原封不动，迟到的应答就被当成预算内到达。
            let left = budget.saturating_sub(self.clock.now().saturating_duration_since(start));
            if left.is_zero() {
                break;
            }
            let Some(buf) = self.io.recv(left)? else {
                break;
            };
            // Errors carry feature index 0xFF; everything else echoes the
            // feature and function we asked for. 同一 feature 下不同功能的
            // 迟到应答（例如上一次读扇区）不能被当成当前请求的结果。
            //
            // 错误帧的请求回显位置不同：`[3]` 是出错的 feature，`[4]` 是
            // function/SWID（见 docs/logitech-g304.md 的真机记录）。不回显
            // 匹配会让另一请求的迟到错误中止当前查询，甚至把已经发出的
            // 写入误判成 Rejected。
            //
            // SW_ID 是请求方自己的编号：接收器上可能同时有别家软件在说话，
            // 用它再把别人的应答挡掉一层。`zeroed_reply_swid` 的型号（G304）
            // 实测应答 swid 被清零，沿用 `match_swid=false` 的兼容策略。
            let complete_runtime = self.runtime.is_none()
                || matches!(
                    (buf.first(), buf.len()),
                    (Some(0x10), 7) | (Some(0x11), REPORT_LEN)
                );
            let short = buf.len() < need || !complete_runtime;
            let same_device = buf.get(1) == frame.get(1);
            let is_error = buf.get(2) == Some(&0xFF);
            // 截断的错误帧只有半个头部：错误码还没到，不能当成设备已经
            // 给出结论。让它和普通短帧一样继续等，别提前结束这次查询。
            let complete_error = is_error && buf.len() > ERROR_CODE_AT;
            let same_feature = buf.get(2) == Some(&want_feature);
            let same_func = buf.get(3).map(|b| b & 0xF0) == Some(frame[3] & 0xF0);
            let same_sw = !self.match_swid || buf.get(3).map(|b| b & 0x0F) == Some(frame[3] & 0x0F);
            let error_echoes = complete_error
                && buf.get(3) == Some(&want_feature)
                && buf.get(4).map(|b| b & 0xF0) == Some(frame[3] & 0xF0)
                && (!self.match_swid || buf.get(4).map(|b| b & 0x0F) == Some(frame[3] & 0x0F));
            let accept = same_device
                && ((error_echoes && complete_runtime)
                    || (!is_error && same_feature && same_func && same_sw && !short));
            // 在过滤前记录并标注结果：短帧、迟到帧和错误帧本身就是排查
            // “设备没反应/值不对”的证据，只留最终接受的应答会丢掉现场。
            let outcome = if !same_device {
                "other-device"
            } else if accept && is_error {
                "error"
            } else if is_error && !complete_error {
                // 被截断的错误帧按 short 记：它既不是完整错误，也不是应答。
                "short"
            } else if short && !is_error {
                // 长度不足的普通帧即使头部匹配也不能当成完整应答。
                "short"
            } else if accept {
                "accepted"
            } else if same_feature && same_func {
                "late"
            } else {
                "stale"
            };
            // 只有“像是本次请求的应答、只是被截断”才值得在超时后改报协议
            // 异常；别家设备的短帧、别人的迟到帧都只是噪声。
            saw_short |= short && !is_error && same_device && same_feature && same_func && same_sw;
            crate::driver::trace::push_in(&buf, outcome);
            if accept {
                return Ok(Some(buf));
            }
        }
        if saw_short {
            // 设备确实回了、只是短得不完整：和“没应答”分开报，否则排查会
            // 一直往休眠/线缆方向找。
            return Err(format!("应答过短（不足 {need} 字节，无法解析）"));
        }
        Ok(None)
    }

    /// 取下一条请求编号。0 留给“未指定”，避免和零化应答的固件混淆。
    fn next_swid(&mut self) -> u8 {
        self.sw_id = (self.sw_id + 1) & 0x0F;
        if self.sw_id == 0 {
            self.sw_id = 1;
        }
        self.sw_id
    }

    /// 普通请求：只要头部完整就算应答。
    fn call_within(
        &mut self,
        feature: u8,
        func: u8,
        params: &[u8],
        ms: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        self.call_within_need(feature, func, params, REPLY_MIN, ms)
    }

    /// 要读数据的请求：明确声明需要的最小应答长度，短帧不会被当成结果。
    fn call_within_need(
        &mut self,
        feature: u8,
        func: u8,
        params: &[u8],
        need: usize,
        ms: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let swid = self.next_swid();
        let f = build_frame(self.dev_idx, feature, func, swid, params);
        // 诊断会话才收集：普通采集线程在这里只多一次 thread_local 判断。
        crate::driver::trace::push("out", &f);
        let r = self.xfer(&f, feature, need, ms)?;
        match r {
            Some(r) if r.get(2) == Some(&0xFF) => Err(error_message(&r)),
            other => Ok(other),
        }
    }

    fn call(&mut self, feature: u8, func: u8, params: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.call_within(feature, func, params, TIMEOUT_MS)
    }

    /// Finds the device index the mouse answers on (1 for a single paired
    /// device, but a receiver can hold several).
    ///
    /// 保留发送、读取和协议错误：超时或错误帧只说明这个索引没有可用设备，
    /// 继续扫下一个；通道本身故障必须上报。统一压成 `NoResponse` 会让
    /// 严格发送失败看起来像鼠标休眠，诊断也会误报 unknown。
    fn find_device(&mut self) -> Result<Option<u8>, ReadFailure> {
        let indices = self
            .runtime
            .map(|spec| spec.device_index..=spec.device_index)
            .unwrap_or(1..=6u8);
        for idx in indices {
            self.dev_idx = idx;
            // A sleeping mouse simply never answers, so pings stay short: six
            // silent indices must not stall the reconnect for seconds.
            let swid = self.next_swid();
            let frame = build_frame(idx, 0x00, 0, swid, &[]);
            crate::driver::trace::push("out", &frame);
            self.send_request(&frame).map_err(|e| {
                if e.timed_out() {
                    ReadFailure::NoResponse(e.message().to_string())
                } else {
                    ReadFailure::Failed(e.message().to_string())
                }
            })?;
            match self
                .await_reply(&frame, 0x00, 4, 250)
                .map_err(ReadFailure::Failed)?
            {
                // 错误帧 = 空槽或未配对：这个索引没有可用设备。
                Some(r) if r.get(2) == Some(&0xFF) => continue,
                Some(_) => return Ok(Some(idx)),
                None => continue,
            }
        }
        Ok(None)
    }

    /// Feature index of `id`, or `None` when the device explicitly says it does
    /// not have it. 通信失败返回 `Err`：超时和错误帧是暂时性问题，不能让它
    /// 变成“本次会话永远没有 DPI/回报率/电量”。
    fn feature(&mut self, id: u16) -> Result<Option<u8>, ReadFailure> {
        let Some(r) = self.call(0x00, 0, &id.to_be_bytes())? else {
            return Err(ReadFailure::NoResponse(format!("查询功能 0x{id:04X} 超时")));
        };
        match r.get(4).copied() {
            // 索引 0 = 设备明确表示没有这个功能。
            Some(0) => Ok(None),
            Some(idx) => Ok(Some(idx)),
            // 短帧是协议异常，不能当成“不支持”缓存一整个会话。
            None => Err(ReadFailure::Failed(format!(
                "查询功能 0x{id:04X} 的应答过短"
            ))),
        }
    }

    /// 板载配置信息页里的扇区大小（G304 为 0x00FF）。读不到或不是 255 时
    /// 不能套用本驱动的扇区布局。超时向上传播，避免一次休眠把布局降级。
    fn onboard_sector_size(&mut self) -> Result<Option<u16>, ReadFailure> {
        let Some(fi) = self.f_onboard else {
            return Ok(None);
        };
        // 扇区大小在信息页尾部，至少要 13 字节才读得到。
        let Some(r) = self.call_within_need(fi, 0, &[], 13, TIMEOUT_MS)? else {
            return Err(ReadFailure::NoResponse("读取板载配置信息超时".into()));
        };
        if r.len() < 13 {
            return Ok(None);
        }
        Ok(Some(u16::from_be_bytes([r[11], r[12]])))
    }

    /// The name arrives three characters at a time. This firmware treats the
    /// offset as a *character* index, so chunks are 3 apart (see docs).
    ///
    /// 短帧在这里是**协议异常**，不是“名字到此为止”：设备偶尔会在上一帧
    /// 还没发完时插进来一帧。静默当作结束会返回空名或截断名，而名字是布局
    /// 验证的唯一依据——验证不过就悄悄降级成“只能改当前 DPI”，一次通信
    /// 抖动换来整个会话不能写扇区。所以每个分片都声明自己需要的长度
    /// （头 5 字节、分片 7 字节），短帧由 `await_reply` 继续等下一帧；
    /// 真的只有短帧时按 `feature()` 的口径向上报错，不静默截断。
    fn read_name(&mut self, feature: u8) -> Result<String, ReadFailure> {
        // 整个名字共用一个预算：长度字节由设备给出，不能让它把 open/复核
        // 拖上几十秒。
        let deadline = self.clock.now() + Duration::from_millis(NAME_BUDGET_MS);
        let head = self.name_call(feature, 0, &[], REPLY_MIN, deadline)?;
        let Some(head) = head else {
            return Err(ReadFailure::NoResponse("读取设备名超时".into()));
        };
        // 长度 0 是设备明确说“没有名字”（和 `feature()` 里的索引 0 同理），
        // 属于有效答复；帧短到没有这个字节才是异常。
        let Some(&len) = head.get(4) else {
            return Err(ReadFailure::Failed("读取设备名的应答过短".into()));
        };
        let len = len as usize;
        if len > NAME_MAX {
            return Err(ReadFailure::Failed(format!("设备名长度异常（{len} 字节）")));
        }
        let mut bytes = Vec::with_capacity(len);
        let mut off = 0usize;
        while off < len {
            let r = self.name_call(feature, 1, &[off as u8], 7, deadline)?;
            let Some(r) = r else {
                return Err(ReadFailure::NoResponse("读取设备名超时".into()));
            };
            // 截断的分片同样过不了 `supports_name`，结果一样是静默降级，
            // 只是更难查，所以不 break，直接报错。
            let Some(chunk) = r.get(4..7) else {
                return Err(ReadFailure::Failed("读取设备名的分片应答过短".into()));
            };
            bytes.extend_from_slice(chunk);
            off += 3;
        }
        let end = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
        Ok(String::from_utf8_lossy(&bytes[..end]).trim().to_string())
    }

    /// 受总预算约束的一次名字分片请求。`need` 是该分片的有效长度：
    /// 头请求要 1 个长度字节（5），分片请求要 3 个名字字节（7）。
    fn name_call(
        &mut self,
        feature: u8,
        func: u8,
        params: &[u8],
        need: usize,
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>, ReadFailure> {
        let left = deadline.saturating_duration_since(self.clock.now());
        if left.is_zero() {
            return Err(ReadFailure::NoResponse("读取设备名超时".into()));
        }
        let ms = (left.as_millis() as u32).clamp(1, TIMEOUT_MS);
        Ok(self.call_within_need(feature, func, params, need, ms)?)
    }

    /// 读设备实例编号：`0x0003` function 0 的 `[实体数, Unit UUID(4), 协议支持(2)]`。
    ///
    /// 规范里 Unit UUID 是设备自己的编号，换配另一只鼠标就会变；全零表示
    /// 固件没写入编号，不能当凭证。读不到时返回 `None`，由调用方退回按
    /// 名字复核——身份增强不能把可写设备整体禁掉。
    fn read_unit_id(&mut self) -> Result<Option<String>, ReadFailure> {
        let Some(fi) = self.f_fw else {
            return Ok(None);
        };
        let Some(r) = self.call_within_need(fi, 0, &[], 9, TIMEOUT_MS)? else {
            return Err(ReadFailure::NoResponse("读取设备实例编号超时".into()));
        };
        let Some(uuid) = r.get(5..9) else {
            return Err(ReadFailure::Failed("设备实例编号应答过短".into()));
        };
        if uuid.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        // 诊断轨迹会原样保存应答帧：这个编号能关联到具体硬件，登记之后
        // 报告里出现的每一处都会被替换成同一个占位。
        crate::driver::trace::redact_id([uuid[0], uuid[1], uuid[2], uuid[3]]);
        Ok(Some(uuid.iter().map(|b| format!("{b:02X}")).collect()))
    }

    /// 周期性核对接收器上的设备身份。
    ///
    /// 布局（扇区偏移、CRC、档位地址）是按型号验证的；接收器换配另一只
    /// 鼠标后，USB 句柄和 feature 索引仍可能可用，但布局已经不能代表它。
    /// 名称只能区分型号——换配同型号时完全一样——所以优先比 Unit UUID
    /// （一次往返），读不到编号的型号退回名字。读失败只让写入暂时失效
    /// （可能是休眠），身份真的变了才终止会话。
    fn check_identity(&mut self, force: bool) {
        if self.identity_mismatch {
            return;
        }
        // 没有名字也没有实例编号的设备无从复核；不能因此把可写设备全禁掉。
        if self.name.is_empty() && self.unit_id.is_none() {
            return;
        }
        let now = self.clock.now();
        if !force && now < self.identity_due {
            return;
        }
        self.identity_due = now + IDENTITY_EVERY;
        if self.unit_id.is_some() {
            match self.read_unit_id() {
                Ok(Some(id)) => {
                    if Some(&id) == self.unit_id.as_ref() {
                        self.identity_ok = true;
                    } else {
                        self.on_identity_changed(&format!("实例编号 {id}"));
                    }
                }
                // 设备这次没报编号：退回名字复核，不能把“读不到编号”当成换配。
                Ok(None) => self.check_identity_by_name(),
                // 休眠/超时：不能据此断定换了设备，但下次写入前必须复核成功。
                Err(_) => self.identity_ok = false,
            }
            return;
        }
        self.check_identity_by_name();
    }

    /// 没有实例编号时的复核：名字变了才算换配（区分不了同型号）。
    fn check_identity_by_name(&mut self) {
        let Some(fi) = self.f_name else {
            return;
        };
        if self.name.is_empty() {
            return;
        }
        match self.read_name(fi) {
            Ok(name) if name.eq_ignore_ascii_case(&self.name) => self.identity_ok = true,
            Ok(name) => self.on_identity_changed(&format!("设备名「{name}」")),
            Err(_) => self.identity_ok = false,
        }
    }

    /// 打开会话收尾：确认名称与布局属于**同一台**设备。
    ///
    /// 名称、扇区大小和布局都是型号相关的，实例编号在打开开始时已经取过；
    /// 接收器可能在两者之间换配另一只鼠标。这里再取一次身份，和锚点对不上
    /// 就直接让会话失败——后续周期复核只比编号，发现不了“旧布局配新设备”
    /// 这种组合，真按旧布局写进去就是改错设备。
    fn confirm_identity_after_open(&mut self) -> Result<(), ReadFailure> {
        let same = if self.unit_id.is_some() {
            match self.read_unit_id() {
                Ok(Some(id)) => Some(&id) == self.unit_id.as_ref(),
                // 没有回报编号：确认不了同一台，但也不能据此判定换了设备。
                Ok(None) => {
                    self.mark_identity_unconfirmed("初始化后设备没有回报实例编号");
                    return Ok(());
                }
                Err(e) => {
                    self.mark_identity_unconfirmed(&format!(
                        "初始化后读取设备实例编号失败：{}",
                        e.message()
                    ));
                    return Ok(());
                }
            }
        } else if let Some(fi) = self.f_name {
            // 没有实例编号的型号退回设备名：至少挡住换型号的换配。
            if self.name.is_empty() {
                return Ok(());
            }
            match self.read_name(fi) {
                Ok(name) => name.eq_ignore_ascii_case(&self.name),
                Err(e) => {
                    self.mark_identity_unconfirmed(&format!(
                        "初始化后重读设备名失败：{}",
                        e.message()
                    ));
                    return Ok(());
                }
            }
        } else {
            return Ok(());
        };
        if !same {
            return Err(self.identity_changed_during_open());
        }
        self.identity_ok = true;
        // 刚核对过，首个快照不必再读一遍。
        self.identity_due = self.clock.now() + IDENTITY_EVERY;
        Ok(())
    }

    /// 收尾没能确认身份：暂禁止写入，交给周期复核。读失败不等于换了设备，
    /// 不能让一次超时把整个会话判死。
    fn mark_identity_unconfirmed(&mut self, reason: &str) {
        self.identity_ok = false;
        crate::log::line("WARN", &format!("{reason}，写入暂停到下一次复核"));
    }

    /// 初始化期间换了设备：清掉旧设备的布局与待写状态，并给出可上报的原因。
    fn identity_changed_during_open(&mut self) -> ReadFailure {
        self.invalidate_device_state();
        crate::log::line(
            "WARN",
            "接收器上的设备在初始化期间更换，已停止读写；请重新插拔接收器",
        );
        ReadFailure::Failed("接收器上的设备在初始化期间更换，已停止读写；请重新插拔接收器".into())
    }

    /// 确认换了另一台设备：旧布局、待落盘状态和实例编号全部作废，本会话
    /// 停止读写，等重新插拔重建 worker。
    fn on_identity_changed(&mut self, seen: &str) {
        self.invalidate_device_state();
        crate::log::line(
            "WARN",
            &format!(
                "接收器上的设备已从「{}」变为{seen}，已停止读写；请重新插拔接收器",
                self.name
            ),
        );
    }

    /// 作废旧设备的一切：布局、待落盘档位、DPI 补偿、能力位和实例编号。
    ///
    /// 身份变化和“初始化期间换配”共用这一段，避免两处漏清同一批字段。
    fn invalidate_device_state(&mut self) {
        self.identity_mismatch = true;
        self.identity_ok = false;
        self.layout = None;
        self.profile_sector = None;
        self.pending_default = None;
        self.pending_restore = None;
        self.save_failures = 0;
        self.save_retry_at = None;
        self.save_error = None;
        self.limits.dpi = (GENERIC_DPI_MIN, GENERIC_DPI_MAX);
        self.unit_id = None;
        self.runtime_dpi = None;
        self.f_report_rate = None;
        self.runtime_rates.clear();
    }

    /// 后台周期读取前的身份复核：没有待补写时沿用缓存；有待补写时必须
    /// 当场确认，否则接收器换配后旧布局会写进新设备。
    fn check_identity_before_settle(&mut self) {
        let pending = self.pending_default.is_some() || self.pending_restore.is_some();
        self.check_identity(pending);
    }

    fn read_dpi(&mut self, feature: u8) -> Result<u16, ReadFailure> {
        // DPI 在高字节，至少要 7 字节才能解析；更短的帧继续等，不当成结果。
        let r = self
            .call_within_need(
                feature,
                2,
                &[0],
                if self.runtime.is_some() {
                    REPORT_LEN
                } else {
                    7
                },
                TIMEOUT_MS,
            )?
            .ok_or_else(|| ReadFailure::NoResponse("读取 DPI 超时".into()))?;
        if r.len() < 7 {
            return Err(ReadFailure::Failed("DPI 应答过短".into()));
        }
        let dpi = u16::from_be_bytes([r[5], r[6]]);
        if self.runtime.is_some() {
            let range = self
                .runtime_dpi
                .as_ref()
                .ok_or_else(|| ReadFailure::Failed("尚未获得传感器 DPI 范围".into()))?;
            return range.parse_current(&r, 0);
        }
        Ok(dpi)
    }

    /// 读取型号实际声明的范围和回报率，不为未验证设备填入猜测值。
    fn discover_runtime(&mut self) -> Result<(), ReadFailure> {
        self.limits.dpi = (0, 0);
        if let Some(fi) = self.f_dpi {
            let count = self
                .call_within_need(fi, 0, &[], 7, TIMEOUT_MS)?
                .ok_or_else(|| ReadFailure::NoResponse("读取传感器数量超时".into()))?;
            if parse_sensor_count(&count)? > 0 {
                let reply = self
                    .call_within_need(fi, 1, &[0], REPORT_LEN, TIMEOUT_MS)?
                    .ok_or_else(|| ReadFailure::NoResponse("读取 DPI 范围超时".into()))?;
                let range = DpiRange::parse(&reply, 0)?;
                self.limits.dpi = (range.min, range.max);
                self.runtime_dpi = Some(range);
            } else {
                self.f_dpi = None;
            }
        }
        self.f_report_rate = self.feature(F_REPORT_RATE)?;
        if let Some(fi) = self.f_report_rate {
            let reply = self
                .call_within_need(fi, 0, &[], 7, TIMEOUT_MS)?
                .ok_or_else(|| ReadFailure::NoResponse("读取回报率支持列表超时".into()))?;
            self.runtime_rates = parse_report_rates(&reply)?;
        }
        Ok(())
    }

    /// 运行态快照没有板载档位；读取失败向上传递，不能返回默认值冒充成功。
    fn read_runtime_snapshot(&mut self) -> Result<Snapshot, ReadFailure> {
        let dpi_current = match self.f_dpi {
            Some(fi) => Some(self.read_dpi(fi)?),
            None => None,
        };
        let polling_hz = match self.f_report_rate {
            Some(fi) => {
                let reply = self
                    .call_within_need(fi, 1, &[0], 7, TIMEOUT_MS)?
                    .ok_or_else(|| ReadFailure::NoResponse("读取当前回报率超时".into()))?;
                parse_current_report_rate(&reply, &self.runtime_rates)?
            }
            None => 0,
        };
        Ok(Snapshot {
            model: self.name.clone(),
            unit_id: self.unit_id.clone(),
            caps: self.current_caps(),
            dpi_current,
            dpi_min: self.limits.dpi.0,
            dpi_max: self.limits.dpi.1,
            polling_hz,
            ..Snapshot::default()
        })
    }

    // ---- onboard profiles -------------------------------------------------

    /// Reads the control sector and returns the sector of the first enabled
    /// profile. The table is `sector(2, BE) + enabled + pad`, ended by 0xFFFF.
    /// 读失败向上传播：暂时性通信错误不能让布局在整个会话里降级。
    fn find_profile_sector(&mut self, layout: &HidppLayout) -> Result<Option<u16>, ReadFailure> {
        let Some(fi) = self.f_onboard else {
            return Ok(None);
        };
        let ctrl = self.read_sector(layout, fi, 0)?;
        for entry in ctrl.chunks(4) {
            if entry.len() < 4 || entry[0] == 0xFF {
                break;
            }
            if entry[2] != 0 {
                return Ok(Some(u16::from_be_bytes([entry[0], entry[1]])));
            }
        }
        Ok(None)
    }

    /// One sector: `read_chunk`-byte reads, then a tail read at
    /// `tail_read_at` whose first `tail_overlap` bytes repeat the previous
    /// block. The G304 refuses to start a read at 240, hence 239 + overlap 1.
    fn read_sector(
        &mut self,
        layout: &HidppLayout,
        fi: u8,
        sector: u16,
    ) -> Result<Vec<u8>, ReadFailure> {
        if layout.read_chunk != REPORT_LEN - 4
            || layout.tail_overlap >= REPORT_LEN - 4
            || layout.sector_len > u16::MAX as usize
        {
            return Err(ReadFailure::Failed("配置扇区布局超出协议范围".into()));
        }
        let mut out = Vec::with_capacity(layout.sector_len);
        let deadline = self.clock.now() + Duration::from_millis(SECTOR_BUDGET_MS);
        for off in sector_read_offsets(layout) {
            let tail = off == layout.tail_read_at;
            let timeout = if tail {
                "读取配置扇区尾部超时"
            } else {
                "读取配置扇区超时"
            };
            let left = deadline.saturating_duration_since(self.clock.now());
            if left.is_zero() {
                return Err(ReadFailure::NoResponse("读取配置扇区超时".into()));
            }
            let ms = (left.as_millis() as u32).clamp(1, TIMEOUT_MS);
            let r = self
                .call_within_need(
                    fi,
                    5,
                    &[hi(sector), lo(sector), hi(off as u16), lo(off as u16)],
                    REPORT_LEN,
                    ms,
                )?
                .ok_or_else(|| ReadFailure::NoResponse(timeout.to_string()))?;
            // 尾读开头与上一块重叠的字节已经在 `out` 里了。
            let from = if tail { 4 + layout.tail_overlap } else { 4 };
            let short = if tail {
                "配置扇区尾部应答过短"
            } else {
                "配置扇区应答过短"
            };
            out.extend_from_slice(
                r.get(from..REPORT_LEN)
                    .ok_or_else(|| ReadFailure::Failed(short.into()))?,
            );
        }
        if out.len() != layout.sector_len {
            return Err(ReadFailure::Failed("配置扇区长度与布局不一致".into()));
        }
        Ok(out)
    }

    /// 发 startWrite 并按阶段分类错误。
    ///
    /// 只有发送阶段明确失败（非超时）或设备回错误帧时，设备状态才确定未变；
    /// 发送成功后读应答失败同样可能已经送达，必须按未确认处理。
    fn begin_sector_write(&mut self, feature: u8, params: &[u8]) -> Result<(), WriteError> {
        let swid = self.next_swid();
        let f = build_frame(self.dev_idx, feature, 6, swid, params);
        if let Err(e) = self.send_request(&f) {
            return Err(if e.timed_out() {
                WriteError::Unconfirmed(e.message().to_string())
            } else {
                WriteError::Rejected(e.message().to_string())
            });
        }
        match self
            .await_reply(&f, feature, REPLY_MIN, TIMEOUT_MS)
            .map_err(WriteError::Unconfirmed)?
        {
            Some(r) if r.get(2) == Some(&0xFF) => Err(WriteError::Rejected(error_message(&r))),
            Some(_) => Ok(()),
            None => Err(WriteError::Unconfirmed(
                "开始写扇区失败（设备无应答）".into(),
            )),
        }
    }

    /// startWrite → `write_chunk`-byte blocks → commit. The sector is only
    /// accepted when its CRC16 (big endian, last two bytes) covers everything
    /// before it.
    fn write_sector(
        &mut self,
        layout: &HidppLayout,
        fi: u8,
        sector: u16,
        data: &[u8],
    ) -> Result<(), WriteError> {
        let n = data.len();
        if n != layout.sector_len
            || n == 0
            || n > u16::MAX as usize
            || layout.write_chunk != REPORT_LEN - 4
        {
            return Err(WriteError::Rejected("配置扇区长度或写入块大小非法".into()));
        }
        let start = [hi(sector), lo(sector), 0, 0, hi(n as u16), lo(n as u16)];
        // startWrite 还没写任何数据块：只有发送阶段明确失败或设备回错误帧
        // 才能断言设备状态未变；发送后没读到应答仍可能已送达，保守算未确认。
        self.begin_sector_write(fi, &start)?;
        // 从这里开始已经进入写序列，任何失败都可能落盘，统一归 `Unconfirmed`。
        // 末块可以短于块大小（255 = 15×16 + 15，实测被设备接受）。切块
        // 规则在 `block_ranges` 里单独钉死：以前的循环条件写成 `o < n - 1`，
        // 在 n % 16 == 1 时会把最后一个字节整个漏掉。
        for chunk in block_ranges(n, layout.write_chunk) {
            match self.call(fi, 7, &data[chunk]) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(WriteError::Unconfirmed(
                        "写入配置块失败（设备无应答）".into(),
                    ))
                }
                Err(e) => return Err(WriteError::Unconfirmed(e)),
            }
        }
        match self.call(fi, 8, &[]) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(WriteError::Unconfirmed(
                "提交配置扇区失败（设备无应答）".into(),
            )),
            Err(e) => Err(WriteError::Unconfirmed(e)),
        }
    }

    /// 校验完整配置后再更新缓存，坏读数不能替换上一份可信配置。
    fn load_profile(&mut self, layout: &HidppLayout) -> Result<(), ReadFailure> {
        let (fi, sector) = match (self.f_onboard, self.profile_sector) {
            (Some(fi), Some(s)) => (fi, s),
            _ => return Err(ReadFailure::Failed("设备没有板载配置".into())),
        };
        let data = self.read_sector(layout, fi, sector)?;
        if !sector_crc_valid(&data) {
            return Err(ReadFailure::Failed(
                "配置扇区 CRC 校验失败，未更新配置".into(),
            ));
        }
        let profile = parse_profile(&data, layout);
        self.default_index = profile.default_index;
        self.polling_hz = profile.polling_hz;
        self.stages = profile.stages;
        Ok(())
    }

    /// Reads the sector, lets `edit` change it, and writes it back only when
    /// something actually differs — every write costs an erase cycle.
    fn update_profile<F>(&mut self, layout: &HidppLayout, edit: F) -> Result<(), WriteError>
    where
        F: FnOnce(&mut [u8]) -> bool,
    {
        let (fi, sector) = match (self.f_onboard, self.profile_sector) {
            (Some(fi), Some(s)) => (fi, s),
            _ => return Err(WriteError::Rejected("设备没有板载配置".into())),
        };
        // 从这里到 `write_sector` 之前都还没碰设备，失败必须归为 `Rejected`：
        // 上层会立刻纠正界面；归成 `Unconfirmed` 会让用户看到一次不存在的
        // 写入风险，还会触发只读恢复流程。
        let mut data = self
            .read_sector(layout, fi, sector)
            .map_err(|e| WriteError::Rejected(e.message().to_string()))?;
        // 写入是整扇区覆盖：读回的数据一旦损坏，重算 CRC 只会把它“洗白”，
        // 再把坏数据连同其他字段一起写进设备。所以先验证原 CRC，不匹配就
        // 拒绝这次写入。
        if !sector_crc_valid(&data) {
            return Err(WriteError::Rejected(
                "配置扇区 CRC 校验失败，已拒绝写入".into(),
            ));
        }
        // 提交后回读要拿它做差异定位：只重读真正改动过的那几块。
        let before = data.clone();
        let mut changed = edit(&mut data);
        // 提交整扇区会让固件按扇区里的默认档位重新加载传感器；用户刚切到、
        // 还没落盘的档位必须一起写进去，否则这次提交（例如改回报率）会把
        // 实时 DPI 顶回旧档位，界面却还显示新档位。
        let carried = carry_pending_stage(&mut data, self.pending_default, layout.default_index_at);
        if carried.is_some() {
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        // 上一次提交只写成功、DPI 没恢复时，先补完再叠加新的扇区写入；
        // 否则这次会以错误的实时值为基准，把错误状态固化下来。
        self.settle_pending_restore();
        if self.pending_restore.is_some() {
            return Err(WriteError::Rejected(
                "上一次写入后的 DPI 尚未恢复，请稍后重试".into(),
            ));
        }
        // 物理按键切档不经过 pending_default；提交整扇区会让固件按旧默认
        // 档位重载传感器。先记下实时 DPI，写完放回去，否则改回报率这类
        // 无关修改会顺带把用户刚切的档位顶掉。
        //
        // 读不到实时 DPI 就不知道这次提交会不会改掉传感器：宁可拒绝写入，
        // 也不能在运行态未知的情况下提交扇区还报成功。
        let live = match self.f_dpi {
            Some(fi) => Some(
                self.read_dpi(fi)
                    .map_err(|e| WriteError::Rejected(e.message().to_string()))?,
            ),
            None => None,
        };
        stamp_crc(&mut data);
        // 提交的应答可能就丢在这一步：扇区也许已经写进去了，固件也按扇区里的
        // 默认档位重载了传感器。这个提前返回既不能假装成功，也不能把恢复目标
        // 一起丢掉——否则设备停在默认档位的 DPI 上，界面却还显示用户刚选的
        // 那一档，后面的轮询也没有可补偿的目标。
        if let Err(e) = self.write_sector(layout, fi, sector, &data) {
            // 只有已经进入写序列的失败才需要补偿实时 DPI；startWrite 被
            // 明确拒绝时设备状态未变，不用再写一次传感器。
            if matches!(&e, WriteError::Unconfirmed(_)) {
                if let Some(live) = live {
                    if let Err(restore) = self.defer_live_dpi(live) {
                        return Err(WriteError::Unconfirmed(format!(
                            "{}；恢复实时 DPI 失败：{restore}",
                            e.message()
                        )));
                    }
                }
            }
            return Err(e);
        }
        // 每一步都拿到应答只说明命令到了接收器，不说明扇区真被改写：被吞掉
        // 的 commit 会收到上一条应答（`zeroed_reply_swid` 的固件连应答归属都
        // 分不清）。这里回读改动块，用设备自己的数据判定落盘。
        let readback = self.verify_sector(layout, fi, sector, &before, &data);
        if readback.is_ok() {
            // 回读通过说明扇区里的默认档已经是 data 里的值。这个值可能来自
            // 本次编辑（`flush_default_stage`），也可能来自 `carry_pending_stage`；
            // 两种情况下持久化都已确认，不能再报“尚未保存”。
            let stored_default = data[layout.default_index_at];
            self.default_index = stored_default;
            if self.pending_default == Some(stored_default) {
                self.pending_default = None;
                self.clear_save_failure();
            }
        }
        // 扇区没落盘也照样要补偿传感器：commit 可能已经让固件按扇区里的
        // 默认档位重载过，放着不管会把用户当前的档位顶掉。
        let mut error = readback.err();
        if let Some(live) = live {
            if let Err(e) = self.defer_live_dpi(live) {
                // 扇区已经写进去了，不能回报“完全成功”；目标值留在
                // `pending_restore` 里交给下一次轮询补偿，同时把部分成功
                // 告诉调用方纠正界面。
                error.get_or_insert(format!("配置已写入，但恢复 DPI 失败：{e}"));
            }
        }
        match error {
            Some(e) => Err(WriteError::Unconfirmed(e)),
            None => Ok(()),
        }
    }

    /// 提交后回读本次改动覆盖的读块，逐字节比对。
    ///
    /// 只读改动块而不是整扇区：整扇区要 15~16 次往返，而改一个档位通常只动
    /// 一块（改 DPI 会同时动 X/Y 各一块）。读块与 `read_sector` 完全同一套
    /// 对齐——非尾块是 `read_chunk` 的整数倍，尾块从 `tail_read_at` 读、丢掉
    /// 与前一块重叠的 `tail_overlap` 字节。
    fn verify_sector(
        &mut self,
        layout: &HidppLayout,
        fi: u8,
        sector: u16,
        before: &[u8],
        after: &[u8],
    ) -> Result<(), String> {
        let tail_start = layout.tail_read_at + layout.tail_overlap;
        // 末尾两字节是本函数自己重算的 CRC，内容一变它必然跟着变。校验它只会
        // 每次都多读一个尾块，而内容块能对上就说明这次提交整体生效了。
        let content_len = after.len().saturating_sub(2);
        let mut checked: Vec<usize> = Vec::new();
        for (i, (&old, &new)) in before.iter().zip(after).take(content_len).enumerate() {
            if old == new {
                continue;
            }
            // (读起点, 应答里的载荷起点, 载荷覆盖的扇区起点, 覆盖长度)
            let (read_at, from, start, len) = if i < tail_start {
                let at = i / layout.read_chunk * layout.read_chunk;
                (at, 4, at, (REPORT_LEN - 4).min(layout.sector_len - at))
            } else {
                (
                    layout.tail_read_at,
                    4 + layout.tail_overlap,
                    tail_start,
                    layout.sector_len - tail_start,
                )
            };
            if checked.contains(&read_at) {
                continue;
            }
            checked.push(read_at);
            let r = self
                .call(
                    fi,
                    5,
                    &[
                        hi(sector),
                        lo(sector),
                        hi(read_at as u16),
                        lo(read_at as u16),
                    ],
                )?
                .ok_or_else(|| format!("写入后回读扇区 0x{read_at:04X} 超时"))?;
            let got = r
                .get(from..from + len)
                .ok_or_else(|| "写入后回读扇区应答过短".to_string())?;
            let want = &after[start..start + len];
            if got != want {
                let at = got
                    .iter()
                    .zip(want)
                    .position(|(a, b)| a != b)
                    .unwrap_or_default();
                return Err(format!(
                    "写入未落盘：回读 0x{:04X} 得到 {:02X}，目标是 {:02X}",
                    start + at,
                    got[at],
                    want[at]
                ));
            }
        }
        Ok(())
    }

    /// 补偿上一次“扇区已写、DPI 未恢复”的提交。
    ///
    /// 只在周期轮询里重试，不在失败路径里循环。设备休眠时读不到就保留目标，
    /// 等下一次唤醒；恢复成功或确认已经是目标值就清掉。
    fn settle_pending_restore(&mut self) {
        let Some(target) = self.pending_restore else {
            return;
        };
        let Some(fi) = self.f_dpi else {
            self.pending_restore = None;
            return;
        };
        match self.read_dpi(fi) {
            // 上次其实恢复成功了，只是回读失败。
            Ok(now) if now == target => self.pending_restore = None,
            Ok(_) => {
                // `set_current_dpi` 自己会回读比对，成功就等于已经恢复到位。
                if self.set_current_dpi(target).is_ok() {
                    self.pending_restore = None;
                }
            }
            // 设备暂不可达：保留目标，下一次轮询再试。
            Err(_) => {}
        }
    }

    /// 记下恢复目标并当场尽力恢复。
    ///
    /// 目标先落进 `pending_restore` 再动手：提交已经发生、设备可能已经换了
    /// 档位，这一步失败也不能把"该恢复成多少"忘掉，否则只能等用户自己发现。
    /// 当场恢复成功才清掉它。
    fn defer_live_dpi(&mut self, live: u16) -> Result<(), String> {
        self.pending_restore = Some(live);
        match self.restore_live_dpi_inner(live) {
            Ok(()) => {
                self.pending_restore = None;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// 用户明确下的一条实时 DPI 指令。
    ///
    /// 旧补偿目标先作废再写：写成功自不必说；写成功但回读超时（结果未知）
    /// 时更不能留——那条旧目标会在下一次轮询把设备改回去，等于吞掉刚发出、
    /// 很可能已经生效的指令。真实值交给只读确认去读。
    fn set_dpi_from_user(&mut self, value: u16) -> Result<(), String> {
        self.pending_restore = None;
        self.set_current_dpi(value)
    }

    /// 把用户最后选中的档位写回设备扇区。
    ///
    /// 只在"下一次周期读取"时调用，而不是每次点档位都调：写一次意味着读回
    /// 255 字节 + 擦写 + 重算 CRC + commit，而连续切档是查看行为的常态。
    /// 代价是断电前最后几次切换可能没落盘，设备会回到旧档位——运行态不受影响。
    fn flush_default_stage(&mut self, layout: &HidppLayout) -> Result<(), String> {
        let Some(idx) = self.pending_default else {
            // 没有待保存内容：上一次的失败提示也一并清掉。
            self.clear_save_failure();
            return Ok(());
        };
        let (Some(_), Some(_)) = (self.f_onboard, self.profile_sector) else {
            // 没有可写的板载配置：档位只存在于固件运行态。
            self.pending_default = None;
            self.clear_save_failure();
            return Ok(());
        };
        if idx == self.default_index {
            self.pending_default = None;
            self.clear_save_failure();
            return Ok(());
        }
        let result = self.update_profile(layout, |data| {
            if data[layout.default_index_at] == idx {
                return false;
            }
            data[layout.default_index_at] = idx;
            true
        });
        match result {
            Ok(()) => {}
            // 扇区回读成功、只有提交后的实时 DPI 没恢复：持久化目标已达成，
            // 运行态由 `pending_restore` 补偿，不能把这次保存报成失败。
            Err(e) if self.pending_default.is_none() => {
                crate::log::line(
                    "WARN",
                    &format!("默认档已保存，但恢复实时 DPI 失败：{}", e.message()),
                );
            }
            Err(e) => return Err(e.message().to_string()),
        }
        self.default_index = idx;
        self.pending_default = None;
        self.clear_save_failure();
        Ok(())
    }

    fn clear_save_failure(&mut self) {
        self.save_failures = 0;
        self.save_retry_at = None;
        self.save_error = None;
    }

    /// 落盘失败保留待保存档位并退避重试：成功确认后才清空，否则退出时
    /// 还能补存；失败原因随快照回传，让界面能说明“只是还没落盘”。
    fn settle_default_stage(&mut self) {
        let Some(layout) = self.layout else {
            self.pending_default = None;
            self.clear_save_failure();
            return;
        };
        if self.pending_default.is_none() {
            return;
        }
        if self.save_retry_at.is_some_and(|at| self.clock.now() < at) {
            return;
        }
        if let Err(e) = self.flush_default_stage(layout) {
            // 扇区已经落盘、只是提交后的实时 DPI 没恢复：`pending_default`
            // 已被 update_profile 清掉，这不是“尚未保存”，不能让界面在
            // 断电提示里撒谎。DPI 恢复由 pending_restore 单独补偿。
            if self.pending_default.is_none() {
                return;
            }
            self.save_failures = self.save_failures.saturating_add(1);
            // 5s、10s、20s、40s，之后每分钟一次；设备休眠时不要每轮都写 EEPROM。
            let shift = self.save_failures.saturating_sub(1).min(4);
            let delay = Duration::from_secs((5u64 << shift).min(60));
            self.save_retry_at = Some(self.clock.now() + delay);
            if self.save_error.as_deref() != Some(e.as_str()) {
                crate::log::line("WARN", &format!("保存默认档位失败：{e}"));
            }
            self.save_error = Some(format!("默认档位尚未保存：{e}"));
        }
    }

    /// 退出路径的严格版本：错误交给调用方记录，不在这里吞掉。
    fn flush_default_stage_checked(&mut self) -> Result<(), String> {
        let Some(layout) = self.layout else {
            self.pending_default = None;
            self.clear_save_failure();
            return Ok(());
        };
        self.flush_default_stage(layout)
    }

    fn current_caps(&self) -> Caps {
        let has_profile =
            self.layout.is_some() && self.f_onboard.is_some() && self.profile_sector.is_some();
        let mut caps = caps_for(
            self.caps,
            self.f_dpi.is_some(),
            self.f_battery.is_some(),
            has_profile,
        );
        if self.runtime.is_some() {
            if self.runtime_dpi.is_none() {
                caps.dpi = Access::NONE;
            }
            if self.f_report_rate.is_some() && !self.runtime_rates.is_empty() {
                caps.polling = Access {
                    read: self.caps.polling.read,
                    write: false,
                };
            }
        }
        // 未验证型号一律只读：这份结果同时驱动界面控件与写入校验，不能只
        // 在一处生效。
        if self.writable {
            caps
        } else {
            caps.read_only()
        }
    }

    fn set_current_dpi(&mut self, value: u16) -> Result<(), String> {
        let fi = self
            .f_dpi
            .ok_or_else(|| "该设备不支持调整 DPI".to_string())?;
        let b = value.to_be_bytes();
        // X and Y are separate fields; write both so a device that really
        // splits the axes cannot end up with mismatched halves.
        //
        // 没有应答就是没写进去：鼠标休眠时这是常态，不能当作成功——界面上
        // 会留下一个设备其实没有的值，用户再点下一步就是基于假值算的。
        self.call(fi, 3, &[0, b[0], b[1], b[0], b[1]])?
            .ok_or_else(|| "设置 DPI 无应答".to_string())?;
        // 有应答也只说明命令到了接收器：接收器会吞掉写命令、照样回上一条
        // 应答。传感器到底改没改只有回读能答，否则界面显示 1600、设备还是
        // 800，下一次点档位就是基于假值算的。
        let now = self.read_dpi(fi)?;
        if now != value {
            return Err(format!("回读 DPI 为 {now}，期望 {value}"));
        }
        Ok(())
    }
}

/// 一帧长报文：`11 devIdx feature (func<<4|swid) params…`。
///
/// 参数超过 16 字节时截断，而不是越界 panic：长帧只有这么多载荷。
fn build_frame(dev_idx: u8, feature: u8, func: u8, sw_id: u8, params: &[u8]) -> [u8; REPORT_LEN] {
    let mut f = [0u8; REPORT_LEN];
    f[0] = 0x11;
    f[1] = dev_idx;
    f[2] = feature;
    f[3] = (func << 4) | (sw_id & 0x0F);
    for (i, b) in params.iter().take(REPORT_LEN - 4).enumerate() {
        f[4 + i] = *b;
    }
    f
}

/// 错误应答的文案。`await_reply` 只接受带错误码的完整错误帧；这里的兜底
/// 宁可说“不完整”，也不能把缺失的错误码报成 0（看起来像设备明确拒绝）。
fn error_message(reply: &[u8]) -> String {
    match reply.get(ERROR_CODE_AT) {
        Some(code) => format!("设备返回错误 0x{code:02X}"),
        None => "设备返回了不完整的错误帧".to_string(),
    }
}

/// 扇区读取的起始偏移：从 0 开始每 `read_chunk` 字节一次，再补一次尾读。
/// G304 拒绝从 240 起读，尾部 15 字节靠与上一块重叠一个字节取回。
fn sector_read_offsets(layout: &HidppLayout) -> impl Iterator<Item = usize> {
    (0..layout.tail_read_at)
        .step_by(layout.read_chunk)
        .chain(std::iter::once(layout.tail_read_at))
}

/// 写扇区时的分块（末块可短）。
///
/// 单独抽出来是因为边界条件曾经写错过：`o < n - 1` 在 `n % 16 == 1` 时会
/// 漏掉最后一个字节。现在有测试直接钉住 1 / 16 / 17 / 255 这几种长度。
fn block_ranges(n: usize, chunk: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    (0..n).step_by(chunk).map(move |o| o..(o + chunk).min(n))
}

/// 重算并写入扇区尾部的 CRC16（大端）。
fn stamp_crc(data: &mut [u8]) {
    let crc_at = data.len() - 2;
    let crc = crc16(&data[..crc_at]);
    data[crc_at..].copy_from_slice(&crc.to_be_bytes());
}

/// 整扇区提交会让固件按扇区里的默认档位重载传感器。把待落盘的档位并进
/// 这次要提交的数据，避免无关修改（如回报率）把它顶回旧档位。
/// 返回实际并入扇区的档位；扇区里已经是该档位时返回 `None`。
fn carry_pending_stage(
    data: &mut [u8],
    pending: Option<u8>,
    default_index_at: usize,
) -> Option<u8> {
    let idx = pending?;
    if data[default_index_at] == idx {
        return None;
    }
    data[default_index_at] = idx;
    Some(idx)
}

/// 一条合批里对 profile 扇区的修改。扇区只读一次、写一次、提交一次。
enum SectorEdit {
    Byte(usize, u8),
    Le16(usize, u16),
}

/// 从 profile 扇区里解出可编辑字段。
struct Profile {
    stages: Vec<u16>,
    default_index: u8,
    polling_hz: u16,
}

fn parse_profile(data: &[u8], layout: &HidppLayout) -> Profile {
    debug_assert_eq!(data.len(), layout.sector_len);
    let mut stages = Vec::with_capacity(layout.stages);
    for i in 0..layout.stages {
        stages.push(u16::from_le_bytes([
            data[layout.dpi_at + i * 2],
            data[layout.dpi_at + i * 2 + 1],
        ]));
    }
    // A trailing 0 means "that stage is not configured".
    while stages.len() > 1 && stages.last() == Some(&0) {
        stages.pop();
    }
    Profile {
        stages,
        default_index: data[layout.default_index_at],
        // 扇区存整数毫秒间隔；0（未设置）按 1000 Hz 处理。
        polling_hz: hz_from_interval_ms(data[layout.report_rate_at]),
    }
}

fn hi(v: u16) -> u8 {
    (v >> 8) as u8
}

fn lo(v: u16) -> u8 {
    (v & 0xFF) as u8
}

/// 扇区最后两字节（大端）必须覆盖前面的全部内容。读回的数据用这个判定，
/// 写回前不通过就不碰设备。
fn sector_crc_valid(data: &[u8]) -> bool {
    let Some(crc_at) = data.len().checked_sub(2) else {
        return false;
    };
    data[crc_at..] == crc16(&data[..crc_at]).to_be_bytes()
}

/// CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF), the one Logitech's sectors
/// use. Verified against the live sector: stored bytes equal this value.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// 只读地读出一份配置快照。
///
/// 不能用于写后确认以外的“顺手补写”场景：这个函数本身不补 DPI、不落档位。
/// `prefer_pending` 只影响“当前档位”的推断，不会向设备发写命令。
fn read_snapshot(dev: &mut Hidpp, prefer_pending: bool) -> Result<Snapshot, ReadFailure> {
    dev.check_identity(false);
    if dev.identity_mismatch {
        return Err(ReadFailure::Failed(
            "接收器上的设备已更换，请重新插拔接收器".into(),
        ));
    }
    if dev.runtime.is_some() {
        return dev.read_runtime_snapshot();
    }
    let caps = dev.current_caps();
    if let Some(layout) = dev.layout {
        dev.load_profile(layout)?;
    }
    let live = match dev.f_dpi {
        Some(fi) => Some(dev.read_dpi(fi)?),
        None => None,
    };
    let current = live.unwrap_or_else(|| *dev.stages.first().unwrap_or(&0));
    let stages = if dev.layout.is_none() || dev.stages.is_empty() {
        vec![current]
    } else {
        dev.stages.clone()
    };
    // The mouse's own DPI button moves the sensor without touching the
    // profile, so the active stage is whichever one matches right now.
    // Two stages can hold the same DPI, in which case the profile's own
    // default index is the better guess. 用户刚切、还没落盘的那一档优先：
    // 扇区里读回的还是旧值。
    let pending = if prefer_pending {
        dev.pending_default
    } else {
        None
    };
    let default = pending
        .map(|i| i as usize)
        .unwrap_or(dev.default_index as usize)
        .min(stages.len() - 1);
    let active = if stages.get(default) == Some(&current) {
        default
    } else {
        stages.iter().position(|&v| v == current).unwrap_or(default)
    };

    Ok(Snapshot {
        model: dev.name.clone(),
        unit_id: dev.unit_id.clone(),
        caps,
        polling_hz: if caps.polling.read { dev.polling_hz } else { 0 },
        lod: 0,
        motion: false,
        stage_count: stages.len() as u8,
        stage_active: active as u8,
        dpi_current: live,
        dpi: stages,
        dpi_min: dev.limits.dpi.0,
        dpi_max: dev.limits.dpi.1,
        debounce_press: 0,
        debounce_release: 0,
        sleep_min: 0,
        line_corr: false,
        wave_corr: false,
        save_error: dev.save_error.clone(),
    })
}

impl Driver for Hidpp {
    fn snapshot(&mut self) -> Result<Snapshot, String> {
        // 身份复核必须在任何补写之前：换配设备后旧布局的地址不再可信。
        // 没有待补写时按 30 秒周期复核；有待补写时必须强制复核，否则缓存
        // 窗口内换配的新设备会沿用旧布局。
        self.check_identity_before_settle();
        if self.identity_mismatch {
            return Err("接收器上的设备已更换，请重新插拔接收器".into());
        }
        // 身份未确认（可能只是休眠）时只读不写，待落盘状态留到复核成功。
        if self.identity_ok {
            // 先补完上一次没恢复的 DPI，再把待落默认档位写掉：这样下面读到的
            // index、当前 DPI 都是同一次写入之后的状态，不会一会儿新一会儿旧。
            self.settle_pending_restore();
            self.settle_default_stage();
        }
        read_snapshot(self, true).map_err(String::from)
    }

    fn battery(&mut self) -> Result<Option<u8>, String> {
        // 浮窗模式下全量读是停掉的，电量这条 20 秒的心跳就成了唯一会定期
        // 经过驱动的地方——待落的档位和没恢复的 DPI 都在这里补。
        self.check_identity_before_settle();
        if self.identity_mismatch {
            return Err("接收器上的设备已更换，请重新插拔接收器".into());
        }
        if self.identity_ok {
            self.settle_pending_restore();
            self.settle_default_stage();
        }
        let Some(fi) = self.f_battery else {
            return Ok(None);
        };
        let Some(r) = self.call(fi, 0, &[])? else {
            return Ok(None);
        };
        // [level%, levelStatus, chargingStatus, externalPower]
        Ok(r.get(4).copied().filter(|&v| v <= 100))
    }

    fn apply(&mut self, cmd: Cmd, snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
        self.apply_batch(&[cmd], snap)
    }

    /// 一轮输入里可能同时改多个档位/回报率。逐条执行会让每条命令各做一次
    /// 整扇区读 + 写 + 提交；这里合并成一次，顺序语义仍按命令先后：
    /// 切档立刻作用传感器，扇区提交后最后再把当前档位的 DPI 放回去。
    fn apply_batch(
        &mut self,
        cmds: &[Cmd],
        snap: &mut Snapshot,
    ) -> Result<WriteOutcome, WriteError> {
        if self.read_only {
            return Err(WriteError::Rejected("只读诊断会话不能写入设备".into()));
        }
        if !self.writable {
            // 未验证型号：能力位已经全部降级，这里再挡一次，避免能力位之外的
            // 路径（例如将来新增的命令）绕过。
            return Err(WriteError::Rejected(
                "该型号尚未完成真机验证，当前只允许读取".into(),
            ));
        }
        // 能力模型就是写入边界：界面按 `Caps` 隐藏控件，但过期页面或程序
        // 调用仍可能把命令送到这里。先做纯内存的整批校验，连身份复核的
        // 读包都不发；布局新增 `READ_ONLY` 字段后不会再被写进去。
        let caps = self.current_caps();
        for cmd in cmds {
            if caps.supports(*cmd) {
                continue;
            }
            return Err(WriteError::Rejected(
                match cmd {
                    Cmd::Dpi(..) | Cmd::Activate(_) => "该设备不支持调整 DPI",
                    Cmd::Polling(_) => "该设备不支持调整回报率",
                    _ => "该设备不支持这个设置",
                }
                .into(),
            ));
        }
        // 每批写入前都强制复核。30 秒的周期复核会留下一个窗口：接收器换配
        // 另一只鼠标后，旧布局仍可能被写进新设备。复核失败就拒绝，宁可让
        // 用户重试也不能写错设备。
        self.check_identity(true);
        if self.identity_mismatch {
            return Err(WriteError::Rejected(
                "接收器上的设备已更换，已拒绝写入；请重新插拔接收器".into(),
            ));
        }
        if !self.identity_ok {
            return Err(WriteError::Rejected(
                "无法确认接收器上仍是同一台设备，已拒绝写入".into(),
            ));
        }
        let Some(layout) = self.layout else {
            // 未验证布局只能改当前 DPI，没有扇区可合批。先把整批校验完再动
            // 设备：`Rejected` 的契约是“设备状态未变”，先写了半批再报拒绝
            // 就变成了误导。
            for cmd in cmds {
                match *cmd {
                    Cmd::Refresh => {}
                    Cmd::Dpi(_, _) if self.f_dpi.is_some() => {}
                    Cmd::Dpi(_, _) => {
                        return Err(WriteError::Rejected("该设备不支持调整 DPI".into()))
                    }
                    Cmd::Polling(_) => {
                        return Err(WriteError::Rejected("该设备不支持调整回报率".into()))
                    }
                    _ => return Err(WriteError::Rejected("该设备不支持这个设置".into())),
                }
            }
            let mut applied = None;
            for cmd in cmds {
                if let Cmd::Dpi(_, v) = *cmd {
                    let v = v.clamp(self.limits.dpi.0, self.limits.dpi.1);
                    self.set_dpi_from_user(v).map_err(WriteError::Unconfirmed)?;
                    applied = Some(v);
                }
            }
            // 设备调用都成功后才更新快照：失败时 `snap` 必须还是上一份可信
            // 基准，否则下一次读改写会拿被污染的乐观值去算。
            if let Some(v) = applied {
                snap.dpi = vec![v];
                snap.stage_count = 1;
                snap.stage_active = 0;
                snap.dpi_current = Some(v);
                return Ok(WriteOutcome::Confirmed);
            }
            return Ok(WriteOutcome::Unchanged);
        };

        // 校验与执行分开：任何一条命令非法都要在写设备之前拒绝。
        for cmd in cmds {
            match *cmd {
                Cmd::Refresh => {}
                Cmd::Activate(stage) => {
                    if self.f_dpi.is_none() {
                        return Err(WriteError::Rejected("该设备不支持调整 DPI".into()));
                    }
                    // 未配置的档位没有可切换的 DPI；以前执行阶段会静默跳过，
                    // 用户点了档位却没有反应。现在在写设备前明确拒绝。
                    if stage as usize >= snap.dpi.len() {
                        return Err(WriteError::Rejected(format!("dpi stage {stage} 尚未配置")));
                    }
                }
                Cmd::Dpi(stage, _) => {
                    if self.f_dpi.is_none() {
                        return Err(WriteError::Rejected("该设备不支持调整 DPI".into()));
                    }
                    // `stage` comes from outside the driver; this is the
                    // protocol boundary, so reject an out-of-range index
                    // here instead of indexing past the sector.
                    if stage as usize >= layout.stages {
                        return Err(WriteError::Rejected(format!(
                            "dpi stage {stage} out of range (0..{})",
                            layout.stages
                        )));
                    }
                    // 扇区里可能有尾部为 0 的未配置档位；写它们会让快照和
                    // 扇区失去对应关系，也会让随后的 Activate 找不到 DPI。
                    if stage as usize >= snap.dpi.len() {
                        return Err(WriteError::Rejected(format!("dpi stage {stage} 尚未配置")));
                    }
                }
                Cmd::Polling(hz) => {
                    if !self.limits.polling_hz.contains(&hz) {
                        return Err(WriteError::Rejected(format!("该型号不支持 {hz} Hz")));
                    }
                    if interval_ms_from_hz(hz).is_none() {
                        return Err(WriteError::Rejected(format!(
                            "{hz} Hz 无法编码成扇区的毫秒间隔"
                        )));
                    }
                }
                // Everything else is hidden by the UI for this device.
                _ => return Err(WriteError::Rejected("该设备不支持这个设置".into())),
            }
        }

        let mut edits: Vec<SectorEdit> = Vec::new();
        let mut stages = self.stages.clone();
        // 快照先在副本上改，写入全部成功后再提交；中途 `Unconfirmed` 时
        // `snap` 保持上一份可信值。
        let mut dpi = snap.dpi.clone();
        let mut active = snap.stage_active;
        let mut live = snap.dpi_current;
        let mut polling = None;
        let mut post_commit_dpi = None;
        let mut sector_touched = false;
        // `Activate` 会立刻改传感器。后续扇区写入即使被明确拒绝，整批也
        // 已经不是“设备状态未变”，不能再按 `Rejected` 返回。
        let mut activated = false;

        for cmd in cmds {
            match *cmd {
                Cmd::Refresh => {}
                Cmd::Dpi(stage, v) => {
                    let v = v.clamp(self.limits.dpi.0, self.limits.dpi.1);
                    let idx = stage as usize;
                    edits.push(SectorEdit::Le16(layout.dpi_at + idx * 2, v));
                    if let Some(slot) = stages.get_mut(idx) {
                        *slot = v;
                    }
                    if let Some(slot) = dpi.get_mut(idx) {
                        *slot = v;
                    }
                    // Editing the stage in use should be felt immediately, not
                    // after the next power cycle. 提交会让固件重载默认档位，
                    // 所以这条实时值排在提交之后执行。
                    if idx == active as usize {
                        post_commit_dpi = Some(v);
                        live = Some(v);
                    }
                    sector_touched = true;
                }
                Cmd::Activate(i) => {
                    // 校验阶段已拒绝越界档位，这里不再 clamp。
                    let idx = i as usize;
                    let Some(v) = dpi.get(idx).copied() else {
                        continue;
                    };
                    // 切档只动传感器，默认档位攒着一起落盘（见 flush_default_stage）。
                    // 这是一条新的用户指令：上一次没恢复成功的旧 DPI 目标必须
                    // 先作废，否则下一轮轮询会把它改回去，等于吞掉这次选择。
                    self.set_dpi_from_user(v).map_err(WriteError::Unconfirmed)?;
                    self.pending_default = Some(idx as u8);
                    activated = true;
                    active = idx as u8;
                    live = Some(v);
                    // 后面的提交会以这个实时值为基准恢复；除非还有更晚的
                    // Dpi 改当前档位，否则不要在提交后再改一次。
                    post_commit_dpi = None;
                }
                Cmd::Polling(hz) => {
                    let Some(ms) = interval_ms_from_hz(hz) else {
                        // 校验阶段已经挡过；这里保持错误类型一致。
                        return Err(WriteError::Rejected(format!("{hz} Hz 无法编码成毫秒间隔")));
                    };
                    edits.push(SectorEdit::Byte(layout.report_rate_at, ms));
                    polling = Some(hz);
                    sector_touched = true;
                }
                // 校验阶段已经挡掉了其余命令。
                _ => {}
            }
        }

        if sector_touched {
            if let Err(e) = self.update_profile(layout, |data| {
                let mut changed = false;
                for edit in &edits {
                    match *edit {
                        SectorEdit::Byte(at, v) => {
                            if data[at] != v {
                                data[at] = v;
                                changed = true;
                            }
                        }
                        SectorEdit::Le16(at, v) => {
                            let b = v.to_le_bytes();
                            if data[at..at + 2] != b {
                                data[at..at + 2].copy_from_slice(&b);
                                changed = true;
                            }
                        }
                    }
                }
                changed
            }) {
                // 切档已经改变传感器；即使扇区写入被明确拒绝，也不能报告
                // “设备状态未变”。按未确认交给采集线程：先回读实际值，
                // `pending_default` 仍留给后台补存。
                return Err(if activated {
                    match e {
                        WriteError::Rejected(m) => {
                            WriteError::Unconfirmed(format!("档位已切换，但配置写入未完成：{m}"))
                        }
                        other => other,
                    }
                } else {
                    e
                });
            }
        }
        self.stages = stages;
        if let Some(hz) = polling {
            self.polling_hz = hz;
        }
        if let Some(v) = post_commit_dpi {
            self.set_dpi_from_user(v).map_err(WriteError::Unconfirmed)?;
        }
        // 设备侧到这里全部成功：现在才让快照反映新值。
        snap.dpi = dpi;
        snap.stage_active = active;
        snap.dpi_current = live;
        if let Some(hz) = polling {
            snap.polling_hz = hz;
        }
        Ok(WriteOutcome::Confirmed)
    }

    /// HID++ 的写路径自己会回读扇区并恢复实时 DPI，因此平时不会走到这里。
    /// 真正需要只读确认时（例如采集线程要求重新读取实际配置），必须走
    /// `read_snapshot`，不能调用 `snapshot()`：后者会补写待落档位。
    ///
    /// HID++ 没有「提交后待比对的目标块」：扇区写入在 `update_profile` 里
    /// 就已完成，延迟落盘的默认档位由 `settle_default_stage` 异步补写，并
    /// 通过 `Snapshot::save_error` 单独上报。所以这里只能返回
    /// [`ConfirmResult::ReadOnly`]——它是只读刷新，绝不能冒称已确认持久化。
    fn confirm(&mut self, snap: &mut Snapshot) -> Result<ConfirmResult, String> {
        *snap = read_snapshot(self, false).map_err(String::from)?;
        Ok(ConfirmResult::ReadOnly)
    }

    fn link_alive(&self) -> bool {
        self.io.alive()
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("只读诊断会话不能保存设备配置".into());
        }
        // 没有待写内容时不碰设备，也不做身份复核：退出路径不该为一个空
        // 收尾去读一次可能超时的设备名。
        if self.pending_default.is_none() && self.pending_restore.is_none() {
            return Ok(());
        }
        // 退出路径是身份保护的唯一缺口：有待写内容时强制复核一次，确认
        // 不了就拒绝写入，避免把旧布局写到接收器换配后的新设备上。
        self.check_identity(true);
        if self.identity_mismatch {
            return Err("接收器上的设备已更换，未保存设备配置".into());
        }
        if !self.identity_ok {
            return Err("无法确认接收器上仍是同一台设备，未保存设备配置；请重新插拔后重试".into());
        }
        // 退出前能补的先补：没恢复的 DPI 会挡住后续扇区提交，必须排在
        // 待落档位之前。
        self.settle_pending_restore();
        if self.pending_restore.is_some() {
            return Err("DPI 尚未恢复，默认档位未提交".into());
        }
        self.flush_default_stage_checked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 从注册表取 G304 的布局：布局是数据，测试也不能再引用一个 Rust 常量，
    /// 否则数据文件改错时测试照样通过。
    fn g304_spec() -> crate::driver::DriverSpec {
        crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项必须带驱动")
    }

    fn g304() -> &'static HidppLayout {
        let crate::driver::Layout::Hidpp(Some(layout)) = g304_spec().protocol.layout() else {
            panic!("G304 必须有已验证的 HID++ 布局");
        };
        layout
    }

    /// Control sector read from the G304: profile 1 at sector 1, then fill,
    /// then the CRC the device stored.
    fn shipped_sector() -> Vec<u8> {
        let mut sector = vec![0x00, 0x01, 0x01, 0x00, 0xFF, 0xFF, 0x00, 0x00];
        sector.resize(g304().sector_len - 2, 0xFF);
        sector.extend_from_slice(&[0x58, 0x7C]);
        sector
    }

    #[test]
    fn crc_matches_the_sector_the_device_ships_with() {
        // Reproducing the stored value proves the polynomial, the init value
        // and the byte order used by `write_sector`.
        let sector = shipped_sector();
        let crc = crc16(&sector[..sector.len() - 2]);
        assert_eq!(crc, 0x587C);
        assert_eq!(crc.to_be_bytes(), [0x58, 0x7C]);
    }

    /// 写回前先验原 CRC：坏数据不能被重算的校验和“洗白”后再覆盖设备。
    #[test]
    fn rejects_sectors_whose_stored_crc_does_not_match() {
        let good = shipped_sector();
        assert!(sector_crc_valid(&good));

        let mut flipped = good.clone();
        flipped[g304().dpi_at] ^= 0x01;
        assert!(!sector_crc_valid(&flipped));

        let crc_at = good.len() - 2;
        let mut swapped = good;
        swapped.swap(crc_at, crc_at + 1);
        assert!(!sector_crc_valid(&swapped));
    }

    #[test]
    fn dpi_round_trips_through_little_endian() {
        // Profile stores 1600 as 40 06; the sensor feature uses big endian.
        assert_eq!(1600u16.to_le_bytes(), [0x40, 0x06]);
        assert_eq!(1600u16.to_be_bytes(), [0x06, 0x40]);
    }

    #[test]
    fn clamp_keeps_hero_sensor_range() {
        assert_eq!(100u16.clamp(DPI_MIN, DPI_MAX), DPI_MIN);
        assert_eq!(20000u16.clamp(DPI_MIN, DPI_MAX), DPI_MAX);
        assert_eq!(3200u16.clamp(DPI_MIN, DPI_MAX), 3200);
    }

    /// 能力位必须同时受数据声明的能力和 feature discovery 约束，不能因为
    /// “是鼠标”就假设有 DPI/电量。没有 0x2201 时 `dpi=false`，UI 不会再放
    /// 一个写了也没效果的编辑框。
    #[test]
    fn caps_follow_feature_discovery() {
        let none = caps_for(Caps::default(), false, false, false);
        assert!(!none.dpi.write);
        assert!(!none.dpi_stages.write);
        assert!(!none.polling.write);
        assert!(!none.has_sensor_settings());
        assert!(!none.battery.read);

        let dpi_only = caps_for(Caps::MOUSE_DPI, true, true, false);
        assert!(dpi_only.dpi.write);
        assert!(!dpi_only.dpi_stages.write);
        assert!(!dpi_only.polling.write);
        assert!(dpi_only.battery.read);

        let full = caps_for(Caps::MOUSE_STAGES, true, true, true);
        assert_eq!(full, Caps::MOUSE_STAGES);
        assert!(full.battery.read);

        let no_battery = caps_for(Caps::MOUSE_STAGES, true, false, true);
        assert!(no_battery.dpi_stages.write);
        assert!(!no_battery.battery.read);

        let no_dpi = caps_for(Caps::MOUSE_STAGES, false, true, true);
        assert!(!no_dpi.dpi.write);
        assert!(!no_dpi.dpi_stages.write);
        assert!(no_dpi.polling.write);
    }

    /// 特性还在但板载布局失效时，不再承诺档位和回报率。
    #[test]
    fn profile_capabilities_require_a_verified_layout_and_sector() {
        for missing in 0..3 {
            let (io, _) = FakeIo::new(fake_sector(), 800);
            let mut dev = test_hidpp(io);
            dev.f_battery = Some(5);
            match missing {
                0 => dev.layout = None,
                1 => dev.f_onboard = None,
                _ => dev.profile_sector = None,
            }
            let caps = dev.current_caps();
            assert!(caps.dpi.write);
            assert!(caps.battery.read);
            assert_eq!(caps.dpi_stages, Access::NONE);
            assert_eq!(caps.polling, Access::NONE);
        }
    }

    /// 取消布局后，旧缓存不能继续伪装成当前型号的档位和回报率。
    #[test]
    fn layout_downgrade_reports_only_live_dpi() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.layout = None;
        let mut snap = dev.read_only_snapshot().unwrap();
        assert_eq!(snap.dpi, vec![800]);
        assert_eq!(snap.polling_hz, 0);
        assert_eq!(snap.caps.polling, Access::NONE);
        let before = state.lock().unwrap().sent.len();
        assert!(matches!(
            dev.apply(Cmd::Polling(500), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(state.lock().unwrap().sent.len(), before);
    }

    /// 损坏的读取不更新缓存，下一次正常读取仍能恢复。
    #[test]
    fn corrupt_profile_read_keeps_the_last_valid_configuration() {
        let mut sector = fake_sector();
        sector[g304().report_rate_at] = 4;
        stamp_crc(&mut sector);
        let (io, state) = FakeIo::new(sector.clone(), 800);
        let mut dev = test_hidpp(io);
        let before = dev.stages.clone();
        state.lock().unwrap().sector[g304().sector_len - 1] ^= 0xFF;
        assert!(matches!(
            dev.load_profile(g304()),
            Err(ReadFailure::Failed(_))
        ));
        assert_eq!(dev.stages, before);
        assert_eq!(dev.polling_hz, 1000);
        state.lock().unwrap().sector = sector;
        dev.load_profile(g304()).unwrap();
        assert_eq!(dev.polling_hz, 250);
        assert_eq!(state.lock().unwrap().sector_writes, 0);
    }

    /// 空条件不能把任何接收器配对型号确认成已验证布局。
    #[test]
    fn empty_layout_identity_never_matches_a_device() {
        let mut layout = *g304();
        for name in ["", "   "] {
            layout.name_contains = name;
            assert!(!layout.supports_name("G304"));
        }
    }

    /// 写帧判定：功能号高半字节 ≥ 6 是写。0–5 的读命令必须放过，边界 5/6
    /// 也要对上——差一位就会让只读断言永远通过。
    #[test]
    fn write_frames_are_told_apart_from_reads() {
        let frame = |func_swid: u8| [0x11u8, 0x01, 0x07, func_swid];
        for read in [0x00u8, 0x10, 0x50, 0x5A] {
            assert!(!is_write_frame(&frame(read)), "{read:#04X} 是读");
        }
        for write in [0x60u8, 0x70, 0x90, 0x6A] {
            assert!(is_write_frame(&frame(write)), "{write:#04X} 是写");
        }
        // 短帧不能 panic，也不能被当成写。
        assert!(!is_write_frame(&[0x11, 0x01, 0x07]));
        assert!(!is_write_frame(&[]));
    }

    /// 接收器是通用的：只有 G304 的扇区布局验证过，其他型号必须降级。
    /// 同时钉住布局内部自洽，避免偏移/长度改错后测试仍然通过。
    #[test]
    fn g304_layout_is_internally_consistent() {
        let l = g304();
        assert_eq!(l.name_contains, "g304");
        assert!(l.supports_name("G304 Lightspeed Wireless Gaming Mouse"));
        assert!(l.supports_name("g304 lightspeed"));
        assert!(!l.supports_name("G502 HERO"));
        assert!(!l.supports_name(""));
        // 名称匹配对两边都不区分大小写，避免布局作者写成大写后静默失效。
        let mut upper = *l;
        upper.name_contains = "G304";
        assert!(upper.supports_name("g304 lightspeed"));

        assert!(l.sector_len > 2);
        assert!(l.tail_read_at < l.sector_len);
        // 尾读起点不能落在整块边界上：否则块序列与补尾重复读同一段，
        // 扇区长度会错，而 release 下没有 debug_assert 兜底。
        assert!(!l.tail_read_at.is_multiple_of(l.read_chunk));
        assert!(l.report_rate_at < l.sector_len);
        assert!(l.default_index_at < l.sector_len);
        assert!(l.dpi_at + l.stages * 2 <= l.sector_len);
        assert!(l.tail_overlap < REPORT_LEN - 4);
        assert!(l.read_chunk > 0);
        assert!(l.write_chunk > 0);
        // 这台固件把应答的 swid 清零；匹配策略必须跟着型号走。
        assert!(l.zeroed_reply_swid);
        // 与真机扇区一致的边界：255 = 15×16 + 15。
        assert_eq!(l.sector_len, 255);
        assert_eq!(l.tail_read_at, 239);
        assert_eq!(l.stages, 5);
    }

    /// 报文头：`11 devIdx feature (func<<4 | swid)`，参数写在 `[4..20]`，
    /// 超长截断而不是越界。
    #[test]
    fn build_frame_encodes_header_and_truncates_params() {
        let f = build_frame(2, 0x21, 3, SW_ID, &[0xAA, 0xBB]);
        assert_eq!(&f[..4], &[0x11, 2, 0x21, (3 << 4) | SW_ID]);
        assert_eq!(&f[4..6], &[0xAA, 0xBB]);
        assert!(f[6..].iter().all(|&b| b == 0));

        let f = build_frame(1, 0x81, 7, SW_ID, &[0x7F; 20]);
        assert_eq!(f.len(), REPORT_LEN);
        assert!(f[4..].iter().all(|&b| b == 0x7F));
    }

    /// 255 = 15×16 + 15，末块短一点；1 字节的扇区也必须写出去——历史 bug
    /// 的循环条件会在 n % 16 == 1 时漏掉最后一个字节。
    #[test]
    fn block_ranges_never_drop_the_tail() {
        let lens = |n: usize| {
            block_ranges(n, g304().write_chunk)
                .map(|r| r.len())
                .collect::<Vec<_>>()
        };
        assert_eq!(lens(0), Vec::<usize>::new());
        assert_eq!(lens(1), vec![1]);
        assert_eq!(lens(16), vec![16]);
        assert_eq!(lens(17), vec![16, 1]);
        let mut full = vec![16; 15];
        full.push(15);
        assert_eq!(lens(255), full);
        assert_eq!(
            block_ranges(255, g304().write_chunk).map(|r| r.end).max(),
            Some(g304().sector_len)
        );
    }

    /// 扇区读取必须完整覆盖 255 字节：0..240 每 16 字节一次，再在 239 补
    /// 一次尾读（设备拒绝从 240 起读）。
    #[test]
    fn sector_reads_cover_the_whole_sector() {
        let head: Vec<usize> = (0..=g304().tail_read_at)
            .step_by(g304().read_chunk)
            .collect();
        let offsets: Vec<usize> = sector_read_offsets(g304()).collect();
        assert_eq!(offsets.len(), head.len() + 1);
        assert_eq!(&offsets[..head.len()], head.as_slice());
        assert_eq!(offsets[head.len()], g304().tail_read_at);
        // 前 15 次各 16 字节，尾读从 239 起 15 字节（239 与上一块重复）。
        assert_eq!(
            head.len() * g304().read_chunk + (REPORT_LEN - 4 - g304().tail_overlap),
            g304().sector_len
        );
    }

    /// 对齐的尾读只执行一次，避免重复拼接末块。
    #[test]
    fn aligned_sector_tail_is_read_once() {
        let mut layout = *g304();
        layout.sector_len = 256;
        layout.tail_read_at = 240;
        layout.tail_overlap = 0;
        assert_eq!(
            sector_read_offsets(&layout).collect::<Vec<_>>(),
            (0..256).step_by(16).collect::<Vec<_>>()
        );
    }

    /// profile 扇区的字段偏移：回报率、默认档位、五个小端 DPI 槽。
    #[test]
    fn parses_profile_fields_from_the_sector() {
        let mut sector = vec![0u8; g304().sector_len];
        sector[g304().report_rate_at] = 4;
        sector[g304().default_index_at] = 2;
        for (i, v) in [400u16, 800, 1600, 0, 0].into_iter().enumerate() {
            let at = g304().dpi_at + i * 2;
            sector[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
        let p = parse_profile(&sector, g304());
        assert_eq!(p.stages, vec![400, 800, 1600]);
        assert_eq!(p.default_index, 2);
        assert_eq!(p.polling_hz, 250);

        // 回报率为 0 时退化到 1 ms，UI 才不会除零。
        sector[g304().report_rate_at] = 0;
        assert_eq!(parse_profile(&sector, g304()).polling_hz, 1000);
    }

    /// 写完 CRC 之后，改过的扇区必须重新通过校验。
    #[test]
    fn stamping_the_crc_makes_a_modified_sector_valid() {
        let mut sector = shipped_sector();
        sector[g304().dpi_at] ^= 0x11;
        assert!(!sector_crc_valid(&sector));
        stamp_crc(&mut sector);
        assert!(sector_crc_valid(&sector));
    }

    /// 改回报率会整扇区提交并让固件重载当前档位；待落盘的档位必须一起
    /// 写进去，否则刚切到的 DPI 会被顶回旧档位。
    #[test]
    fn pending_stage_travels_with_any_sector_write() {
        let mut sector = shipped_sector();
        assert_eq!(sector[g304().default_index_at], 1);
        assert_eq!(
            carry_pending_stage(&mut sector, Some(2), g304().default_index_at),
            Some(2)
        );
        assert_eq!(sector[g304().default_index_at], 2);
        // 扇区里已经是这一档：不算改动，也不重复记账。
        assert_eq!(
            carry_pending_stage(&mut sector, Some(2), g304().default_index_at),
            None
        );
        assert_eq!(
            carry_pending_stage(&mut sector, None, g304().default_index_at),
            None
        );
    }

    // ---- 可靠写入的假设备 -------------------------------------------------

    use super::super::transport::{HidTransport, SendError};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct FakeDevice {
        dev_idx: u8,
        f_dpi: u8,
        f_onboard: u8,
        sector: Vec<u8>,
        dpi: u16,
        dpi_read_timeout: bool,
        dpi_set_fails: bool,
        fail_start_write: bool,
        reload_on_commit: bool,
        /// 模拟 G304 固件：应答里的 swid 固定为 0。
        zero_swid: bool,
        /// 模拟功能查询超时（不回帧）。
        feature_timeout: bool,
        /// 模拟接收器吞掉 commit：每一步都回 OK，但扇区一个字节都没改。
        swallow_commit: bool,
        /// 模拟 commit 已经生效、只是应答丢了。
        lose_commit_reply: bool,
        /// 模拟 setDpi 被吞：照样回应答，传感器值不变。
        swallow_dpi_set: bool,
        /// 模拟 startWrite 在发送阶段就失败（命令根本没交出去）。
        start_write_send: Option<SendError>,
        write_buf: Vec<u8>,
        sector_writes: usize,
        sent: Vec<Vec<u8>>,
        replies: VecDeque<Vec<u8>>,
    }

    #[derive(Clone)]
    struct FakeIo(Arc<Mutex<FakeDevice>>);

    impl FakeIo {
        fn new(sector: Vec<u8>, dpi: u16) -> (Self, Arc<Mutex<FakeDevice>>) {
            let state = Arc::new(Mutex::new(FakeDevice {
                dev_idx: 1,
                f_dpi: 3,
                f_onboard: 7,
                sector,
                dpi,
                dpi_read_timeout: false,
                dpi_set_fails: false,
                fail_start_write: false,
                reload_on_commit: true,
                zero_swid: false,
                feature_timeout: false,
                swallow_commit: false,
                lose_commit_reply: false,
                swallow_dpi_set: false,
                start_write_send: None,
                write_buf: Vec::new(),
                sector_writes: 0,
                sent: Vec::new(),
                replies: VecDeque::new(),
            }));
            (Self(state.clone()), state)
        }
    }

    impl HidTransport for FakeIo {
        fn send(&mut self, report: &[u8]) -> Result<(), SendError> {
            let mut dev = self.0.lock().unwrap();
            dev.sent.push(report.to_vec());
            let feature = report[2];
            let func = report[3] >> 4;
            let mut reply = vec![0u8; REPORT_LEN];
            reply[0] = 0x11;
            reply[1] = dev.dev_idx;
            reply[2] = feature;
            reply[3] = if dev.zero_swid {
                report[3] & 0xF0
            } else {
                report[3]
            };

            // 功能发现（root.getFeature）超时：用来验证“暂时失败不能当成
            // 功能不存在”。
            if feature == 0 && func == 0 && dev.feature_timeout {
                return Ok(());
            }

            if feature == dev.f_onboard {
                match func {
                    // 读扇区块
                    5 => {
                        let off = u16::from_be_bytes([report[6], report[7]]) as usize;
                        if off < dev.sector.len() {
                            let end = (off + g304().read_chunk).min(dev.sector.len());
                            reply[4..4 + (end - off)].copy_from_slice(&dev.sector[off..end]);
                        }
                        dev.replies.push_back(reply);
                    }
                    // startWrite
                    6 => {
                        if let Some(err) = dev.start_write_send.clone() {
                            return Err(err);
                        }
                        if !dev.fail_start_write {
                            dev.write_buf.clear();
                            dev.replies.push_back(reply);
                        }
                    }
                    // writeChunk
                    7 => {
                        dev.write_buf.extend_from_slice(&report[4..]);
                        dev.replies.push_back(reply);
                    }
                    // commit：固件按扇区里的默认档位重载传感器
                    8 => {
                        let n = dev.sector.len().min(dev.write_buf.len());
                        if !dev.swallow_commit {
                            let written = dev.write_buf[..n].to_vec();
                            dev.sector[..n].copy_from_slice(&written);
                        }
                        dev.sector_writes += 1;
                        if dev.reload_on_commit && !dev.swallow_commit {
                            let idx = dev.sector[g304().default_index_at] as usize;
                            let at = g304().dpi_at + idx * 2;
                            dev.dpi = u16::from_le_bytes([dev.sector[at], dev.sector[at + 1]]);
                        }
                        // 扇区已经改完、传感器也重载了，只是这一帧应答丢了。
                        if !dev.lose_commit_reply {
                            dev.replies.push_back(reply);
                        }
                    }
                    _ => dev.replies.push_back(reply),
                }
            } else if feature == dev.f_dpi {
                match func {
                    2 => {
                        if !dev.dpi_read_timeout {
                            let b = dev.dpi.to_be_bytes();
                            reply[5..7].copy_from_slice(&b);
                            dev.replies.push_back(reply);
                        }
                    }
                    3 => {
                        if !dev.dpi_set_fails {
                            // 参数布局是 [axis, hi, lo, hi, lo]。
                            if !dev.swallow_dpi_set {
                                dev.dpi = u16::from_be_bytes([report[5], report[6]]);
                            }
                            dev.replies.push_back(reply);
                        }
                    }
                    _ => dev.replies.push_back(reply),
                }
            } else {
                dev.replies.push_back(reply);
            }
            Ok(())
        }

        fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            Ok(self.0.lock().unwrap().replies.pop_front())
        }

        fn alive(&self) -> bool {
            true
        }
    }

    fn fake_sector() -> Vec<u8> {
        let mut sector = vec![0u8; g304().sector_len];
        sector[g304().report_rate_at] = 1;
        sector[g304().default_index_at] = 0;
        for (i, dpi) in [400u16, 800, 1600, 3200, 6400].into_iter().enumerate() {
            let at = g304().dpi_at + i * 2;
            sector[at..at + 2].copy_from_slice(&dpi.to_le_bytes());
        }
        for b in &mut sector[g304().dpi_at + 10..g304().sector_len - 2] {
            *b = 0xFF;
        }
        stamp_crc(&mut sector);
        sector
    }

    fn test_hidpp(io: FakeIo) -> Hidpp {
        hidpp_with(Box::new(io))
    }

    fn hidpp_with(io: Box<dyn HidTransport>) -> Hidpp {
        Hidpp {
            io,
            dev_idx: 1,
            name: "G304".into(),
            f_name: None,
            // 默认会话不启用实例编号：绝大多数用例覆盖的是按名字复核的
            // 后退路径；要测编号的用例自己填这两个字段。
            f_fw: None,
            unit_id: None,
            f_battery: None,
            f_dpi: Some(3),
            f_onboard: Some(7),
            runtime: None,
            runtime_dpi: None,
            f_report_rate: None,
            runtime_rates: Vec::new(),
            profile_sector: Some(1),
            layout: Some(g304()),
            limits: g304_spec().limits,
            caps: g304_spec().caps,
            stages: vec![400, 800, 1600, 3200, 6400],
            default_index: 0,
            pending_default: None,
            pending_restore: None,
            polling_hz: 1000,
            match_swid: false,
            save_failures: 0,
            save_retry_at: None,
            save_error: None,
            identity_due: Instant::now() + IDENTITY_EVERY,
            identity_ok: true,
            identity_mismatch: false,
            read_only: false,
            writable: true,
            sw_id: SW_ID,
            clock: Arc::new(crate::driver::clock::SystemClock),
        }
    }

    /// 注入时钟的构造器：回放测试用同一根虚拟时间轴。
    fn hidpp_with_clock(io: Box<dyn HidTransport>, clock: Arc<dyn Clock>) -> Hidpp {
        let mut dev = hidpp_with(io);
        dev.clock = clock;
        dev
    }

    /// 按队列逐帧回放的传输：用来精确模拟“这一帧是短帧”这类时序异常，
    /// FakeIo 那种自动应答做不到。
    struct ScriptIo {
        frames: VecDeque<Option<Vec<u8>>>,
        sends: Arc<Mutex<usize>>,
    }

    impl ScriptIo {
        fn script(frames: Vec<Option<Vec<u8>>>) -> (Box<dyn HidTransport>, Arc<Mutex<usize>>) {
            let sends = Arc::new(Mutex::new(0));
            (
                Box::new(Self {
                    frames: frames.into(),
                    sends: sends.clone(),
                }),
                sends,
            )
        }
    }

    impl HidTransport for ScriptIo {
        fn send(&mut self, _report: &[u8]) -> Result<(), SendError> {
            *self.sends.lock().unwrap() += 1;
            Ok(())
        }

        fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            // 队列里是 None 就当作没回帧（超时）。
            Ok(self.frames.pop_front().flatten())
        }

        fn alive(&self) -> bool {
            true
        }
    }

    const F_NAME: u8 = 0x0A;
    /// 假设备上 `0x0003` 解析出来的 feature 索引。
    const F_FW: u8 = 0x02;

    /// 组装一帧设备名应答；`payload` 从第 4 字节开始铺。
    fn name_frame(func: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![0u8; REPORT_LEN];
        f[0] = 0x11;
        f[1] = 1;
        f[2] = F_NAME;
        f[3] = func << 4;
        f[4..4 + payload.len()].copy_from_slice(payload);
        f
    }

    /// 只有 4 字节头部的短帧：连长度字节都没有。
    fn stub_frame() -> Vec<u8> {
        vec![0x11, 1, F_NAME, 0]
    }

    /// 完整错误帧：`[3]` 回显出错的 feature，`[4]` 是 function/SWID，
    /// `[5]` 是错误码（与 docs/logitech-g304.md 的真机记录一致）。
    fn error_frame(feature: u8, func: u8, swid: u8, code: u8) -> Vec<u8> {
        let mut f = vec![0u8; REPORT_LEN];
        f[0] = 0x11;
        f[1] = 1;
        f[2] = 0xFF;
        f[3] = feature;
        f[4] = (func << 4) | swid;
        f[5] = code;
        f
    }

    /// `0x0003` function 0 的应答：`[实体数, Unit UUID(4), 协议支持(2)]`。
    fn fw_frame(uuid: [u8; 4]) -> Vec<u8> {
        let mut f = vec![0u8; REPORT_LEN];
        f[0] = 0x11;
        f[1] = 1;
        f[2] = F_FW;
        f[3] = 0;
        f[4] = 2;
        f[5..9].copy_from_slice(&uuid);
        f[11] = 0x03;
        f
    }

    /// 空槽（错误帧或静默）继续扫描，后面的配对设备仍能被找到。
    #[test]
    fn find_device_skips_empty_slots_and_keeps_scanning() {
        let mut slot_error = error_frame(0x00, 0, 0, 0x03);
        slot_error[1] = 1;
        let mut normal = vec![0u8; REPORT_LEN];
        normal[0] = 0x11;
        normal[1] = 3;
        normal[2] = 0x00;
        let (io, _) = ScriptIo::script(vec![Some(slot_error), None, Some(normal)]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.find_device().unwrap(), Some(3));
    }

    /// 全部索引都无应答：返回 Ok(None)，由 open 统一报“鼠标可能休眠”。
    #[test]
    fn find_device_reports_no_response_for_silent_slots() {
        let (io, _) = ScriptIo::script(vec![None, None, None, None, None, None]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.find_device().unwrap(), None);
    }

    /// 发送/读取故障不能被吞成“没有设备应答”。
    struct FailingIo {
        send_error: Option<SendError>,
        recv_error: bool,
    }

    impl HidTransport for FailingIo {
        fn send(&mut self, _report: &[u8]) -> Result<(), SendError> {
            match &self.send_error {
                Some(e) => Err(e.clone()),
                None => Ok(()),
            }
        }

        fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            if self.recv_error {
                Err("读取应答失败（错误码 1）".into())
            } else {
                Ok(None)
            }
        }

        fn alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn find_device_keeps_explicit_transport_errors() {
        let mut dev = hidpp_with(Box::new(FailingIo {
            send_error: Some(SendError::Failed("发送失败（错误码 1）".into())),
            recv_error: false,
        }));
        assert!(matches!(dev.find_device(), Err(ReadFailure::Failed(_))));

        let mut dev = hidpp_with(Box::new(FailingIo {
            send_error: None,
            recv_error: true,
        }));
        assert!(matches!(dev.find_device(), Err(ReadFailure::Failed(_))));

        // 发送超时表示结果未知，仍按无应答处理。
        let mut dev = hidpp_with(Box::new(FailingIo {
            send_error: Some(SendError::Timeout("发送未完成".into())),
            recv_error: false,
        }));
        assert!(matches!(dev.find_device(), Err(ReadFailure::NoResponse(_))));
    }

    /// 头帧缺失长度字节时不能提前结束查询：短帧继续等待，同一请求后面
    /// 的完整应答必须被用上，且不需要重发请求。
    #[test]
    fn short_name_head_keeps_waiting_for_the_full_frame() {
        let (io, sends) = ScriptIo::script(vec![
            Some(stub_frame()),
            Some(name_frame(0, &[4])),
            Some(name_frame(1, b"G30")),
            Some(name_frame(1, b"4\0\0")),
        ]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.read_name(F_NAME).unwrap(), "G304");
        assert_eq!(
            *sends.lock().unwrap(),
            3,
            "短帧只是插进来的残片，不该触发重发"
        );
    }

    /// 短帧也要进诊断轨迹并标注 `short`；最终接受的应答标 `accepted`。
    #[test]
    fn trace_records_short_and_accepted_replies() {
        crate::driver::trace::begin();
        let (io, _sends) = ScriptIo::script(vec![
            Some(stub_frame()),
            Some(name_frame(0, &[4])),
            Some(name_frame(1, b"G30")),
            Some(name_frame(1, b"4\0\0")),
        ]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.read_name(F_NAME).unwrap(), "G304");

        let (frames, dropped) = crate::driver::trace::take();
        assert_eq!(dropped, 0);
        let ins: Vec<_> = frames.iter().filter(|f| f.dir == "in").collect();
        assert_eq!(ins[0].outcome, Some("short"), "短帧必须保留并标注");
        assert!(
            ins.iter().any(|f| f.outcome == Some("accepted")),
            "最终接受的应答必须标 accepted"
        );
    }

    /// 短帧持续出现必须报错。返回空名会让布局验证静默失败，整个会话退化成
    /// “只能改当前 DPI”，用户看不到任何提示。
    #[test]
    fn persistent_short_name_head_is_an_error() {
        let (io, _) = ScriptIo::script(vec![Some(stub_frame()), Some(stub_frame())]);
        let mut dev = hidpp_with(io);
        let err = dev.read_name(F_NAME).unwrap_err();
        assert!(err.message().contains("过短"), "{err:?}");
    }

    /// 截断的错误帧只是半条应答：不能把缺失的错误码当成 0 而提前结束
    /// 查询；完整错误帧随后到达时仍要按真实错误码上报。
    #[test]
    fn truncated_error_frame_is_skipped_until_a_complete_one_arrives() {
        crate::driver::trace::begin();
        let (io, _) = ScriptIo::script(vec![
            // 3 字节：连功能索引都没到。
            Some(vec![0x11, 1, 0xFF]),
            // 5 字节：有功能索引，但错误码还没到。
            Some(vec![0x11, 1, 0xFF, 0x0B, F_NAME]),
            Some(error_frame(F_NAME, 0, 0x0B, 0x03)),
        ]);
        let mut dev = hidpp_with(io);
        let err = dev.call_within(F_NAME, 0, &[], 100).unwrap_err();
        assert!(err.contains("错误 0x03"), "{err}");

        let (frames, _) = crate::driver::trace::take();
        let ins: Vec<_> = frames.iter().filter(|f| f.dir == "in").collect();
        assert_eq!(ins[0].outcome, Some("short"), "截断错误帧不能标 error");
        assert_eq!(ins[1].outcome, Some("short"), "截断错误帧不能标 error");
        assert_eq!(ins[2].outcome, Some("error"), "完整错误帧才标 error");
    }

    /// 另一请求的迟到错误帧不能提前结束当前查询；当前请求的有效应答随后
    /// 到达时必须被接受。
    #[test]
    fn late_error_for_another_request_is_ignored() {
        crate::driver::trace::begin();
        let (io, _) = ScriptIo::script(vec![
            // feature 不同。
            Some(error_frame(0x09, 0, 0x0B, 0x05)),
            // feature 相同、function 不同。
            Some(error_frame(F_NAME, 1, 0x0B, 0x06)),
            Some(name_frame(0, &[4])),
        ]);
        let mut dev = hidpp_with(io);
        let r = dev
            .call_within(F_NAME, 0, &[], 100)
            .expect("查询不能失败")
            .expect("必须等到当前请求的应答");
        assert_eq!(r[2], F_NAME, "接受的是当前请求的应答");

        let (frames, _) = crate::driver::trace::take();
        let outcomes: Vec<_> = frames
            .iter()
            .filter(|f| f.dir == "in")
            .map(|f| f.outcome)
            .collect();
        assert_eq!(outcomes, [Some("stale"), Some("stale"), Some("accepted")]);
    }

    /// 严格校验 swid 的型号上，同 feature/function 但 swid 不同的错误帧
    /// 同样不属于当前请求。
    #[test]
    fn error_echo_must_match_swid_when_the_model_checks_it() {
        // 严格型号的普通应答也要回显 swid；这里构造首条请求（swid 0x0B）的应答。
        let mut valid = name_frame(0, &[4]);
        valid[3] = 0x0B;
        let (io, _) = ScriptIo::script(vec![Some(error_frame(F_NAME, 0, 0x01, 0x05)), Some(valid)]);
        let mut dev = hidpp_with(io);
        dev.match_swid = true;
        let r = dev
            .call_within(F_NAME, 0, &[], 100)
            .expect("查询不能失败")
            .expect("swid 不匹配的错误帧必须被丢弃");
        assert_eq!(r[2], F_NAME);
    }

    /// 跨请求迟到：上一个请求的**普通**应答（同 feature、同 function、不同
    /// swid）不能被下一个请求当成自己的结果。swid 正是为这件事轮转的，
    /// 只有 G304 那种把 swid 清零的固件才要靠别的证据分辨。
    #[test]
    fn late_reply_from_the_previous_request_is_not_reused() {
        crate::driver::trace::begin();
        let mut stale = name_frame(0, &[37]);
        stale[3] = 0x0A; // 上一轮请求的编号
        let mut current = name_frame(0, &[4]);
        current[3] = 0x0B; // 本次请求的编号
        let (io, _) = ScriptIo::script(vec![Some(stale), Some(current)]);
        let mut dev = hidpp_with(io);
        dev.match_swid = true;

        let r = dev
            .call_within(F_NAME, 0, &[], 100)
            .expect("查询不能失败")
            .expect("必须等到本次请求的应答");
        assert_eq!(r[4], 4, "接受的是本次请求的长度字节");

        let (frames, _) = crate::driver::trace::take();
        let outcomes: Vec<_> = frames
            .iter()
            .filter(|f| f.dir == "in")
            .map(|f| f.outcome)
            .collect();
        assert_eq!(outcomes, [Some("late"), Some("accepted")]);
    }

    /// 只有截断错误帧时应按无应答处理，而不是报“错误 0x00”。
    #[test]
    fn truncated_error_frame_alone_is_not_an_error_reply() {
        let (io, _) = ScriptIo::script(vec![Some(vec![0x11, 1, 0xFF])]);
        let mut dev = hidpp_with(io);
        assert!(
            dev.call_within(F_NAME, 0, &[], 50).unwrap().is_none(),
            "缺错误码的帧必须继续等待，不能当作设备拒绝"
        );
    }

    /// 写序列里错误帧代表“设备明确拒绝”；截断帧没有错误码，只能算未确认，
    /// 否则界面会误报一次根本没发生的写入拒绝。
    #[test]
    fn truncated_error_frame_does_not_reject_a_write() {
        let (io, _) = ScriptIo::script(vec![Some(vec![0x11, 1, 0xFF])]);
        let mut dev = hidpp_with(io);
        let err = dev
            .begin_sector_write(7, &[0, 1, 0, 0, 0, 255])
            .unwrap_err();
        assert!(matches!(err, WriteError::Unconfirmed(_)), "{err:?}");
    }

    /// 完整错误帧仍然要按“已拒绝”结算，别为了过滤截断帧把真实拒绝吞掉。
    #[test]
    fn complete_error_frame_still_rejects_a_write() {
        let (io, _) = ScriptIo::script(vec![Some(error_frame(7, 6, 0x0B, 0x02))]);
        let mut dev = hidpp_with(io);
        let err = dev
            .begin_sector_write(7, &[0, 1, 0, 0, 0, 255])
            .unwrap_err();
        match err {
            WriteError::Rejected(m) => assert!(m.contains("错误 0x02"), "{m}"),
            other => panic!("完整错误帧必须按已拒绝处理：{other:?}"),
        }
    }

    /// 分片短帧也不能当成“名字到此结束”：短帧跳过，紧跟的完整分片照常
    /// 使用；整段只有短帧时报“应答过短”，不能返回截断的 "G30"。
    #[test]
    fn short_name_chunk_waits_for_the_full_one() {
        let short_chunk = || vec![0x11, 1, F_NAME, 0x10];

        // 短分片之后紧跟完整分片：名字完整。
        let (io, _) = ScriptIo::script(vec![
            Some(name_frame(0, &[4])),
            Some(short_chunk()),
            Some(name_frame(1, b"G30")),
            Some(name_frame(1, b"4\0\0")),
        ]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.read_name(F_NAME).unwrap(), "G304");

        // 只有短分片：报协议异常，而不是返回 "G30"
        let (io, _) = ScriptIo::script(vec![
            Some(name_frame(0, &[4])),
            Some(short_chunk()),
            Some(short_chunk()),
        ]);
        let mut dev = hidpp_with(io);
        let err = dev.read_name(F_NAME).unwrap_err();
        assert!(err.message().contains("过短"), "{err:?}");
    }

    /// 评审现场：DPI 查询先收到 4 字节短帧（头部完全匹配），随后才是完整
    /// 应答。短帧不能提前结束查询，否则这次同步会白白报“过短/失败”。
    #[test]
    fn short_dpi_reply_does_not_short_circuit_the_query() {
        let mut short = vec![0u8; 4];
        short[0] = 0x11;
        short[1] = 1;
        short[2] = 3;
        short[3] = 0x20;
        let mut full = vec![0u8; REPORT_LEN];
        full[0] = 0x11;
        full[1] = 1;
        full[2] = 3;
        full[3] = 0x20;
        full[5..7].copy_from_slice(&1600u16.to_be_bytes());

        let (io, sends) = ScriptIo::script(vec![Some(short), Some(full)]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.read_dpi(3).unwrap(), 1600);
        assert_eq!(*sends.lock().unwrap(), 1, "短帧不该触发重发");
    }

    /// 长度 0 是设备明确答复“没有名字”（等同于没有该功能），是有效结果，
    /// 不能因为“名字为空会导致降级”就把它变成错误。
    #[test]
    fn empty_name_is_a_valid_answer() {
        let (io, _) = ScriptIo::script(vec![Some(name_frame(0, &[0]))]);
        let mut dev = hidpp_with(io);
        assert_eq!(dev.read_name(F_NAME).unwrap(), "");
    }

    /// 读不到实时 DPI 时不能提交扇区：否则运行态未知，提交后 DPI 可能被
    /// 顶回旧档位，调用方却收到成功。
    #[test]
    fn live_dpi_read_failure_aborts_the_sector_write() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().dpi_read_timeout = true;
        let mut dev = test_hidpp(io);
        let err = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert!(matches!(&err, WriteError::Rejected(_)), "{err:?}");
        assert!(err.message().contains("读取 DPI"), "{err:?}");
        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 0, "读不到实时 DPI 时不能提交扇区");
        assert!(
            !s.sent.iter().any(|f| f[2] == 7 && f[3] >> 4 >= 6),
            "不应发送扇区写命令"
        );
    }

    /// 写成功但 DPI 恢复失败必须回报部分失败，并在下一次轮询补偿。
    #[test]
    fn dpi_restore_failure_is_partial_success_and_gets_compensated() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().dpi_set_fails = true;
        let mut dev = test_hidpp(io);

        let err = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert!(err.message().contains("配置已写入"), "{err:?}");
        assert_eq!(dev.pending_restore, Some(800));

        {
            let mut s = state.lock().unwrap();
            assert_eq!(s.sector_writes, 1);
            assert_eq!(s.sector[g304().report_rate_at], 4);
            assert_eq!(s.dpi, 400, "提交应按默认档位重载传感器");
            s.dpi_set_fails = false;
        }

        dev.settle_pending_restore();
        assert_eq!(dev.pending_restore, None);
        assert_eq!(state.lock().unwrap().dpi, 800);
    }

    /// 提交已经生效、应答却丢在半路：错误照报，但传感器必须放回提交前的
    /// 值。以前这里的 `?` 直接返回，DPI 停在扇区默认档位上，连补偿目标都
    /// 没留下，后面的轮询再也恢复不了。
    #[test]
    fn a_lost_commit_reply_still_restores_the_live_dpi() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().lose_commit_reply = true;
        let mut dev = test_hidpp(io);

        let err = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert!(matches!(&err, WriteError::Unconfirmed(_)), "{err:?}");
        assert!(err.message().contains("提交配置扇区失败"), "{err:?}");

        assert_eq!(dev.pending_restore, None, "当场恢复成功就不该留尾巴");
        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 1, "提交确实送到了设备");
        assert_eq!(s.sector[g304().report_rate_at], 4, "扇区已经落盘");
        assert_eq!(s.dpi, 800, "传感器要回到提交前的值，而不是扇区默认档位");
    }

    /// 同上，但当场恢复也失败：错误要说清楚恢复失败，目标值留下来等轮询。
    #[test]
    fn a_lost_commit_reply_keeps_the_restore_target() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        {
            let mut s = state.lock().unwrap();
            s.lose_commit_reply = true;
            s.dpi_set_fails = true;
        }
        let mut dev = test_hidpp(io);

        let err = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert!(err.message().contains("恢复实时 DPI 失败"), "{err:?}");
        assert_eq!(dev.pending_restore, Some(800));

        state.lock().unwrap().dpi_set_fails = false;
        dev.settle_pending_restore();
        assert_eq!(dev.pending_restore, None);
        assert_eq!(state.lock().unwrap().dpi, 800);
    }

    /// 接收器吞掉 DPI 写、却照样回应答：只有回读能识破，写成功必须由
    /// 传感器值证明。
    #[test]
    fn an_acknowledged_but_swallowed_dpi_write_is_not_confirmed() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().swallow_dpi_set = true;
        let mut dev = test_hidpp(io);

        let err = dev.set_current_dpi(1600).unwrap_err();
        assert!(err.contains("1600"), "{err}");
        assert_eq!(state.lock().unwrap().dpi, 800);
    }

    /// 切档同样不能被假应答骗过去：未确认时快照保持上一份可信值。
    #[test]
    fn activating_a_stage_needs_the_sensor_to_agree() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().swallow_dpi_set = true;
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 1,
            ..Snapshot::default()
        };

        let err = dev.apply(Cmd::Activate(2), &mut snap).unwrap_err();
        match err {
            WriteError::Unconfirmed(m) => assert!(m.contains("1600"), "{m}"),
            other => panic!("吞掉的 DPI 写必须报未确认，实际 {other:?}"),
        }
        assert_eq!(snap.stage_active, 1, "未确认时快照不能改");
        assert_eq!(dev.pending_default, None, "没写成功就不该记待落盘档位");
    }

    /// 新切档已经写进去、只是回读超时（结果未知）时，不能留着上一条旧补偿
    /// 目标：下一轮轮询会拿它把设备改回去，把刚生效的指令吞掉。
    #[test]
    fn an_unconfirmed_new_stage_does_not_reinstate_the_old_restore() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        // 先制造一个旧的补偿目标（提交后恢复失败会留下它）。
        state.lock().unwrap().dpi_set_fails = true;
        let mut dev = test_hidpp(io);
        let _ = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert_eq!(dev.pending_restore, Some(800));

        // 用户改切到 1600：设备收到并生效，但这次回读超时。
        {
            let mut s = state.lock().unwrap();
            s.dpi_set_fails = false;
            s.dpi_read_timeout = true;
        }
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 0,
            ..Snapshot::default()
        };
        match dev.apply(Cmd::Activate(2), &mut snap).unwrap_err() {
            WriteError::Unconfirmed(m) => assert!(m.contains("超时"), "{m}"),
            other => panic!("回读超时必须是未确认，实际 {other:?}"),
        }
        assert_eq!(dev.pending_restore, None, "旧目标不能跨过新指令");

        // 之后只读确认成功，轮询也不能再把传感器拽回 800。
        state.lock().unwrap().dpi_read_timeout = false;
        dev.settle_pending_restore();
        assert_eq!(state.lock().unwrap().dpi, 1600);
    }

    /// 用户切档必须覆盖上一次没恢复成功的 DPI 目标，否则下一轮轮询会把
    /// 刚切到的档位改回去。
    #[test]
    fn activating_a_stage_supersedes_a_pending_restore() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().dpi_set_fails = true;
        let mut dev = test_hidpp(io);

        let _ = dev
            .update_profile(g304(), |data| {
                data[g304().report_rate_at] = 4;
                true
            })
            .unwrap_err();
        assert_eq!(dev.pending_restore, Some(800));

        state.lock().unwrap().dpi_set_fails = false;
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            ..Snapshot::default()
        };
        dev.apply(Cmd::Activate(2), &mut snap).unwrap();

        assert_eq!(dev.pending_restore, None);
        assert_eq!(state.lock().unwrap().dpi, 1600);
        // 下一轮补偿不能再动传感器。
        dev.settle_pending_restore();
        assert_eq!(state.lock().unwrap().dpi, 1600);
    }

    /// 退出落盘要把待保存的档位写进扇区，同时保持传感器当前的 DPI。
    #[test]
    fn flush_commits_the_pending_stage_and_keeps_live_dpi() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(2);
        dev.flush().unwrap();

        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 1);
        assert_eq!(s.sector[g304().default_index_at], 2);
        assert_eq!(s.dpi, 800);
    }

    /// 发送阶段的失败必须按类型分类，而不是靠错误文案里有没有“超时”：
    /// 超时说明命令可能没送到设备（按未确认），其他发送失败说明设备状态
    /// 未变（按已拒绝）。错误文案仍原样透传给界面。
    #[test]
    fn start_write_send_error_is_classified_by_type_not_text() {
        for (injected, unconfirmed) in [
            (SendError::Timeout("发送命令超时".to_string()), true),
            (SendError::Failed("发送命令失败".to_string()), false),
        ] {
            let expected = injected.message().to_string();
            let (io, state) = FakeIo::new(fake_sector(), 800);
            state.lock().unwrap().start_write_send = Some(injected);
            let mut dev = test_hidpp(io);
            let mut snap = Snapshot {
                dpi: vec![400, 800, 1600, 3200, 6400],
                stage_count: 5,
                stage_active: 0,
                ..Snapshot::default()
            };

            let err = dev
                .apply_batch(&[Cmd::Polling(250)], &mut snap)
                .unwrap_err();
            match err {
                WriteError::Unconfirmed(m) if unconfirmed => assert_eq!(m, expected),
                WriteError::Rejected(m) if !unconfirmed => assert_eq!(m, expected),
                other => panic!("发送阶段错误分类不对：{other:?}"),
            }
            assert_eq!(
                state.lock().unwrap().sector_writes,
                0,
                "startWrite 没送达时不能有数据块落盘"
            );
        }
    }

    /// 落盘失败必须从 flush 返回错误，供退出路径记录，而不是静默成功。
    #[test]
    fn flush_reports_a_deferred_write_failure() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().fail_start_write = true;
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(2);
        let err = dev.flush().unwrap_err();
        assert!(err.contains("开始写扇区失败"), "{err}");
        assert_eq!(state.lock().unwrap().sector_writes, 0);
        // 失败后待保存状态不能丢，退出时还有机会补存。
        assert_eq!(dev.pending_default, Some(2));
    }

    /// G304 固件把应答 swid 清零：型号声明允许后读 DPI 必须成功；严格
    /// 模式（未知型号）仍拒绝，避免接收器上别的软件的应答被当成自己的。
    #[test]
    fn zeroed_swid_replies_follow_the_model_policy() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().zero_swid = true;
        let mut dev = test_hidpp(io);
        assert_eq!(dev.read_dpi(3).unwrap(), 800);

        dev.match_swid = true;
        state.lock().unwrap().replies.clear();
        assert!(dev.call_within(3, 2, &[0], 80).unwrap().is_none());
    }

    /// 功能查询超时是暂时失败，不能和“设备明确回索引 0”混为一谈。
    #[test]
    fn feature_probe_separates_timeout_from_absent() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        state.lock().unwrap().feature_timeout = true;
        assert!(dev.feature(F_ADJUSTABLE_DPI).is_err());

        state.lock().unwrap().feature_timeout = false;
        assert_eq!(dev.feature(F_ADJUSTABLE_DPI).unwrap(), None);
    }

    /// 一轮输入里的多个字段只读/写/提交一次扇区。
    #[test]
    fn batch_edits_commit_the_sector_once() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 0,
            ..Snapshot::default()
        };
        dev.apply_batch(
            &[Cmd::Dpi(1, 900), Cmd::Dpi(2, 1700), Cmd::Polling(250)],
            &mut snap,
        )
        .unwrap();

        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 1, "整轮只提交一次");
        assert_eq!(
            u16::from_le_bytes([s.sector[g304().dpi_at + 2], s.sector[g304().dpi_at + 3]]),
            900
        );
        assert_eq!(
            u16::from_le_bytes([s.sector[g304().dpi_at + 4], s.sector[g304().dpi_at + 5]]),
            1700
        );
        assert_eq!(s.sector[g304().report_rate_at], 4, "扇区仍存毫秒间隔");
        assert_eq!(dev.polling_hz, 250);
        assert_eq!(snap.polling_hz, 250);
    }

    /// 已验证接收器配对的未知鼠标：只开放运行态 DPI 调整，板载档位与
    /// 回报率保持只读。这是执行方案“未验证默认只读”的产品例外：让没有
    /// 真机验证过的鼠标也能临时调灵敏度，出问题时靠用户反馈。
    #[test]
    fn unknown_paired_mouse_can_only_change_runtime_dpi() {
        let (io, _state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.layout = None;
        dev.profile_sector = None;
        dev.limits.dpi = (GENERIC_DPI_MIN, GENERIC_DPI_MAX);
        let mut snap = Snapshot {
            dpi: vec![800],
            stage_count: 1,
            stage_active: 0,
            dpi_current: Some(800),
            ..Snapshot::default()
        };

        dev.apply(Cmd::Dpi(0, 1200), &mut snap).unwrap();
        assert_eq!(snap.dpi, vec![1200]);
        assert_eq!(snap.dpi_current, Some(1200));

        assert!(matches!(
            dev.apply(Cmd::Polling(500), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            dev.apply(Cmd::Activate(0), &mut snap),
            Err(WriteError::Rejected(_))
        ));
    }

    /// 写入成功后快照的运行态 DPI 必须跟上：切档和改当前档都会改变传感器值，
    /// 不能让 `dpi_current` 停留在写之前，否则界面又显示回旧值。
    #[test]
    fn applying_dpi_updates_the_live_reading() {
        let (io, _state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 1,
            dpi_current: Some(800),
            ..Snapshot::default()
        };

        dev.apply(Cmd::Activate(2), &mut snap).unwrap();
        assert_eq!(snap.stage_active, 2);
        assert_eq!(snap.dpi_current, Some(1600));

        dev.apply(Cmd::Dpi(2, 1700), &mut snap).unwrap();
        assert_eq!(snap.dpi_current, Some(1700), "改当前档后运行态值要跟上");

        // 改非当前档不影响传感器当前值。
        dev.apply(Cmd::Dpi(0, 500), &mut snap).unwrap();
        assert_eq!(snap.dpi_current, Some(1700));
    }

    /// 数据把字段声明为只读后，写入口必须在发第一帧之前拒绝整批命令：
    /// 界面会隐藏控件，但过期页面或程序调用不受界面约束。
    #[test]
    fn read_only_layout_fields_reject_writes_before_the_device() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut caps = Caps::MOUSE_STAGES;
        caps.polling = Access::READ_ONLY;
        caps.dpi = Access::READ_ONLY;
        dev.caps = caps;
        let mut snap = Snapshot {
            caps: Caps::MOUSE_STAGES,
            polling_hz: 1000,
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 0,
            dpi_current: Some(400),
            ..Snapshot::default()
        };

        let err = dev.apply(Cmd::Polling(500), &mut snap).unwrap_err();
        assert!(matches!(err, WriteError::Rejected(_)), "{err:?}");
        let err = dev.apply(Cmd::Dpi(0, 1200), &mut snap).unwrap_err();
        assert!(matches!(err, WriteError::Rejected(_)), "{err:?}");

        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 0, "拒绝必须发生在写扇区之前");
        assert!(
            !s.sent.iter().any(|f| f[2] == 7 && f[3] >> 4 >= 6),
            "不应发送扇区写命令"
        );
        assert_eq!(snap.polling_hz, 1000, "拒绝不能污染快照");
        assert_eq!(snap.dpi[0], 400);
    }

    /// 回放电量查询：乱序的陈旧帧和短帧都必须被跳过，只接受 feature 与
    /// 功能匹配的应答；整个会话没有写入功能。
    #[test]
    fn replay_battery_skips_stale_and_short_frames() {
        let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
            "hidpp/g304/receiver/battery_read.json",
        );
        let expected = transport.expected_requests();
        let mut dev = hidpp_with(Box::new(transport));
        dev.f_battery = Some(5);
        assert_eq!(dev.read_only_battery().expect("回放电量"), Some(30));
        assert_eq!(log.sent().len(), expected, "回放表必须恰好用完");
        log.assert_read_only(g304_spec().protocol);
    }

    /// 回放用的单交换会话。`responses` 是 JSON 片段：裸帧字符串沿用交换级
    /// 时延，对象形式可以单独指定到达时延。
    fn one_exchange(delay_ms: u32, responses: &str) -> String {
        let request = build_frame(1, 5, 0, 0x0B, &[]);
        let request: Vec<String> = request.iter().map(|b| format!("{b:02X}")).collect();
        format!(
            r#"{{
              "schema": 1,
              "device": {{"brand":"Test","model":"Replay","vid":"046D","pid":"C53F","connection":"receiver"}},
              "source": {{"kind":"synthetic","ref":"总预算与虚拟时钟用例"}},
              "session": "budget",
              "exchanges":[{{
                "request":"{}",
                "responses":[{responses}],
                "delay_ms":{delay_ms},
                "note":"预算用例"
              }}]
            }}"#,
            request.join(" ")
        )
    }

    const BATTERY_FRAME: &str = r#""11 01 05 0A 1E 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00""#;
    /// 另一条请求的应答（feature 不同），只会被记成 stale。
    const STALE_FRAME: &str = r#""11 01 07 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00""#;

    /// 总预算必须按协议层自己的时钟算：陈旧帧 40ms 到了、真正的应答 140ms
    /// 才到，100ms 的预算已经耗尽，这次查询只能按超时返回。
    ///
    /// 以前协议层用 `Instant::now()`（真实时间）算剩余预算，而回放推进的是
    /// 虚拟时间：收下陈旧帧之后真实时间几乎没走，剩余预算原封不动，迟到的
    /// 应答就被当成“预算内到达”，这条用例会假通过。
    #[test]
    fn replay_late_reply_runs_out_the_total_budget() {
        let responses = format!(
            r#"{{"frame":{STALE_FRAME},"delay_ms":40}},{{"frame":{BATTERY_FRAME},"delay_ms":120}}"#
        );
        let json = one_exchange(0, &responses);
        let (transport, log) = crate::driver::replay::ReplayTransport::from_json(&json);
        let clock = transport.clock();
        let mut dev = hidpp_with_clock(Box::new(transport), clock);

        assert_eq!(
            dev.call_within(5, 0, &[], 100).unwrap(),
            None,
            "120ms 才到的应答超出 100ms 总预算，不能被接受"
        );
        assert_eq!(log.sent().len(), 1, "超时不该重发请求");
    }

    /// 同一条会话、预算放宽到 200ms：陈旧帧之后的那条应答必须被接受。
    /// 用来证明上一条用例卡的是预算，不是“陈旧帧把它带坏了”。
    #[test]
    fn replay_same_session_passes_with_a_wide_enough_budget() {
        let responses = format!(
            r#"{{"frame":{STALE_FRAME},"delay_ms":40}},{{"frame":{BATTERY_FRAME},"delay_ms":120}}"#
        );
        let json = one_exchange(0, &responses);
        let (transport, _log) = crate::driver::replay::ReplayTransport::from_json(&json);
        let clock = transport.clock();
        let mut dev = hidpp_with_clock(Box::new(transport), clock);

        let r = dev
            .call_within(5, 0, &[], 200)
            .expect("回放不能失败")
            .expect("预算内到达的应答必须被接受");
        assert_eq!(r.get(4), Some(&0x1E), "电量 30%");
    }

    /// 错误帧不能被吞成“没有电量”：驱动把它原样报成错误，错误码来自
    /// 帧里的 params[1]。
    #[test]
    fn replay_battery_error_frame_is_reported() {
        let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
            "hidpp/g304/receiver/battery_error.json",
        );
        let mut dev = hidpp_with(Box::new(transport));
        dev.f_battery = Some(5);
        let err = dev.read_only_battery().unwrap_err();
        assert!(err.contains("错误 0x01"), "{err}");
        log.assert_read_only(g304_spec().protocol);
    }

    /// 非百分比字节不能被夹成满电，正常边界值保持原样。
    #[test]
    fn invalid_battery_percentage_is_unknown_in_both_read_paths() {
        for read_only in [false, true] {
            for level in [0, 100, 101, 255] {
                let mut frame = vec![0; REPORT_LEN];
                frame[..5].copy_from_slice(&[0x11, 1, 5, 0, level]);
                let (io, sends) = ScriptIo::script(vec![Some(frame)]);
                let mut dev = hidpp_with(io);
                dev.f_battery = Some(5);
                let battery = if read_only {
                    dev.read_only_battery()
                } else {
                    dev.battery()
                }
                .unwrap();
                assert_eq!(battery, (level <= 100).then_some(level));
                assert_eq!(*sends.lock().unwrap(), 1);
            }
        }
    }

    /// 回放完整只读诊断会话：打开、身份复核、设备名、两块扇区、当前 DPI
    /// 和电量；全程没有写入功能，快照能给出配对型号与运行态 DPI。
    /// 诊断报告里的 `trace` 段就靠这里：每次协议交换必须留下一条请求和
    /// 一条应答，长度与真实帧一致（HID++ 长报文 20 字节）。
    #[test]
    fn diagnose_trace_records_each_exchange() {
        crate::driver::trace::begin();
        let (transport, _log) = crate::driver::replay::ReplayTransport::from_fixture(
            "hidpp/g304/receiver/read_session.json",
        );
        let limits = crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项必须带驱动")
            .limits;
        let clock = transport.clock();
        let mut dev = Hidpp::with_transport(
            Box::new(transport),
            clock,
            Some(g304()),
            limits,
            g304_spec().caps,
            true,
            false,
        )
        .expect("回放完整只读会话");
        let _ = dev.read_only_snapshot().expect("回放只读快照");
        let (frames, dropped) = crate::driver::trace::take();

        assert_eq!(dropped, 0, "一次完整会话必须落在容量上限内");
        assert!(
            frames.len() >= 100,
            "G304 全量读取的帧数远多于 100：实际 {}",
            frames.len()
        );
        assert_eq!(frames[0].dir, "out", "第一帧是请求");
        for f in &frames {
            assert_eq!(
                f.hex.split(' ').count(),
                20,
                "HID++ 长报文是 20 字节：{}",
                f.hex
            );
        }
        let outs = frames.iter().filter(|f| f.dir == "out").count();
        let ins = frames.iter().filter(|f| f.dir == "in").count();
        assert_eq!(outs, ins, "这份会话的每个请求都有应答");
    }

    #[test]
    fn replay_read_only_diagnose_session() {
        let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
            "hidpp/g304/receiver/read_session.json",
        );
        let expected = transport.expected_requests();
        let limits = crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项必须带驱动")
            .limits;
        let clock = transport.clock();
        let mut dev = Hidpp::with_transport(
            Box::new(transport),
            clock,
            Some(g304()),
            limits,
            g304_spec().caps,
            true,
            false,
        )
        .expect("回放完整只读会话");

        let snap = dev.read_only_snapshot().expect("回放只读快照");
        assert_eq!(snap.model, "G304 Lightspeed Wireless Gaming Mouse");
        assert_eq!(snap.polling_hz, 1000);
        assert_eq!(snap.dpi, vec![400, 800, 1600, 3200, 6400]);
        assert_eq!(snap.stage_active, 1);
        assert_eq!(snap.dpi_current, Some(800));
        assert_eq!(dev.read_only_battery().expect("回放电量"), Some(30));
        assert_eq!(log.sent().len(), expected, "回放表必须恰好用完");
        log.assert_read_only(g304_spec().protocol);
    }

    /// 固定合成会话用于逐字节验证，不能计入真机证据。
    fn gpw_fixture() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/hidpp/gpw/wired/read_session.json"
        ))
        .unwrap()
    }

    /// 打开与实际注册项相同的运行态策略，桌面和诊断都不可写。
    fn gpw_open(
        transport: crate::driver::replay::ReplayTransport,
        read_only: bool,
    ) -> Result<Hidpp, ReadFailure> {
        let spec = crate::driver::profile(0x046D, 0xC088)
            .unwrap()
            .driver
            .unwrap();
        let crate::driver::Layout::HidppRuntime(runtime) = spec.protocol.layout() else {
            panic!("GPW 必须使用运行态配置")
        };
        let clock = transport.clock();
        Hidpp::with_transport_mode(
            Box::new(transport),
            clock,
            None,
            spec.limits,
            spec.caps,
            SessionMode {
                read_only,
                writable: spec.writable,
                runtime: Some(runtime),
            },
        )
    }

    /// 功能编号来自这份合成会话；同时检查运行态写和板载访问都未发生。
    fn assert_gpw_reads_only(log: &crate::driver::replay::ReplayLog) {
        for frame in log.sent() {
            assert_eq!(frame.len(), REPORT_LEN);
            assert_eq!(frame[1], 1, "只访问明确声明的有线设备索引");
            let function = frame[3] >> 4;
            let read = match frame[2] {
                0 => frame[4..6] != [0x81, 0x00],
                1 => function <= 1,
                2 => function == 0,
                3 => function <= 2,
                4 => function <= 1,
                _ => false,
            };
            assert!(read, "不允许运行态写入或板载访问：{frame:02X?}");
        }
    }

    /// GUI 和诊断复用同一条读取路径，范围来自设备，运行态不伪造档位。
    #[test]
    fn gpw_replay_reads_runtime_fields_without_writing() {
        for read_only in [false, true] {
            let (transport, log) =
                crate::driver::replay::ReplayTransport::from_json(&gpw_fixture().to_string());
            let expected = transport.expected_requests();
            let mut dev = gpw_open(transport, read_only).unwrap();
            let mut snap = dev.read_only_snapshot().unwrap();
            assert_eq!(snap.dpi_current, Some(800));
            assert_eq!((snap.dpi_min, snap.dpi_max), (100, 25600));
            assert_eq!(dev.runtime_dpi.as_ref().unwrap().step, Some(50));
            assert_eq!(snap.polling_hz, 250);
            assert!(snap.dpi.is_empty());
            assert_eq!(snap.stage_count, 0);
            assert_eq!(snap.caps.dpi_stages, Access::NONE);
            assert!(snap.caps.dpi.read && snap.caps.polling.read);
            assert!(!snap.caps.dpi.write && !snap.caps.polling.write);
            assert_eq!(dev.read_only_battery().unwrap(), Some(70));
            assert_eq!(log.sent().len(), expected);
            let before = log.sent().len();
            for cmd in [Cmd::Dpi(0, 900), Cmd::Polling(500), Cmd::Activate(0)] {
                assert!(matches!(
                    dev.apply(cmd, &mut snap),
                    Err(WriteError::Rejected(_))
                ));
            }
            let _ = dev.flush();
            assert_eq!(log.sent().len(), before, "被拒绝的操作与退出不能触碰设备");
            assert_gpw_reads_only(&log);
        }
    }

    /// 修改合成应答时仍保留原来的请求，便于验证异常读取的结论。
    fn gpw_response(
        fixture: &mut serde_json::Value,
        exchange: usize,
        update: impl FnOnce(&mut Vec<String>),
    ) {
        let reply = fixture["exchanges"][exchange]["responses"][0]
            .as_str()
            .unwrap();
        let mut bytes: Vec<String> = reply.split_whitespace().map(str::to_string).collect();
        update(&mut bytes);
        fixture["exchanges"][exchange]["responses"][0] = serde_json::json!(bytes.join(" "));
    }

    /// 一次异常字段读取不能被包装成成功值或触发修复写入。
    #[test]
    fn gpw_replay_rejects_invalid_sensor_and_report_interval() {
        for exchange in [19, 20] {
            let mut fixture = gpw_fixture();
            gpw_response(&mut fixture, exchange, |bytes| {
                bytes[4] = if exchange == 19 { "01" } else { "03" }.into()
            });
            let (transport, log) =
                crate::driver::replay::ReplayTransport::from_json(&fixture.to_string());
            let mut dev = gpw_open(transport, true).unwrap();
            assert!(matches!(
                dev.read_only_snapshot(),
                Err(ReadFailure::Failed(_))
            ));
            assert_gpw_reads_only(&log);
        }
    }

    /// 范围或型号不匹配时停止初始化，不能沿用 G304 范围继续读取。
    #[test]
    fn gpw_replay_rejects_another_model_or_sensor_range() {
        for exchange in [6, 11] {
            let mut fixture = gpw_fixture();
            gpw_response(&mut fixture, exchange, |bytes| {
                bytes[4] = if exchange == 6 { "58" } else { "01" }.into()
            });
            let (transport, log) =
                crate::driver::replay::ReplayTransport::from_json(&fixture.to_string());
            assert!(matches!(
                gpw_open(transport, true),
                Err(ReadFailure::Failed(_))
            ));
            assert_gpw_reads_only(&log);
        }
    }

    /// 不回包与残片分别上报未知和失败，残片后完整报告仍能采用。
    #[test]
    fn gpw_sensor_discovery_distinguishes_timeout_and_short_reports() {
        for mode in 0..3 {
            let mut fixture = gpw_fixture();
            let full = fixture["exchanges"][10]["responses"][0]
                .as_str()
                .unwrap()
                .to_owned();
            let short = full
                .split_whitespace()
                .take(5)
                .collect::<Vec<_>>()
                .join(" ");
            fixture["exchanges"][10]["responses"] = match mode {
                0 => serde_json::json!([]),
                1 => serde_json::json!([short]),
                _ => serde_json::json!([short, full]),
            };
            let (transport, log) =
                crate::driver::replay::ReplayTransport::from_json(&fixture.to_string());
            let opened = gpw_open(transport, true);
            match mode {
                0 => assert!(matches!(opened, Err(ReadFailure::NoResponse(_)))),
                1 => assert!(matches!(opened, Err(ReadFailure::Failed(_)))),
                _ => assert!(opened.is_ok()),
            }
            assert_gpw_reads_only(&log);
        }
    }

    /// 移除未声明的功能并重排请求编号，模拟明确不支持而不是通信超时。
    fn gpw_fixture_without_optional_features() -> serde_json::Value {
        let mut fixture = gpw_fixture();
        let exchanges = fixture["exchanges"].as_array_mut().unwrap();
        exchanges.retain(|exchange| {
            let feature = exchange["request"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .nth(2)
                .unwrap();
            feature != "03" && feature != "04"
        });
        for (i, exchange) in exchanges.iter_mut().enumerate() {
            let mut request: Vec<String> = exchange["request"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .map(str::to_string)
                .collect();
            let swid = (i + 10) % 15 + 1;
            let function = u8::from_str_radix(&request[3], 16).unwrap() & 0xF0;
            request[3] = format!("{:02X}", function | swid as u8);
            let missing = request[2] == "00"
                && matches!(
                    (request[4].as_str(), request[5].as_str()),
                    ("22", "01") | ("80", "60")
                );
            let mut reply: Vec<String> = exchange["responses"][0]
                .as_str()
                .unwrap()
                .split_whitespace()
                .map(str::to_string)
                .collect();
            reply[3] = request[3].clone();
            if missing {
                reply[4] = "00".into();
            }
            exchange["request"] = serde_json::json!(request.join(" "));
            exchange["responses"][0] = serde_json::json!(reply.join(" "));
        }
        fixture
    }

    /// 缺少 DPI 或回报率特性不影响已声明的电量，不补默认范围或 1000Hz。
    #[test]
    fn gpw_replay_hides_features_the_device_does_not_declare() {
        let (transport, log) = crate::driver::replay::ReplayTransport::from_json(
            &gpw_fixture_without_optional_features().to_string(),
        );
        let expected = transport.expected_requests();
        let mut dev = gpw_open(transport, true).unwrap();
        let snap = dev.read_only_snapshot().unwrap();
        assert_eq!(snap.caps.dpi, Access::NONE);
        assert_eq!(snap.caps.polling, Access::NONE);
        assert_eq!(snap.dpi_current, None);
        assert_eq!((snap.dpi_min, snap.dpi_max, snap.polling_hz), (0, 0, 0));
        assert_eq!(dev.read_only_battery().unwrap(), Some(70));
        assert_eq!(log.sent().len(), expected);
        assert_gpw_reads_only(&log);
    }

    /// 身份变更必须清掉运行态范围与能力，旧会话不再发送任何查询。
    #[test]
    fn gpw_identity_change_invalidates_runtime_configuration() {
        let (transport, log) =
            crate::driver::replay::ReplayTransport::from_json(&gpw_fixture().to_string());
        let mut dev = gpw_open(transport, true).unwrap();
        let before = log.sent().len();
        dev.on_identity_changed("另一台设备");
        assert!(matches!(
            dev.read_only_snapshot(),
            Err(ReadFailure::Failed(_))
        ));
        assert!(dev.runtime_dpi.is_none() && dev.runtime_rates.is_empty());
        assert_eq!(log.sent().len(), before);
        assert_gpw_reads_only(&log);
    }

    /// 只读诊断入口不得触发补偿写入：即使驱动里还有未落盘档位和未恢复
    /// DPI，`read_only_snapshot` / `read_only_battery` 也一个写命令都不发。
    #[test]
    fn read_only_session_never_writes() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(1);
        dev.pending_restore = Some(1600);
        let _ = dev.read_only_snapshot().expect("只读快照");
        let _ = dev.read_only_battery().expect("只读电量");
        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 0, "只读会话不能写扇区");
        assert!(
            !s.sent.iter().any(|f| f[2] == 7 && f[3] >> 4 >= 6),
            "只读会话不能发送扇区写命令"
        );
    }

    /// 未验证型号：能力位整体降级为只读，写入在发帧之前就被拒绝。
    /// 与诊断会话的区别是它仍走普通传输，只是不写。
    #[test]
    fn unverified_session_reads_but_never_writes() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.writable = false;
        let mut snap = Snapshot::default();
        let before = state.lock().unwrap().sent.len();

        let caps = dev.current_caps();
        // 读能力必须与验证等级无关：降级只清写入位。
        let expected = caps_for(dev.caps, dev.f_dpi.is_some(), dev.f_battery.is_some(), true);
        assert_eq!(caps.dpi.read, expected.dpi.read);
        assert_eq!(caps.battery.read, expected.battery.read);
        assert!(caps.dpi.read, "未验证型号仍要显示当前 DPI");
        assert!(!caps.dpi.write, "未验证型号不允许改 DPI");
        assert!(!caps.polling.write, "未验证型号不允许改回报率");
        assert!(!caps.has_sensor_settings(), "未验证型号不开放传感器参数");

        assert!(matches!(
            dev.apply(Cmd::Dpi(0, 1600), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            dev.apply_batch(&[Cmd::Polling(500)], &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(
            state.lock().unwrap().sent.len(),
            before,
            "被拒绝的写入不能发到设备"
        );
    }

    /// 只读会话的权限检查必须落在驱动边界：调用方误用变更路径时，不能
    /// 有任何写命令发到设备，也不能借 flush 落盘。
    #[test]
    fn read_only_session_rejects_writes() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.read_only = true;
        let mut snap = Snapshot::default();
        let before = state.lock().unwrap().sent.len();

        assert!(matches!(
            dev.apply(Cmd::Dpi(0, 1600), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            dev.apply_batch(&[Cmd::Dpi(0, 1600)], &mut snap),
            Err(WriteError::Rejected(_))
        ));
        dev.pending_default = Some(1);
        assert!(dev.flush().is_err(), "只读会话不能保存待落盘档位");

        assert_eq!(
            state.lock().unwrap().sent.len(),
            before,
            "只读会话不能发送变更帧"
        );
    }

    /// 自检恢复入口也是写设备：只读会话、未验证型号和没有已验证布局的
    /// 会话必须直接拒绝，且不能发出任何帧。
    #[test]
    fn restore_entries_respect_read_only_and_unverified_bounds() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let before = state.lock().unwrap().sent.len();

        dev.read_only = true;
        assert!(dev.restore_onboard_default(1).is_err());
        assert!(dev.restore_live_dpi(800).is_err());

        dev.read_only = false;
        dev.writable = false;
        assert!(dev.restore_onboard_default(1).is_err());
        assert!(dev.restore_live_dpi(800).is_err());

        dev.writable = true;
        dev.layout = None;
        assert!(dev.restore_onboard_default(1).is_err());
        assert!(dev.restore_live_dpi(800).is_err());
        assert_eq!(
            state.lock().unwrap().sent.len(),
            before,
            "被拒绝的恢复不能发帧"
        );
    }

    /// 恢复值必须落在布局/型号的已证实范围内。
    #[test]
    fn restore_values_follow_verified_bounds() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let before = state.lock().unwrap().sent.len();
        assert!(dev.restore_onboard_default(99).is_err(), "档位超出布局");
        let (_, dpi_max) = dev.limits.dpi;
        assert!(
            dev.restore_live_dpi(dpi_max + 1).is_err(),
            "运行态 DPI 超出已证实范围"
        );
        assert_eq!(state.lock().unwrap().sent.len(), before);
    }

    /// 已验证的可写会话仍能正常恢复：边界校验不能挡住自检本身。
    #[test]
    fn verified_writable_session_can_restore() {
        let (io, _state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.restore_onboard_default(1).expect("默认档恢复");
        dev.restore_live_dpi(800).expect("运行态 DPI 恢复");
    }

    /// 回报率的扇区编码回归：领域 Hz 写进 report_rate 字节必须仍是整数
    /// 毫秒，现有四档的发包字节保持不变。
    #[test]
    fn polling_rates_keep_the_original_sector_encoding() {
        for (hz, ms) in [(125u16, 8u8), (250, 4), (500, 2), (1000, 1)] {
            let (io, state) = FakeIo::new(fake_sector(), 800);
            let mut dev = test_hidpp(io);
            let mut snap = Snapshot {
                dpi: vec![400, 800, 1600, 3200, 6400],
                stage_count: 5,
                ..Snapshot::default()
            };
            dev.apply_batch(&[Cmd::Polling(hz)], &mut snap).unwrap();
            let s = state.lock().unwrap();
            assert_eq!(
                s.sector[g304().report_rate_at],
                ms,
                "{hz} Hz 应写成 {ms} ms"
            );
        }
    }

    /// 扇区里的回报率是整数毫秒；2000/4000/8000 Hz 没有对应编码，注册表
    /// 也没有开放。写入入口必须在碰扇区之前拒绝。
    #[test]
    fn rates_above_1000_hz_are_rejected_before_touching_the_sector() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            ..Snapshot::default()
        };
        for hz in [2000u16, 4000, 8000] {
            let err = dev.apply_batch(&[Cmd::Polling(hz)], &mut snap).unwrap_err();
            assert!(matches!(err, WriteError::Rejected(_)), "{hz} Hz 应拒绝");
        }
        assert_eq!(state.lock().unwrap().sector_writes, 0);
        assert_eq!(snap.polling_hz, 0, "快照保持原值");
    }

    /// 整批校验必须在写设备之前完成：一条非法命令既不能留下半批写入，也
    /// 不能把乐观值写进快照——下一次读改写会拿它当基准算。
    #[test]
    fn invalid_command_in_a_batch_writes_nothing() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 1,
            ..Snapshot::default()
        };
        let before = snap.dpi.clone();
        let stages_before = dev.stages.clone();

        // 第一条合法、第二条越界：`Rejected` 的契约是“设备状态未变”。
        let err = dev
            .apply_batch(&[Cmd::Dpi(0, 900), Cmd::Dpi(9, 900)], &mut snap)
            .unwrap_err();

        assert!(matches!(&err, WriteError::Rejected(_)));
        assert_eq!(snap.dpi, before, "拒绝后快照不能留下乐观值");
        assert_eq!(dev.stages, stages_before, "驱动缓存也不能提前改");
        let s = state.lock().unwrap();
        assert_eq!(s.sector_writes, 0, "拒绝前不能碰扇区");
        assert!(s.write_buf.is_empty(), "拒绝前不能开始写扇区");
    }

    /// 后台补写前必须强制复核身份：30 秒缓存还没到期，但接收器已经换配，
    /// 旧布局的档位/DPI 不能写到新设备上。
    #[test]
    fn background_settle_forces_identity_before_writing() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        // 假设备对未知 feature 回零载荷，名字会被读成空串，用来模拟换配。
        dev.f_name = Some(9);
        dev.name = "G304".into();
        dev.identity_due = Instant::now() + IDENTITY_EVERY;
        dev.pending_default = Some(2);
        dev.pending_restore = Some(800);
        let writes_before = state.lock().unwrap().sector_writes;

        let err = dev.snapshot().expect_err("换配后必须停止补写");

        assert!(err.contains("更换"), "{err}");
        assert!(dev.identity_mismatch);
        assert_eq!(dev.pending_default, None, "旧设备的待落盘状态必须清掉");
        assert_eq!(dev.pending_restore, None);
        assert_eq!(
            state.lock().unwrap().sector_writes,
            writes_before,
            "不能用旧布局写换配后的设备"
        );
    }

    /// 同一接收器换配**同型号**鼠标：名字一模一样，只有 Unit UUID 变了。
    /// 只看名字时这种情况完全隐形，旧布局和待落盘档位会写进新设备。
    #[test]
    fn same_model_swap_is_caught_by_the_unit_id() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());
        dev.pending_default = Some(2);
        dev.pending_restore = Some(800);
        let writes_before = state.lock().unwrap().sector_writes;

        // 换上去的另一只同型号：名字不变，编号不同。
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0xAA, 0xBB, 0xCC, 0xDD]))]);
        dev.io = io;
        dev.check_identity(true);

        assert!(dev.identity_mismatch, "同型号换配必须被识别");
        assert_eq!(dev.pending_default, None, "旧设备的待落盘档位必须清掉");
        assert_eq!(dev.pending_restore, None);
        assert_eq!(dev.unit_id, None, "旧编号不能留给新设备");
        assert_eq!(
            state.lock().unwrap().sector_writes,
            writes_before,
            "身份未确认前不能写扇区"
        );
    }

    /// 初始化前后必须核对同一台设备：名称与布局先读、编号后读时，接收器可能
    /// 在中间换配。旧布局配新编号的组合一旦成立，周期复核就再也发现不了。
    #[test]
    fn open_rejects_a_device_that_changed_during_initialization() {
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0xAA, 0xBB, 0xCC, 0xDD]))]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());
        dev.layout = Some(g304());
        dev.profile_sector = Some(1);

        let err = dev.confirm_identity_after_open().unwrap_err();
        assert!(err.message().contains("初始化期间"), "{err:?}");
        assert!(dev.identity_mismatch);
        assert!(dev.layout.is_none(), "旧型号的布局必须作废");
        assert_eq!(dev.profile_sector, None);
        assert_eq!(dev.unit_id, None);
    }

    /// 同一台设备：收尾核对通过，并把下一次周期复核顺延——刚校验过，
    /// 首个快照不该再读一遍。
    #[test]
    fn open_confirm_reschedules_the_periodic_check() {
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0x34, 0x12, 0xA7, 0x0C]))]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());
        dev.identity_due = dev.clock.now();

        dev.confirm_identity_after_open().unwrap();
        assert!(dev.identity_ok && !dev.identity_mismatch);
        assert!(
            dev.identity_due >= dev.clock.now() + IDENTITY_EVERY / 2,
            "核对过就要顺延"
        );
    }

    /// 收尾读不到编号：确认不了同一台，但也不能判定换了设备——先禁止写入，
    /// 等周期复核。
    #[test]
    fn open_without_a_readable_unit_id_only_blocks_writes() {
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0; 4]))]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());

        dev.confirm_identity_after_open().unwrap();
        assert!(!dev.identity_mismatch, "读不到编号不等于换了设备");
        assert!(!dev.identity_ok, "确认不了身份时禁止写入");
    }

    /// 收尾读取超时也不能判成“换了设备”：可能是休眠或干扰，先暂停写入，
    /// 让周期复核去确认。
    #[test]
    fn open_confirm_timeout_is_not_a_device_change() {
        let (io, _) = ScriptIo::script(vec![None]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());

        dev.confirm_identity_after_open().unwrap();
        assert!(!dev.identity_mismatch, "一次超时不能把会话判死");
        assert!(!dev.identity_ok, "未确认身份时禁止写入");
    }

    /// 没有实例编号的型号退回设备名：初始化期间换成别的型号同样要拦下。
    #[test]
    fn open_rejects_a_name_change_when_the_device_has_no_unit_id() {
        let (io, _) = ScriptIo::script(vec![
            Some(name_frame(0, &[4])),
            Some(name_frame(1, b"G50")),
            Some(name_frame(1, b"2\0\0")),
        ]);
        let mut dev = hidpp_with(io);
        dev.f_name = Some(F_NAME);
        dev.unit_id = None;

        let err = dev.confirm_identity_after_open().unwrap_err();
        assert!(err.message().contains("初始化期间"), "{err:?}");
        assert!(dev.identity_mismatch);
    }

    /// 编号没变就是同一台设备：待落盘状态保留，不能因为一次复核就把用户的
    /// 选择丢掉。
    #[test]
    fn same_unit_id_keeps_pending_state() {
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0x34, 0x12, 0xA7, 0x0C]))]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());
        dev.pending_default = Some(3);
        dev.check_identity(true);
        assert!(!dev.identity_mismatch);
        assert!(dev.identity_ok);
        assert_eq!(dev.pending_default, Some(3));
    }

    /// 编号暂时读不到（休眠/超时）只让写入失效，不能断言换了设备：待落盘
    /// 状态留着，复核成功后继续补写。
    #[test]
    fn unreadable_unit_id_only_blocks_writes() {
        let (io, _) = ScriptIo::script(vec![None]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        dev.unit_id = Some("3412A70C".into());
        dev.pending_default = Some(3);
        dev.check_identity(true);
        assert!(!dev.identity_mismatch, "读不到不等于换了设备");
        assert!(!dev.identity_ok, "未确认身份时必须禁止写入");
        assert_eq!(dev.pending_default, Some(3));
    }

    /// 全零编号是固件没写入编号，不能当成“同一台设备”的凭证。
    #[test]
    fn zero_unit_id_is_not_an_identity() {
        let (io, _) = ScriptIo::script(vec![Some(fw_frame([0; 4]))]);
        let mut dev = hidpp_with(io);
        dev.f_fw = Some(F_FW);
        assert_eq!(dev.read_unit_id().unwrap(), None);
    }

    /// 切档已经改变传感器后，后续扇区写入即使被明确拒绝，整批也不能报告
    /// “设备状态未变”：按未确认返回，保留待落盘档位，让上层先回读。
    #[test]
    fn stage_switch_then_rejected_sector_is_unconfirmed() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        // 破坏 CRC：扇区读取成功但校验失败，update_profile 会在开始写之前
        // 返回 Rejected；此时传感器已经被 Activate 切过。
        state.lock().unwrap().sector[g304().sector_len - 1] ^= 0xFF;
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 1,
            dpi_current: Some(800),
            ..Snapshot::default()
        };
        let dpi_before = snap.dpi.clone();

        let err = dev
            .apply_batch(&[Cmd::Activate(2), Cmd::Polling(500)], &mut snap)
            .unwrap_err();

        match err {
            WriteError::Unconfirmed(m) => {
                assert!(m.contains("档位已切换"), "{m}");
                assert!(m.contains("配置写入未完成"), "{m}");
            }
            other => panic!("部分生效必须报未确认，实际 {other:?}"),
        }
        assert_eq!(snap.dpi, dpi_before, "失败时快照不能留下乐观值");
        assert_eq!(snap.stage_active, 1);
        assert_eq!(dev.pending_default, Some(2), "已切换的档位仍待后台补存");
        assert_eq!(state.lock().unwrap().dpi, 1600, "传感器确实已切档");
        assert_eq!(state.lock().unwrap().sector_writes, 0);
    }

    /// 每一步都应答 OK、但扇区根本没被改写时，提交后的回读必须抓住它：
    /// 这正是接收器吞命令的现场，只看应答会当成功。
    #[test]
    fn swallowed_commit_is_caught_by_read_back() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().swallow_commit = true;
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 0,
            ..Snapshot::default()
        };
        let dpi_before = snap.dpi.clone();
        snap.polling_hz = 1000;

        let err = dev
            .apply_batch(&[Cmd::Polling(250)], &mut snap)
            .unwrap_err();

        match err {
            WriteError::Unconfirmed(m) => assert!(m.contains("未落盘"), "{m}"),
            other => panic!("扇区没改必须报未确认，实际 {other:?}"),
        }
        assert_eq!(snap.polling_hz, 1000, "快照不能留下没落盘的乐观值");
        assert_eq!(snap.dpi, dpi_before);
        assert_eq!(dev.polling_hz, 1000, "驱动缓存也不能提前改");
    }

    /// 回读只覆盖改动的块：改一个字段不该为了校验再读整扇区。
    #[test]
    fn read_back_touches_only_the_changed_block() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi: vec![400, 800, 1600, 3200, 6400],
            stage_count: 5,
            stage_active: 0,
            ..Snapshot::default()
        };
        dev.apply_batch(&[Cmd::Polling(250)], &mut snap).unwrap();

        let s = state.lock().unwrap();
        let reads = s
            .sent
            .iter()
            .filter(|f| f[2] == s.f_onboard && f[3] >> 4 == 5)
            .count();
        // 1 次整扇区读（15 块 + 尾读 = 16 帧）+ 1 次校验回读。
        assert_eq!(reads, 17, "回读不该把整扇区再读一遍");
    }

    /// HID++ 没有「提交后待比对的目标块」：confirm 只能刷新实际配置，
    /// 既不能冒称 Verified，也不能顺手补写待落档位。
    #[test]
    fn confirm_only_refreshes_without_claiming_success() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(2);
        let mut snap = Snapshot::default();
        assert_eq!(dev.confirm(&mut snap).unwrap(), ConfirmResult::ReadOnly);
        assert_eq!(dev.pending_default, Some(2), "确认路径不能落盘");
        assert_eq!(state.lock().unwrap().sector_writes, 0, "确认不能写扇区");
        assert!(!snap.dpi.is_empty(), "确认仍要刷新实际配置");
    }

    /// 保存失败必须保留待保存档位并进入退避；成功确认后才能清空。
    #[test]
    fn failed_deferred_save_keeps_the_pending_stage() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().fail_start_write = true;
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(2);
        dev.settle_default_stage();
        assert_eq!(dev.pending_default, Some(2));
        assert!(dev.save_error.is_some());
        let retry_at = dev.save_retry_at.expect("失败后要排重试");
        let remaining = retry_at.saturating_duration_since(Instant::now());
        assert!(
            remaining > Duration::from_secs(4) && remaining <= Duration::from_secs(5),
            "首轮退避应为 5s，实际 {remaining:?}"
        );

        let sent = state.lock().unwrap().sent.len();
        dev.settle_default_stage();
        assert_eq!(
            state.lock().unwrap().sent.len(),
            sent,
            "退避期内不能反复写 EEPROM"
        );

        state.lock().unwrap().fail_start_write = false;
        dev.save_retry_at = None;
        dev.settle_default_stage();
        assert_eq!(dev.pending_default, None);
        assert!(dev.save_error.is_none());
        assert_eq!(state.lock().unwrap().sector[g304().default_index_at], 2);
    }

    /// 默认档位保存失败后，改回报率等修改会顺带把档位写进扇区；这次合并
    /// 保存成功后旧的“尚未保存”错误必须清掉，不能永久留在快照里。
    #[test]
    fn carried_save_clears_a_previous_save_failure() {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        state.lock().unwrap().fail_start_write = true;
        let mut dev = test_hidpp(io);
        dev.pending_default = Some(2);
        dev.settle_default_stage();
        assert!(dev.save_error.is_some());

        state.lock().unwrap().fail_start_write = false;
        dev.update_profile(g304(), |data| {
            data[g304().report_rate_at] = 4;
            true
        })
        .unwrap();

        assert_eq!(dev.pending_default, None);
        assert!(dev.save_error.is_none(), "合并保存成功后不能残留旧错误");
        assert_eq!(dev.save_failures, 0);
        assert_eq!(dev.save_retry_at, None);
        assert_eq!(state.lock().unwrap().sector[g304().default_index_at], 2);
    }
}
