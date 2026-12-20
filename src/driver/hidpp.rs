//! Logitech HID++ 2.0 over a Lightspeed receiver (046D:C53F).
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

pub mod runtime;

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
    /// 设备自报名字里必须包含的片段（不区分大小写）。空字符串表示不设门槛：
    /// 只有 VID/PID 与扇区大小参与复核。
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
    /// 只有明确的型号条件才能确认配对设备的布局。
    pub fn supports_name(&self, name: &str) -> bool {
        let expected = self.name_contains.trim();
        !expected.is_empty()
            && name
                .to_ascii_lowercase()
                .contains(&expected.to_ascii_lowercase())
    }
}

/// 把布局声明的能力和这次 feature discovery 的结果合起来。
///
/// `base` 来自注册表 `[device.caps]`，描述"这个型号理论上有什么"；feature
/// 描述"这台设备实际应答了什么"；两者都成立才在界面上开放对应控件。未验证
/// 布局按 DPI-only 处理，电池始终由 `0x1000` 是否出现决定。
/// 这一帧是不是写类命令：`func<<4 | swid` 的高半字节 ≥ 6 是扇区写入/提交。
///
/// HID++ 2.0 的板载 profile 功能号里，0–5 是读、6 以上是写。回放测试用它
/// 证明只读会话没有写过设备。
pub(crate) fn is_write_frame(frame: &[u8]) -> bool {
    frame.get(3).is_some_and(|b| b >> 4 >= 6)
}

/// 运行态功能的写函数判定：0x2201 功能 3 设当前 DPI，0x8060 功能 2 设
/// 回报率。功能索引由设备动态分配，回放断言需先用发现结果解析出功能 ID。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_runtime_write(feature_id: u16, func: u8) -> bool {
    matches!(
        (feature_id, func),
        (F_ADJUSTABLE_DPI, 3) | (runtime::F_REPORT_RATE, 2)
    )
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

/// 只在内部固定已探测的槽位；原入口仍使用既有设备发现流程。
struct SessionOptions {
    read_only: bool,
    writable: bool,
    device_idx: Option<u8>,
}

pub struct Hidpp {
    io: Box<dyn HidTransport>,
    dev_idx: u8,
    name: String,
    /// Feature indexes, resolved once. `None` = the device does not have it.
    f_name: Option<u8>,
    f_fw: Option<u8>,
    /// 已探测过的设备信息（`0x0003`）功能索引，可能来自接收器不同槽位。
    /// 迟到或别的槽位的身份帧也要按这些索引脱敏 Unit UUID。
    known_identity_features: Vec<u8>,
    /// 设备实例编号（`0x0003` function 0 的 Unit UUID，十六进制）。名称只
    /// 说明型号：同一接收器换配另一只同型号鼠标时名字一模一样，靠它区分
    /// 实例。读不到时为 `None`，身份复核退回按名字比较。
    unit_id: Option<String>,
    f_battery: Option<u8>,
    f_dpi: Option<u8>,
    f_onboard: Option<u8>,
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

    /// 记录一个可能承载设备信息的 feature 索引；多槽位接收器在切换槽位前
    /// 调用，之后的迟到帧也能按它脱敏。
    pub(super) fn note_identity_feature(&mut self, feature: u8) {
        if !self.known_identity_features.contains(&feature) {
            self.known_identity_features.push(feature);
        }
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
        Self::with_transport_options(
            io,
            clock,
            layout,
            limits,
            caps,
            SessionOptions {
                read_only,
                writable,
                device_idx: None,
            },
        )
    }

    /// 重新初始化指定槽位的全部特性，不能沿用另一只配对设备的功能索引。
    fn with_transport_options(
        io: Box<dyn HidTransport>,
        clock: Arc<dyn Clock>,
        layout: Option<&'static HidppLayout>,
        limits: Limits,
        caps: Caps,
        options: SessionOptions,
    ) -> Result<Hidpp, ReadFailure> {
        let SessionOptions {
            read_only,
            writable,
            device_idx,
        } = options;
        if device_idx.is_some_and(|index| !(1..=6).contains(&index)) {
            return Err(ReadFailure::Failed("接收器槽位超出支持范围".into()));
        }
        let mut dev = Hidpp {
            io,
            clock: clock.clone(),
            dev_idx: 0,
            name: String::new(),
            f_name: None,
            f_fw: None,
            known_identity_features: Vec::new(),
            unit_id: None,
            f_battery: None,
            f_dpi: None,
            f_onboard: None,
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
            read_only,
            writable,
            sw_id: SW_ID,
        };
        dev.dev_idx = match device_idx {
            Some(index) => index,
            None => dev.find_device()?.ok_or_else(|| {
                ReadFailure::NoResponse("接收器上没有设备应答（鼠标可能已关机或休眠）".into())
            })?,
        };
        // 功能发现失败（超时/错误帧）不能当成“没有这个功能”：那是暂时性
        // 通信问题，交给上层重连；只有设备明确回索引 0 才算不支持。
        dev.f_name = dev.feature(F_DEVICE_NAME)?;
        dev.f_battery = dev.feature(F_BATTERY_LEVEL_STATUS)?;
        dev.f_dpi = dev.feature(F_ADJUSTABLE_DPI)?;
        dev.f_onboard = dev.feature(F_ONBOARD_PROFILES)?;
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
                let policy = if writable {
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
            let short = buf.len() < need;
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
                && (error_echoes || (!is_error && same_feature && same_func && same_sw && !short));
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
            if !is_error
                && buf.get(3).is_some_and(|function| function >> 4 == 0)
                && buf.len() >= 9
                && buf.get(2).is_some_and(|feature| {
                    self.f_fw == Some(*feature) || self.known_identity_features.contains(feature)
                })
            {
                // 完整型号信息需要17字节，9字节残片仍可能泄漏新配对设备的UUID。
                // 不要求设备索引匹配：接收器换槽/迟到帧也带同一格式的编号。
                let id = [buf[5], buf[6], buf[7], buf[8]];
                if id.iter().any(|byte| *byte != 0) {
                    crate::driver::trace::redact_id(id);
                }
            }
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
        for idx in 1..=6u8 {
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
            .call_within_need(feature, 2, &[0], 7, TIMEOUT_MS)?
            .ok_or_else(|| ReadFailure::NoResponse("读取 DPI 超时".into()))?;
        if r.len() < 7 {
            return Err(ReadFailure::Failed("DPI 应答过短".into()));
        }
        Ok(u16::from_be_bytes([r[5], r[6]]))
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
        let caps = caps_for(
            self.caps,
            self.f_dpi.is_some(),
            self.f_battery.is_some(),
            has_profile,
        );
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
        dpi_step: 0,
        dpi_values: Vec::new(),
        polling_rates: Vec::new(),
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
                    // 扇区中间的 0 档（或坏数据里的越界值）不能被当成目标
                    // DPI 写进传感器。
                    let value = snap.dpi[stage as usize];
                    if value == 0 || value < self.limits.dpi.0 || value > self.limits.dpi.1 {
                        return Err(WriteError::Rejected(format!(
                            "dpi stage {stage} 的 DPI {value} 尚未配置或超出范围"
                        )));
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
        // 接收器换配后旧设备会话已经失效：返回失活让采集线程离线并重建，
        // 而不是拿着旧布局永远重试同一组失败读取。
        self.io.alive() && !self.identity_mismatch
    }

    fn flush(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("只读诊断会话不能保存设备配置".into());
        }
        if !self.writable {
            return Err("该型号尚未完成真机验证，当前只允许读取".into());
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
mod tests;
