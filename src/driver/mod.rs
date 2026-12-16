//! Protocol drivers.
//!
//! Every supported family speaks a different vendor protocol, but everything
//! above this module only ever sees [`Cmd`] and [`Snapshot`]. A driver is owned
//! by one worker thread (see `devices::real_worker`), so it can hold raw HID
//! handles and cached registers without any locking.
//!
//! The shared model is the **mouse** configuration domain: [`Cmd`],
//! [`Snapshot`], [`Caps`] and [`Limits`] describe DPI, polling and sensor
//! tuning. Keyboard profiles are read-only and never get a driver; adding
//! keyboard lighting/keymap settings requires a separate settings model, not
//! more fields here.

mod clock;
pub mod hidpp;
pub mod rapoo;
mod registry;
#[cfg(test)]
pub(crate) mod replay;
pub(crate) mod trace;
mod transport;

use std::time::Instant;

pub use hidpp::{Hidpp, HidppLayout, HidppRuntime};
pub use rapoo::{Rapoo, RapooLayout};
pub use registry::{
    fallback, fallbacks, profile, profiles, DeviceProfile, VendorFallback, Verification,
};

/// 写入在协议层的阶段结果。调用方据此决定是否还要做只读确认。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    /// 设备已经是目标值，一个字节都没写。
    Unchanged,
    /// 驱动已完成本批写入并更新 `snap`；协议允许时已做回读校验。
    ///
    /// 若驱动还有异步落盘的部分（例如 HID++ 攒着默认档位一起写扇区），
    /// 落盘结果由 `Snapshot::save_error` 单独表达，不在这里假装已经持久化；
    /// 代价是不会再走 `confirm`。这类驱动必须让 `confirm` 返回 `ReadOnly`。
    Confirmed,
    /// 写入与提交已完成，但按协议要等通信保护间隔后再只读确认。
    Committed,
}

/// 写入失败的结构化原因。调用方不能把所有失败都当成"重试一次写入"：
/// 已经可能落盘的失败重放会多写一次 EEPROM，而未开始的失败又必须纠正界面。
///
/// “提交已确认、回读暂时失败”不在这里：那是 [`WriteOutcome::Committed`]
/// 之后的异步确认路径，由采集线程只重试读取。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteError {
    /// 尚未开始写入：参数/能力校验失败，或准备阶段的读取失败。设备状态未变。
    Rejected(String),
    /// 写入或提交途中失败/应答超时，是否落盘未知。
    Unconfirmed(String),
}

impl WriteError {
    /// 给日志/界面用的失败原因，不区分阶段。
    pub fn message(&self) -> &str {
        match self {
            Self::Rejected(m) | Self::Unconfirmed(m) => m,
        }
    }
}

/// 只读查询失败的两类原因。
///
/// 诊断报告和 CLI 退出码必须区分“设备没应答”（可能休眠/关机，结果未知，
/// 不算失败）和“明确失败”（打开失败、协议错误、设备拒绝等）。错误类型
/// 一路从驱动传到这里，不再靠错误文案里的中文子串猜。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFailure {
    /// 期限内没有收到应答：结果未知。
    NoResponse(String),
    /// 明确的打开、协议或 I/O 错误。
    Failed(String),
}

impl ReadFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::NoResponse(m) | Self::Failed(m) => m,
        }
    }

    pub fn no_response(&self) -> bool {
        matches!(self, Self::NoResponse(_))
    }
}

/// 普通字符串错误默认按“明确失败”处理；只有确知超时的调用点才构造
/// `NoResponse`。
impl From<String> for ReadFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<ReadFailure> for String {
    fn from(failure: ReadFailure) -> Self {
        failure.message().to_string()
    }
}

/// 只读确认的结果。`snap` 不论哪种成功结果都应按设备实际值更新。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmResult {
    /// 回读值与本次写入目标一致。
    Verified,
    /// 回读成功，但设备值不等于写入目标（设备没有持久化）。
    Mismatch(String),
    /// 没有待确认的写入目标，只刷新了设备实际配置。
    ///
    /// 驱动若不做提交后比对（写入路径已自校验，或落盘是异步的），必须返回
    /// 这个值而不是 `Verified`：采集线程据此不会把本批命令标成已确认。
    ReadOnly,
}

/// 单项设置的读写边界。
///
/// 写一定以读为前提（写入前驱动都会回读或持有可信快照），所以没有"只写"。
/// 未验证的布局、只暴露读取通道的固件用 [`Access::READ_ONLY`]。
/// 这里只有运行态权限：能否持久化由驱动的写入结果单独表达
/// （`WriteOutcome` / `Snapshot::save_error`），读取成功不能证明已持久化。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Access {
    pub read: bool,
    pub write: bool,
}

impl Access {
    pub const NONE: Access = Access {
        read: false,
        write: false,
    };
    pub const READ_ONLY: Access = Access {
        read: true,
        write: false,
    };
    pub const READ_WRITE: Access = Access {
        read: true,
        write: true,
    };
}

/// Which **mouse** blocks a device really has. The UI hides everything that is
/// hidden instead of rendering switches that would do nothing on this model.
/// Keyboards are read-only and never reach this model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caps {
    /// A single DPI value.
    pub dpi: Access,
    /// Several switchable stages ([`Cmd::Activate`] has an effect).
    pub dpi_stages: Access,
    pub polling: Access,
    /// LOD / motion sync / line & wave correction / debounce / sleep are
    /// separate capabilities: firmware often exposes only some of them.
    pub lod: Access,
    pub motion_sync: Access,
    pub line_corr: Access,
    pub wave_corr: Access,
    pub debounce_press: Access,
    pub debounce_release: Access,
    pub sleep: Access,
    /// The device reports a battery percentage; the protocol has no write path.
    pub battery: Access,
}

impl Caps {
    /// A full gaming-mouse block: stages, polling rate and sensor tuning.
    pub const MOUSE_FULL: Caps = Caps {
        dpi: Access::READ_WRITE,
        dpi_stages: Access::READ_WRITE,
        polling: Access::READ_WRITE,
        lod: Access::READ_WRITE,
        motion_sync: Access::READ_WRITE,
        line_corr: Access::READ_WRITE,
        wave_corr: Access::READ_WRITE,
        debounce_press: Access::READ_WRITE,
        debounce_release: Access::READ_WRITE,
        sleep: Access::READ_WRITE,
        battery: Access::READ_ONLY,
    };

    /// DPI only — the fallback when a mouse's onboard profile cannot be read.
    /// Battery is feature-derived for HID++, so the base value stays hidden.
    pub const MOUSE_DPI: Caps = Caps {
        dpi: Access::READ_WRITE,
        dpi_stages: Access::NONE,
        polling: Access::NONE,
        lod: Access::NONE,
        motion_sync: Access::NONE,
        line_corr: Access::NONE,
        wave_corr: Access::NONE,
        debounce_press: Access::NONE,
        debounce_release: Access::NONE,
        sleep: Access::NONE,
        battery: Access::NONE,
    };

    /// Stages and report rate, both stored in the onboard profile; no
    /// lift-off/debounce knobs, because that firmware does not expose them.
    pub const MOUSE_STAGES: Caps = Caps {
        dpi: Access::READ_WRITE,
        dpi_stages: Access::READ_WRITE,
        polling: Access::READ_WRITE,
        lod: Access::NONE,
        motion_sync: Access::NONE,
        line_corr: Access::NONE,
        wave_corr: Access::NONE,
        debounce_press: Access::NONE,
        debounce_release: Access::NONE,
        sleep: Access::NONE,
        battery: Access::READ_ONLY,
    };

    /// Whether this capability set allows a command. The UI already hides
    /// unsupported controls; drivers use this at the write boundary so a stale
    /// page or a programmatic caller cannot write a field the model lacks.
    pub fn supports(self, cmd: Cmd) -> bool {
        match cmd {
            Cmd::Refresh => true,
            Cmd::Polling(_) => self.polling.write,
            Cmd::Motion(_) => self.motion_sync.write,
            Cmd::Line(_) => self.line_corr.write,
            Cmd::Wave(_) => self.wave_corr.write,
            Cmd::Debounce(_, true) => self.debounce_press.write,
            Cmd::Debounce(_, false) => self.debounce_release.write,
            Cmd::Sleep(_) => self.sleep.write,
            Cmd::Lod(_) => self.lod.write,
            Cmd::Activate(_) => self.dpi_stages.write,
            Cmd::Dpi(..) => self.dpi.write,
        }
    }

    /// 把整组能力降级成只读：读取位保持原样，写入位全部清掉。
    ///
    /// 未验证型号（`Verification::Imported`）走这条路：协议能读出什么就显示
    /// 什么，但一个字段也不许写。界面按 `Caps` 隐藏控件，驱动再用同一份结果
    /// 挡写入，两边不会各说一套。
    pub const fn read_only(self) -> Caps {
        const fn ro(a: Access) -> Access {
            Access {
                read: a.read,
                write: false,
            }
        }
        Caps {
            dpi: ro(self.dpi),
            dpi_stages: ro(self.dpi_stages),
            polling: ro(self.polling),
            lod: ro(self.lod),
            motion_sync: ro(self.motion_sync),
            line_corr: ro(self.line_corr),
            wave_corr: ro(self.wave_corr),
            debounce_press: ro(self.debounce_press),
            debounce_release: ro(self.debounce_release),
            sleep: ro(self.sleep),
            battery: ro(self.battery),
        }
    }

    /// 是否有任何一项是可读的：注册表用它挡住"带驱动但一个字也读不出来"
    /// 的条目，那种卡片在界面上只有一个空页面。
    pub const fn has_any_read(self) -> bool {
        self.dpi.read
            || self.dpi_stages.read
            || self.polling.read
            || self.lod.read
            || self.motion_sync.read
            || self.line_corr.read
            || self.wave_corr.read
            || self.debounce_press.read
            || self.debounce_release.read
            || self.sleep.read
            || self.battery.read
    }

    /// 是否有任何一项传感器/按键设置可写：配置页据此决定是否渲染
    /// "传感器与按键"卡片。
    pub const fn has_sensor_settings(self) -> bool {
        self.lod.write
            || self.motion_sync.write
            || self.line_corr.write
            || self.wave_corr.write
            || self.debounce_press.write
            || self.debounce_release.write
            || self.sleep.write
    }
}

/// 鼠标配置快照。键盘/只读设备没有驱动，不会产生快照；新增键盘设置应另建
/// 设置模型，而不是往这里加字段。
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Filled in by drivers that can ask the device for its own name; empty
    /// means "keep the name from the device table".
    pub model: String,
    /// 设备实例编号（十六进制），能读到的驱动才填。
    ///
    /// 名称只说明型号，接收器换配另一只同型号鼠标时一模一样；编号变了
    /// 才是“另一台设备”，界面据此重新采集 DPI 基线。
    pub unit_id: Option<String>,
    pub caps: Caps,
    /// 回报率的领域单位：Hz。协议自己编码成毫秒间隔/枚举，界面不再换算
    /// `1000 / ms`。
    pub polling_hz: u16,
    pub lod: u8,
    pub motion: bool,
    pub stage_count: u8,
    pub stage_active: u8,
    /// 运行态当前 DPI。驱动只能读配置区、读不到传感器实时值时为 `None`
    /// （例如雷柏）；诊断报告据此区分“已确认的活动档”和“仅是配置值”。
    pub dpi_current: Option<u16>,
    pub dpi: Vec<u16>,
    /// What the firmware accepts, so the editor can clamp instead of writing
    /// a value the sensor silently rounds off.
    pub dpi_min: u16,
    pub dpi_max: u16,
    pub debounce_press: u8,
    pub debounce_release: u8,
    pub sleep_min: u8,
    pub line_corr: bool,
    pub wave_corr: bool,
    /// 周期落盘失败的原因。成功后清空；界面据此提示“设置仍在运行态生效，
    /// 但断电后会回到旧值”，而不是把失败只写进日志。
    pub save_error: Option<String>,
}

impl Snapshot {
    /// 界面展示的当前 DPI：优先运行态读数；只读配置区的驱动没有运行态值，
    /// 回退到驱动推断的活动档。
    pub fn current_dpi(&self) -> Option<u16> {
        self.dpi_current
            .or_else(|| self.dpi.get(self.stage_active as usize).copied())
    }
}

/// 鼠标配置命令。每条命令都携带绝对值，所以连续微调只需要每字段的最后一条。
/// 键盘只读，不接受这里的命令。
#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Refresh,
    /// 回报率，单位 Hz（领域单位）；驱动在协议边界编码。
    Polling(u16),
    Motion(bool),
    Line(bool),
    Wave(bool),
    Debounce(u8, bool),
    Sleep(u8),
    Lod(u8),
    Activate(u8),
    Dpi(u8, u16),
}

impl Cmd {
    /// Whether two commands write the same field. Holding "+" for a second
    /// becomes a single write, not ten.
    pub fn same_field(&self, other: &Cmd) -> bool {
        match (self, other) {
            (Cmd::Refresh, Cmd::Refresh) => true,
            (Cmd::Polling(_), Cmd::Polling(_)) => true,
            (Cmd::Motion(_), Cmd::Motion(_)) => true,
            (Cmd::Line(_), Cmd::Line(_)) => true,
            (Cmd::Wave(_), Cmd::Wave(_)) => true,
            (Cmd::Debounce(_, a), Cmd::Debounce(_, b)) => a == b,
            (Cmd::Sleep(_), Cmd::Sleep(_)) => true,
            (Cmd::Lod(_), Cmd::Lod(_)) => true,
            (Cmd::Activate(_), Cmd::Activate(_)) => true,
            (Cmd::Dpi(a, _), Cmd::Dpi(b, _)) => a == b,
            _ => false,
        }
    }
}

/// 打开一个协议适配器。`spec` 里同时带着该型号的协议、布局、能力和取值
/// 范围，驱动不再把型号差异写死在代码里。
///
/// `writable` 为假时打开的是"能读不能写"的会话：走正常传输（不像诊断会话
/// 那样强制 strict），但能力位与写入入口都被封成只读。未验证型号用它。
pub fn open(spec: DriverSpec, path: &[u16]) -> Result<Box<dyn Driver>, String> {
    spec.protocol
        .open(path, spec.limits, spec.caps, spec.writable)
}

pub trait Driver: Send {
    /// Reads the whole configuration. Called on open and every few seconds.
    fn snapshot(&mut self) -> Result<Snapshot, String>;

    /// Battery percentage, or `None` when the device does not report one.
    fn battery(&mut self) -> Result<Option<u8>, String>;

    /// 写入一个字段，并按协议能做到的程度更新 `snap`。
    ///
    /// 返回 [`WriteOutcome::Committed`] 表示已经提交、但还需要在
    /// [`Self::next_io_at`] 之后调用 [`Self::confirm`] 做只读校验。
    fn apply(&mut self, cmd: Cmd, snap: &mut Snapshot) -> Result<WriteOutcome, WriteError>;

    /// 执行一次合批。默认逐条执行，协议允许时由驱动覆盖成“读一次、写一次、
    /// 提交一次”，减少一轮输入里对同一寄存器块/扇区的重复读写。
    ///
    /// 默认实现必须保留 [`WriteOutcome::Committed`]：只实现 `apply` 的驱动
    /// 若返回 `Committed`，合批后仍需采集线程调用 `confirm`。遇到第一个错误
    /// 立刻停止——`Unconfirmed` 之后继续写可能重复擦写 EEPROM。
    ///
    /// 注意默认实现无法预校验：它逐条调用 `apply`，所以**可能已经写入前几条**
    /// 才返回 [`WriteError::Rejected`]。这不会让设备状态错乱（调用方收到
    /// `Rejected` 会重新读取实际配置），但与 `Rejected`“设备状态未变”的字面
    /// 约定不符。要保住这条约定，驱动得像 `hidpp`/`rapoo` 那样先把整批校验
    /// 完再动手。
    fn apply_batch(
        &mut self,
        cmds: &[Cmd],
        snap: &mut Snapshot,
    ) -> Result<WriteOutcome, WriteError> {
        let mut committed = false;
        let mut written = false;
        for cmd in cmds {
            match self.apply(*cmd, snap)? {
                WriteOutcome::Committed => {
                    committed = true;
                    written = true;
                }
                WriteOutcome::Confirmed => written = true,
                WriteOutcome::Unchanged => {}
            }
        }
        Ok(if committed {
            WriteOutcome::Committed
        } else if written {
            WriteOutcome::Confirmed
        } else {
            WriteOutcome::Unchanged
        })
    }

    /// 只读确认：读回设备当前配置，更新 `snap`，并比对上一次提交的目标值。
    ///
    /// 这条路径**不得**写入、补偿或落盘，否则一次后台恢复就可能改掉用户
    /// 没有编辑过的设置。HID++ 的 `snapshot()`/`battery()` 会补写待落档位，
    /// 因而不能拿来当确认。
    fn confirm(&mut self, snap: &mut Snapshot) -> Result<ConfirmResult, String>;

    /// 驱动要求的下一次可通信时刻（提交后的保护间隔）。
    ///
    /// 采集线程在等待期间继续接收、合并命令，而不是把 HID 调用卡在驱动里。
    fn next_io_at(&self) -> Option<Instant> {
        None
    }

    /// 关闭驱动前调用：把攒着、还没落盘的持久化状态提交掉。
    ///
    /// 默认实现没有待写内容。返回错误让退出路径能记录“这次没保存成功”，
    /// 而不是像周期落盘那样只写日志继续。
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// 后台轮询失败后，判断 HID 句柄本身是否还有效（设备被拔掉时会失效）。
    /// 只查句柄，不向设备发命令，用来区分休眠超时与真正断连。
    fn link_alive(&self) -> bool;
}

/// 型号布局。每个协议族有自己的布局类型，族与布局的对应关系由这个枚举保证：
/// 打开驱动时先对族名校验，再取出对应变体，不会出现"雷柏地址表配 HID++ 驱动"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// 雷柏：寄存器地址表，必须是真机验证过的那一份。
    Rapoo(&'static RapooLayout),
    /// HID++：板载扇区布局；`None` 表示未验证，只走特性发现。
    Hidpp(Option<&'static HidppLayout>),
    /// HID++：精确型号的运行态只读配置，与通用回退和板载布局分开。
    HidppRuntime(&'static HidppRuntime),
}

impl Layout {
    /// 这套布局属于哪个协议族（注册表里的名字）。
    ///
    /// 注册表用它挡住跨协议引用：把雷柏地址表挂到 HID++ 上，两边都不会
    /// 报错，只会全部读到垃圾。
    pub fn family(self) -> &'static str {
        match self {
            Layout::Rapoo(_) => "rapoo",
            Layout::Hidpp(_) | Layout::HidppRuntime(_) => "hidpp",
        }
    }
}

/// 打开驱动的函数签名。
///
/// 单独起名字有两个理由：`FAMILIES` 里每条都要写一遍，内联写会把表压成
/// 一行长签名；clippy 的 `type_complexity` 也会拦。
pub type OpenFn = fn(Layout, &[u16], Limits, Caps, bool) -> Result<Box<dyn Driver>, String>;

/// 一个协议族：共用的传输约定 + 打开方式。
///
/// 加新协议族只需要在 [`FAMILIES`] 里加一条、在 [`Layout`] 里加一个变体和
/// 一个 `open_*` 函数；`Kind` 这类"再列一遍所有协议"的枚举已经删掉，因为
/// 每多一个族都要在好几处 match 里补一行，漏一处就是运行时 panic。
pub struct Family {
    /// 注册表 `protocol = "..."` 用的名字，也是诊断报告里的稳定代码。
    pub name: &'static str,
    /// 候选 HID 集合，**按优先级排列**。
    ///
    /// 厂商把配置命令放在哪个集合上因型号而异，有的还在第二个集合上；
    /// 单值实现会让这类设备永远选不中通道。枚举时取第一个命中的集合。
    pub channels: &'static [(u16, u16)],
    /// 这个族允许"不引用布局"吗？允许时用哪个布局值（HID++ 的 `none`）。
    /// `None` 表示必须有布局：没有地址就没有可写通道。
    pub layout_none: Option<Layout>,
    /// 打开驱动。布局已在注册表侧校验过族别，这里只需取出对应变体。
    pub open: OpenFn,
    /// 这一帧是不是"改动设备"的命令（写块 / 提交 / 删除……）。
    ///
    /// 生产路径不用它；回放测试靠它证明"只读会话一次也没写过设备"。放在族
    /// 描述里而不是让每个测试各写一份：写操作码变了，这条规则和驱动在同一个
    /// 模块里，不会漏。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) writes: fn(&[u8]) -> bool,
}

impl Family {
    /// 该协议族的所有候选集合。顺序即优先级。
    pub fn channels(&self) -> &'static [(u16, u16)] {
        self.channels
    }

    /// 在这台设备的集合列表里挑一个能用的配置通道。
    ///
    /// 按 [`Self::channels`] 的顺序取第一个命中的：厂商把命令通道放在第二个
    /// 集合上的型号因此也能选中，而不必为每个族写死一个 usage。
    pub fn pick(&self, usages: &[(u16, u16)]) -> Option<(u16, u16)> {
        self.channels
            .iter()
            .copied()
            .find(|channel| usages.contains(channel))
    }
}

fn open_rapoo(
    layout: Layout,
    path: &[u16],
    limits: Limits,
    caps: Caps,
    writable: bool,
) -> Result<Box<dyn Driver>, String> {
    let Layout::Rapoo(layout) = layout else {
        return Err("布局与协议族不匹配：rapoo 需要寄存器地址表".into());
    };
    Ok(Box::new(Rapoo::with_policy(
        path, layout, limits, caps, writable,
    )?))
}

fn open_hidpp(
    layout: Layout,
    path: &[u16],
    limits: Limits,
    caps: Caps,
    writable: bool,
) -> Result<Box<dyn Driver>, String> {
    match layout {
        Layout::Hidpp(layout) => Ok(Box::new(Hidpp::with_policy(
            path, layout, limits, caps, writable,
        )?)),
        Layout::HidppRuntime(runtime) => Ok(Box::new(Hidpp::with_runtime_policy(
            path, runtime, limits, caps, writable,
        )?)),
        _ => Err("布局与协议族不匹配：hidpp 需要板载布局或运行态配置".into()),
    }
}

/// 协议族表：新增协议族只改这里，不需要在别处再列一遍所有协议。
///
/// 集合用法来自真机枚举：`0xFF00/0x000E` 是雷柏的命令通道，`0xFF00/0x0002`
/// 是 HID++ 2.0 的长报文通道（7 字节的 `0x0001` 只回 HID++ 1.0 错误帧，
/// 所以不在候选里）。
pub const FAMILIES: &[Family] = &[
    Family {
        name: "rapoo",
        channels: &[(0xFF00, 0x000E)],
        // 雷柏没有"无布局"模式：地址表就是它的全部信息。
        layout_none: None,
        open: open_rapoo,
        writes: rapoo::is_write_frame,
    },
    Family {
        name: "hidpp",
        channels: &[(0xFF00, 0x0002)],
        // 未验证型号只走特性发现，仍然可读电量与当前 DPI。
        layout_none: Some(Layout::Hidpp(None)),
        open: open_hidpp,
        writes: hidpp::is_write_frame,
    },
];

/// 按注册表里的名字查协议族。
pub fn family(name: &str) -> Option<&'static Family> {
    FAMILIES.iter().find(|f| f.name == name)
}

/// 具体协议适配器：协议族 + 该型号的布局。
///
/// 把两者绑在同一个值里，避免"某族配了别的族的布局"这种运行时才发现的
/// 组合；族名与布局变体的一致性在 [`Protocol::new`] 里校验。
#[derive(Clone, Copy)]
pub struct Protocol {
    family: &'static Family,
    layout: Layout,
}

impl Protocol {
    /// 组合协议族与布局。族与布局变体不一致直接拒绝。
    pub fn new(family: &'static Family, layout: Layout) -> Result<Self, String> {
        if layout.family() != family.name {
            return Err(format!(
                "布局属于 {} 协议，与协议族 {} 不一致",
                layout.family(),
                family.name
            ));
        }
        Ok(Self { family, layout })
    }

    /// 注册表里的协议名，也是诊断报告的 `protocol` 字段。
    pub fn name(self) -> &'static str {
        self.family.name
    }

    /// 候选 HID 集合，按优先级排列。
    pub fn channels(self) -> &'static [(u16, u16)] {
        self.family.channels()
    }

    /// 从这台设备的集合列表里挑出配置通道（族内优先级顺序）。
    pub fn pick_channel(self, usages: &[(u16, u16)]) -> Option<(u16, u16)> {
        self.family.pick(usages)
    }

    /// 这一帧是否会改动设备状态。只读边界断言用它，见 `driver::replay`。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn writes_frame(self, frame: &[u8]) -> bool {
        (self.family.writes)(frame)
    }

    pub fn layout(self) -> Layout {
        self.layout
    }

    pub fn open(
        self,
        path: &[u16],
        limits: Limits,
        caps: Caps,
        writable: bool,
    ) -> Result<Box<dyn Driver>, String> {
        (self.family.open)(self.layout, path, limits, caps, writable)
    }
}

impl std::fmt::Debug for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Protocol")
            .field("family", &self.family.name)
            .field("layout", &self.layout)
            .finish()
    }
}

/// 规格对比只比族名与布局内容，不比函数指针：同一族的两条注册项可能
/// 拿到不同的 `Family` 地址，但语义相同。
impl PartialEq for Protocol {
    fn eq(&self, other: &Self) -> bool {
        self.family.name == other.family.name && self.layout == other.layout
    }
}

/// 一个鼠标协议适配器需要的全部型号差异。键盘没有 `DriverSpec`；要加键盘
/// 配置，先建立独立的设置模型，再重新定义这条边界。
///
/// `PartialEq` 用于热插拔后的对比：同一个 container id 换了身份（插线 ↔ 接收
/// 器）时规格会变，旧 worker 必须重建而不是继续用着。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriverSpec {
    pub protocol: Protocol,
    pub limits: Limits,
    /// 该型号真正暴露的能力块，来自注册表的 `[device.caps]`。
    ///
    /// 放在这里而不是布局里：能力是「型号 × 固件」的属性，布局只描述寄存器
    /// 或扇区的结构。两者分开后，新增型号可以在数据文件里声明能力，不必写
    /// 一个只有 `caps` 不同的 Rust 常量。
    pub caps: Caps,
    /// 该条目是否达到"可以写入设备"的验证等级。
    ///
    /// 只有真机验证过写入与持久化的型号才为 `true`。`false` 时驱动会走
    /// [`Caps::read_only`] 的能力位，并在写入入口直接拒绝——未验证型号只
    /// 展示读到的值，不碰用户设备上的设置。
    pub writable: bool,
}

/// 原始 LOD 编码 → 物理毫米的显示换算。
///
/// 写入仍然用原始编码；这里只回答"这个编码在界面上该显示几毫米"。G304 这
/// 类型号不开放 LOD，对应字段不会被用到；VT1 Pro 的编码 1..11 对应
/// 1.0..2.0 mm（0.9 + code / 10）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LodScale {
    /// 编码 0 对应的毫米数（十分之一毫米）。
    pub base_tenths: u16,
    /// 每增加一个编码增加的十分之一毫米数。
    pub step_tenths: u16,
}

impl LodScale {
    pub const UNKNOWN: LodScale = LodScale {
        base_tenths: 0,
        step_tenths: 0,
    };

    pub fn tenths(self, code: u8) -> u16 {
        self.base_tenths + code as u16 * self.step_tenths
    }
}

/// 界面允许写入的取值范围。字段是值编码，不是物理单位；驱动和 UI
/// 都以它为唯一边界，避免页面里再出现一套写死的 1..32 / 5..120。
/// `lod_scale` 只负责把编码显示成物理单位，不参与写入。
///
/// 数据文件里没有声明的那一项是 `(0, 0)` / 空列表：它只在 `caps` 未开放
/// 写入时合法，界面按能力位不渲染对应控件，驱动也不会读到这个值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub dpi: (u16, u16),
    /// 可选回报率，单位 Hz；顺序就是界面上的展示顺序。
    pub polling_hz: &'static [u16],
    pub debounce: (u8, u8),
    pub sleep: (u8, u8),
    pub lod: (u8, u8),
    pub lod_scale: LodScale,
    /// LOD 的推荐编码范围（含端点），只用于 UI 的建议标签；`None` 表示
    /// 这个型号不给建议。
    pub lod_recommended: Option<(u8, u8)>,
}

/// 领域 Hz → 协议的整数毫秒间隔。
///
/// 现有两个协议都用"1 = 1000 Hz"的毫秒编码：125/250/500/1000 Hz 能无损
/// 往返；2000 Hz 及以上不是整数毫秒，返回 `None`——这些档位要等协议层提供
/// 其它编码，不能靠截断糊过去。
pub(crate) fn interval_ms_from_hz(hz: u16) -> Option<u8> {
    let ms = 1000 / hz.max(1) as u32;
    (1000 % hz.max(1) as u32 == 0 && ms <= u8::MAX as u32).then_some(ms as u8)
}

/// 协议的整数毫秒间隔 → 领域 Hz。
///
/// 0 按 1 ms 处理：现有固件把"未设置"回成 0，界面按 1000 Hz 展示，和旧行为
/// 一致。
pub(crate) fn hz_from_interval_ms(ms: u8) -> u16 {
    1000 / ms.max(1) as u16
}

/// 全部未声明：只读设备和"这个型号没有这项能力"的条目都用它。
pub const UNKNOWN_LIMITS: Limits = Limits {
    dpi: (0, 0),
    polling_hz: &[],
    debounce: (0, 0),
    sleep: (0, 0),
    lod: (0, 0),
    lod_scale: LodScale::UNKNOWN,
    lod_recommended: None,
};

impl Default for Limits {
    fn default() -> Self {
        UNKNOWN_LIMITS
    }
}

/// 设备形态。界面据此选图标；与协议族（`Kind`）无关，一把键盘和一个
/// 接收器都可能走同一条厂商通道。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceType {
    Mouse,
    Keyboard,
    Receiver,
    Unknown,
}

impl DeviceType {
    /// 接收器在配对后才报出真正的设备名，用它把“接收器”图标换成鼠标/键盘。
    /// 只认明确的词，认不出来就保留原形态。
    pub fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        if lower.contains("mouse") || lower.contains("鼠标") {
            Some(Self::Mouse)
        } else if lower.contains("keyboard") || lower.contains("键盘") {
            Some(Self::Keyboard)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mouse => "鼠标",
            Self::Keyboard => "键盘",
            Self::Receiver => "接收器",
            Self::Unknown => "设备",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 协议族表是唯一的"有哪几个协议"清单：名字唯一、每族至少一个候选集合、
    /// 无布局兜底与族名对得上。加族时漏写一处会在这里失败，而不是等到
    /// 某台设备打开时才 panic。
    #[test]
    fn families_are_declared_once() {
        let mut seen = std::collections::BTreeSet::new();
        for f in FAMILIES {
            assert!(seen.insert(f.name), "协议族重名：{}", f.name);
            assert!(!f.channels.is_empty(), "{} 没有候选集合", f.name);
            if let Some(layout) = f.layout_none {
                assert_eq!(layout.family(), f.name, "{} 的无布局兜底不属于本族", f.name);
            }
            assert!(family(f.name).is_some(), "{} 查不回来", f.name);
        }
        assert!(
            family("steelseries").is_none(),
            "没有证据的族不该出现在表里"
        );
    }

    /// 候选集合按声明顺序取第一个命中的：厂商把命令通道放在第二个集合上的
    /// 型号也能选中。这是"单值 channel()"换成列表的原因。
    #[test]
    fn channels_are_tried_in_declared_order() {
        let probe = Family {
            name: "probe",
            channels: &[(0xFF00, 0x0002), (0xFFC0, 0x0001)],
            layout_none: None,
            open: open_hidpp,
            writes: hidpp::is_write_frame,
        };
        // 只有第二候选出现时能选中。
        assert_eq!(
            probe.pick(&[(0x0001, 0x0002), (0xFFC0, 0x0001)]),
            Some((0xFFC0, 0x0001))
        );
        // 两个都在时按声明顺序取第一个，不按设备枚举顺序。
        assert_eq!(
            probe.pick(&[(0xFFC0, 0x0001), (0xFF00, 0x0002)]),
            Some((0xFF00, 0x0002))
        );
        // 一个都没有就是没有配置通道，不能退化成"随便找一个集合"。
        assert_eq!(probe.pick(&[(0x0001, 0x0002)]), None);
    }

    /// 协议族与布局变体必须配套：把雷柏地址表塞给 HID++ 驱动，两边都不会
    /// 报错，只会全部读到垃圾。
    #[test]
    fn protocol_rejects_a_layout_from_another_family() {
        let hidpp = family("hidpp").expect("hidpp 族");
        assert!(Protocol::new(hidpp, Layout::Hidpp(None)).is_ok());

        let vt1 = crate::driver::profile(0x24AE, 0x1214)
            .and_then(|p| p.driver)
            .expect("VT1 Pro 注册项")
            .protocol
            .layout();
        let err = Protocol::new(hidpp, vt1).expect_err("跨族布局必须被拒绝");
        assert!(err.contains("rapoo"), "{err}");
        assert!(err.contains("hidpp"), "{err}");
    }

    /// 运行态配置仍属于 HID++，与板载布局及通用回退保持不同的会话身份。
    #[test]
    fn hidpp_runtime_is_distinct_from_profile_and_fallback_layouts() {
        static FIRST: HidppRuntime = HidppRuntime {
            name_contains: "pro wireless",
            device_index: 1,
        };
        static SECOND: HidppRuntime = HidppRuntime {
            name_contains: "pro wireless",
            device_index: 2,
        };
        let hidpp = family("hidpp").expect("HID++ 协议族");
        let runtime = Protocol::new(hidpp, Layout::HidppRuntime(&FIRST)).unwrap();
        assert_eq!(runtime.name(), "hidpp");
        assert_ne!(runtime, Protocol::new(hidpp, Layout::Hidpp(None)).unwrap());
        assert_ne!(
            runtime,
            Protocol::new(hidpp, Layout::HidppRuntime(&SECOND)).unwrap()
        );
        assert!(Protocol::new(family("rapoo").unwrap(), runtime.layout()).is_err());
    }

    /// Stages are separate fields: editing stage 2 must not swallow a pending
    /// edit of stage 5.
    #[test]
    fn dpi_stages_are_separate_fields() {
        assert!(!Cmd::Dpi(2, 800).same_field(&Cmd::Dpi(5, 800)));
        assert!(Cmd::Dpi(2, 800).same_field(&Cmd::Dpi(2, 1600)));
    }

    /// Press and release debounce share no field even though they live in the
    /// same EEPROM block.
    #[test]
    fn debounce_edges_are_separate_fields() {
        assert!(!Cmd::Debounce(8, true).same_field(&Cmd::Debounce(8, false)));
    }

    /// LOD 的物理单位换算是型号数据：VT1 Pro 的编码 1..11 是 1.0..2.0 mm。
    /// UI 只格式化，不再自己写 0.9 + code / 10。
    #[test]
    fn lod_scale_maps_the_model_codes() {
        let scale = profile(0x24AE, 0x1214)
            .and_then(|p| p.driver)
            .expect("VT1 Pro 注册项")
            .limits
            .lod_scale;
        assert_eq!(scale.tenths(0), 9);
        assert_eq!(scale.tenths(1), 10);
        assert_eq!(scale.tenths(11), 20);
        assert_eq!(UNKNOWN_LIMITS.lod_scale.tenths(5), 0);
        assert_eq!(Limits::default(), UNKNOWN_LIMITS);
    }

    /// 能力位必须和命令一一对应：UI 隐藏只是第一层，驱动在写入边界还要
    /// 挡住能力集不允许的命令。
    #[test]
    fn caps_gate_the_commands_they_claim() {
        assert!(Caps::MOUSE_FULL.supports(Cmd::Polling(1000)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Motion(true)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Line(true)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Wave(false)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Debounce(8, true)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Debounce(8, false)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Sleep(10)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Lod(2)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Dpi(0, 800)));
        assert!(Caps::MOUSE_FULL.supports(Cmd::Activate(1)));

        assert!(Caps::MOUSE_STAGES.supports(Cmd::Dpi(0, 800)));
        assert!(Caps::MOUSE_STAGES.supports(Cmd::Activate(1)));
        assert!(Caps::MOUSE_STAGES.supports(Cmd::Polling(1000)));
        assert!(!Caps::MOUSE_STAGES.supports(Cmd::Motion(true)));
        assert!(!Caps::MOUSE_STAGES.supports(Cmd::Lod(2)));
        assert!(!Caps::MOUSE_STAGES.supports(Cmd::Debounce(8, true)));

        assert!(Caps::MOUSE_DPI.supports(Cmd::Dpi(0, 800)));
        assert!(!Caps::MOUSE_DPI.supports(Cmd::Activate(1)));
        assert!(!Caps::MOUSE_DPI.supports(Cmd::Polling(1000)));
        assert!(!Caps::MOUSE_DPI.supports(Cmd::Motion(true)));
        assert!(!Caps::MOUSE_DPI.supports(Cmd::Sleep(10)));

        assert!(Caps::MOUSE_DPI.supports(Cmd::Refresh));
    }

    /// 界面显示优先用运行态 DPI；没有运行态读数时才回退到活动档。
    #[test]
    fn current_dpi_prefers_the_live_sensor_value() {
        let mut snap = Snapshot {
            dpi: vec![400, 800],
            stage_active: 1,
            dpi_current: Some(1200),
            ..Snapshot::default()
        };
        assert_eq!(snap.current_dpi(), Some(1200));
        snap.dpi_current = None;
        assert_eq!(snap.current_dpi(), Some(800));
    }

    /// 回报率是领域里唯一的单位：Hz 往返整数毫秒编码必须无损，界面上
    /// 不再自己算 `1000 / ms`。
    #[test]
    fn polling_rates_roundtrip_through_ms_intervals() {
        for (hz, ms) in [(125u16, 8u8), (250, 4), (500, 2), (1000, 1)] {
            assert_eq!(interval_ms_from_hz(hz), Some(ms), "{hz} Hz 编码");
            assert_eq!(hz_from_interval_ms(ms), hz, "{ms} ms 解码");
        }
        // 固件把"未设置"回成 0；按 1000 Hz 展示，和旧行为一致。
        assert_eq!(hz_from_interval_ms(0), 1000);
    }

    /// 2000/4000/8000 Hz 在领域里可以表示（u16），但不能编码成整数毫秒；
    /// 转换必须明确失败，不能截断成 0 ms 或悄悄换成别的档位。
    #[test]
    fn high_report_rates_need_a_new_encoding() {
        for hz in [2000u16, 4000, 8000] {
            assert_eq!(
                interval_ms_from_hz(hz),
                None,
                "{hz} Hz 不能用整数毫秒表示，协议层需要其它编码"
            );
        }
    }

    /// 只有在名字里明确写了形态时才改判，接收器自己报的名字保持原样。
    #[test]
    fn announced_name_refines_the_device_type() {
        assert_eq!(
            DeviceType::from_name("G304 Lightspeed Wireless Gaming Mouse"),
            Some(DeviceType::Mouse)
        );
        assert_eq!(
            DeviceType::from_name("MX Keys Keyboard"),
            Some(DeviceType::Keyboard)
        );
        assert_eq!(DeviceType::from_name("Lightspeed 接收器"), None);
        assert_eq!(DeviceType::from_name("USB Receiver"), None);
    }

    /// A mouse whose firmware only exposes DPI gets the narrower capability
    /// set; the UI relies on this to hide the rest. These are compile-time
    /// constants, so they are checked at compile time (runtime asserts would
    /// just trip clippy's `assertions_on_constants`).
    const _: () = {
        assert!(Caps::MOUSE_DPI.dpi.write);
        assert!(!Caps::MOUSE_DPI.dpi_stages.write);
        assert!(!Caps::MOUSE_DPI.polling.write);
        assert!(!Caps::MOUSE_DPI.has_sensor_settings());
        assert!(!Caps::MOUSE_DPI.battery.read);
        assert!(Caps::MOUSE_FULL.has_sensor_settings());
        assert!(Caps::MOUSE_FULL.battery.read);
        assert!(Caps::MOUSE_STAGES.battery.read);
    };
}
