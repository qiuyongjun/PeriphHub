use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::demo;
use crate::driver::{
    self, ConfirmResult, DeviceType, Driver, DriverSpec, Limits, Verification, WriteError,
    WriteOutcome,
};

pub use crate::driver::{Cmd, Snapshot};
use crate::hid::{self, ConnectionType};

pub const FULL_EVERY: Duration = Duration::from_secs(4);
pub const BATTERY_EVERY: Duration = Duration::from_secs(20);
/// 连续多次电量读数不变后，心跳从 20s 退到 60s；读数变化时立即回到 20s。
/// 电量本身变化很慢，没必要一直按秒级唤醒无线设备。
const BATTERY_SLOW_AFTER: u8 = 3;
const BATTERY_SLOW_EVERY: Duration = Duration::from_secs(60);
/// 设备明确不提供电量（`battery()` 返回 `None`）时，没必要每 20s 问一次。
const BATTERY_ABSENT_EVERY: Duration = Duration::from_secs(300);
const RETRY_EVERY: Duration = Duration::from_millis(1500);
/// 读取失败后的快速重试间隔；预算内最多两次额外只读重试。
const READ_RETRY: [Duration; 2] = [Duration::from_millis(250), Duration::from_millis(500)];
/// 写后只读确认的重试间隔。
const CONFIRM_RETRY: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
];
/// 快速恢复预算：预算内按短间隔重试，耗尽后降低频率但保持在线。
const RECOVERY_BUDGET: Duration = Duration::from_secs(3);
/// 预算耗尽后的全量读间隔：配置页要跟手，主页/浮窗可以更慢。
const SLOW_FULL: Duration = Duration::from_secs(5);
const SLOW_SUMMARY: Duration = Duration::from_secs(20);
/// 排队写入的最长等待时间（实际取它与当前模式慢读间隔的较大者）。
///
/// 配置读不回来时写入会一直卡在队列里：因为基准不可信，不敢写。但界面不能
/// 因此永远显示“正在写入设备”，命令必须有一个明确的结论——超时就结算成
/// “未写入”，等设备恢复后用户重点一次即可。
const WRITE_STALL: Duration = Duration::from_secs(6);
/// 插拔通知的合并窗口。一台复合设备插上会连着报好几条接口通知，每条都扫一
/// 遍等于把枚举开销翻几倍；等这一小会儿，最后一次事件之后的状态才是终态。
const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(400);
/// 退出时等采集线程收尾的总时长上限（见 `DeviceManager::shutdown`）。
const SHUTDOWN_WAIT: Duration = Duration::from_millis(1500);
/// 可写采集线程可能还有延迟落盘状态，退出时多给收尾时间；仍不是无限
/// 等待，避免驱动卡死时“退出”点了没反应。
const WRITE_SHUTDOWN_WAIT: Duration = Duration::from_secs(6);
/// 退出排空的总预算：通道关闭后把仍卡在通信保护期里的待写命令写完并确认。
/// 必须短于 `WRITE_SHUTDOWN_WAIT`，给最后的 flush 留出时间。
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(4);
/// 采集线程异常退出后的自动重建次数上限（60 秒窗口内）。设备返回一帧畸形
/// 数据就会 panic，无限重建会变成打转，超过次数就把错误摊给用户。
const MAX_RESTARTS: u8 = 3;
/// 被替换的旧采集线程最多等这么久；超过后不再无限期推迟新 worker，
/// 而是把离线原因摊给用户（旧线程卡死在同步 HID 调用时只能重插设备）。
const RETIRED_WAIT_LIMIT: Duration = Duration::from_secs(5);

/// 全量配置读取的策略。主页只需摘要，配置页才需要秒级刷新；浮窗只读电量。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ReadMode {
    BatteryOnly = 0,
    Summary = 1,
    Full = 2,
}

impl ReadMode {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => ReadMode::Summary,
            2 => ReadMode::Full,
            _ => ReadMode::BatteryOnly,
        }
    }

    /// 采集线程的空闲轮询间隔。只有浮窗会长时间静止，其他模式都要跟手。
    fn wait_ms(self) -> u64 {
        if self == ReadMode::BatteryOnly {
            900
        } else {
            200
        }
    }

    /// 周期全量读的间隔；`None` 表示只保留首次读取和电量轮询。
    fn full_every(self) -> Option<Duration> {
        match self {
            ReadMode::BatteryOnly => None,
            ReadMode::Summary => Some(Duration::from_secs(20)),
            ReadMode::Full => Some(FULL_EVERY),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub Arc<str>);

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub brand: String,
    pub model: String,
    /// 设备实例编号（十六进制），只有能读到的驱动才有。
    ///
    /// `model` 只说明型号：同一接收器换配另一只同型号鼠标时它是同一个值，
    /// 而设备侧的待写状态、DPI 基线都必须跟着实例走，不能跟着型号走。
    pub unit_id: Option<String>,
    /// 设备形态：首页卡片和配置页的图标据此区分鼠标、键盘、接收器。
    pub kind: DeviceType,
    pub connection: ConnectionType,
    pub has_config: bool,
    /// 是否可以写入。`has_config` 只说明有驱动（能读配置）；未验证型号
    /// 有驱动但不可写，配置页按这个字段禁用控件并说明原因。
    pub writable: bool,
    /// 该型号的验证等级。界面据此区分"能写"和"写得进去且断电后还在"：
    /// 只有 `write_verified` 会在配置页多一句持久化提示。
    pub evidence: Option<Verification>,
    /// 该型号的取值范围，配置页的步进/下拉都从这里取。
    pub limits: Limits,
    /// 只读原因：没有驱动时说明为什么只能列出来，有驱动但未验证时说明
    /// 写入边界。配置页原样展示。
    pub reason: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Online,
    Offline(String),
}

/// 鼠标配置页的编辑态；键盘只读，不使用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditorState {
    pub lod: u8,
    pub deb_press: u8,
    pub deb_release: u8,
    pub sleep_min: u8,
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            lod: 2,
            deb_press: 8,
            deb_release: 8,
            sleep_min: 10,
        }
    }
}

impl EditorState {
    pub fn from_snapshot(s: &Snapshot) -> Self {
        Self {
            lod: s.lod,
            deb_press: s.debounce_press,
            deb_release: s.debounce_release,
            sleep_min: s.sleep_min,
        }
    }
}

/// 后台同步状态，和写入错误分开保存。
///
/// 电量轮询成功不能清掉写入失败，后台读取失败也不该触发“操作失败”提示。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncState {
    /// 最近一次后台读取失败的原因；成功后清空。
    pub error: Option<String>,
    /// 快速恢复预算耗尽：当前快照可能过期，界面显示“同步异常”。
    pub stale: bool,
}

/// 一条命令的最终/阶段结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdOutcome {
    Confirmed,
    Unchanged,
    /// 被同一字段的后一条命令替代。
    Superseded,
    /// 已提交，等待设备确认。
    AwaitingConfirm,
    /// 写入结果未确认；不能据此宣称已持久化。
    Unconfirmed(String),
    Failed(String),
    /// 设备离线或基准配置尚未恢复。
    Unavailable(String),
}

#[derive(Clone, Debug)]
pub struct DeviceState {
    pub link: Link,
    pub battery: Option<u8>,
    /// 快照按帧共享：配置页每帧都会读它，整份深拷贝（含 DPI 表）没必要。
    /// `Arc` 也让同一帧内所有控件看到的是同一份数据。
    pub snap: Option<Arc<Snapshot>>,
    pub editor: EditorState,
    pub synced: Option<Instant>,
    /// 用户操作失败（写入被拒绝、设备不可用等）。连续在途写入共享错误，
    /// 只有新的写入序列开始时清除，和后台同步错误互不影响。
    pub last_error: Option<String>,
    /// 后台同步错误与快照是否过期。
    pub sync: SyncState,
    /// 有一条写命令已发出、采集线程还没回报处理结果。
    pub writing: bool,
    /// 写入已提交，正在等待设备确认。
    pub pending_confirm: bool,
    /// 提交结果未确认；设备实际配置会被重新读取，但不能宣称已持久化。
    pub write_unconfirmed: bool,
    /// 写入未确认后，设备实际配置是否已经成功回读完成。
    /// 失败前不能显示“已重新读取”。
    pub write_reread: bool,
}

impl Default for DeviceState {
    fn default() -> Self {
        Self {
            link: Link::Connecting,
            battery: None,
            snap: None,
            editor: EditorState::default(),
            synced: None,
            last_error: None,
            sync: SyncState::default(),
            writing: false,
            pending_confirm: false,
            write_unconfirmed: false,
            write_reread: false,
        }
    }
}

/// 采集线程收到的命令。序号由界面分配，结果回来时据此把“旧确认”和
/// “新编辑”区分开。
#[derive(Clone, Copy, Debug)]
struct QueuedCmd {
    seq: u64,
    cmd: Cmd,
}

/// Keep the last value per field, at the slot of its *first* occurrence.
///
/// 契约：同名命令只留最后一个值，但它落在**第一次出现**的位置上，所以不同
/// 字段之间的先后顺序可能因此重排（`Activate(2), Dpi(2,1600), Activate(3)`
/// 会变成 `Activate(3), Dpi(2,1600)`）。这是安全的，前提是每条命令都实现为
/// "对独立字段的绝对写入"——执行合批结果与逐条执行整个队列，最终状态一致。
/// 驱动若要引入有先后依赖的命令序列，必须先改这里（或改为不在队列里合并）。
///
/// 返回被替代命令的结果：它们也必须有一条明确反馈，界面不能一直等。
fn coalesce_tagged(cmds: &mut Vec<QueuedCmd>) -> Vec<(u64, CmdOutcome)> {
    let mut out: Vec<QueuedCmd> = Vec::with_capacity(cmds.len());
    let mut superseded = Vec::new();
    for cmd in cmds.drain(..) {
        match out
            .iter_mut()
            .find(|queued| queued.cmd.same_field(&cmd.cmd))
        {
            Some(slot) => {
                superseded.push((slot.seq, CmdOutcome::Superseded));
                *slot = cmd;
            }
            None => out.push(cmd),
        }
    }
    *cmds = out;
    superseded
}

enum DeviceMsg {
    /// 一次可信的全量读取。`settled` 是读取时已经结算到的命令序号：
    /// 小于界面最新命令的快照不能覆盖乐观编辑。
    Snapshot {
        snap: Snapshot,
        settled: u64,
    },
    Battery(u8),
    Link(Link),
    Sync(SyncState),
    Write {
        pending_confirm: bool,
        unconfirmed: bool,
        /// 未确认后的实际配置是否已经回读完成。
        reread: bool,
    },
    Results(Vec<(u64, CmdOutcome)>),
}

pub struct Entry {
    pub info: DeviceInfo,
    pub state: DeviceState,
    /// 打开设备用的 HID path。重插后 container id 不变但 path 通常变化，
    /// 需要靠它发现旧 worker 已失效。
    path: Option<Vec<u16>>,
    /// 协议适配器规格。采集线程崩掉后要原样重建，所以和 path 一起存着。
    spec: Option<DriverSpec>,
    /// 已发送命令的最大序号。读取快照时用它判断快照是否早于用户的编辑。
    sent: u64,
    /// 已发出、还没拿到最终结果的命令。全部结算前界面保持“写入中”。
    unacked: BTreeSet<u64>,
    /// 自动重建次数与最后一次重建时间，见 `restart_worker`。
    restarts: u8,
    last_restart: Option<Instant>,
    /// 采集线程正在执行一次可能写 EEPROM 的调用；退出时据此决定多等多久。
    busy: Option<Arc<AtomicUsize>>,
    /// 该设备自己的读取策略。配置页只看当前设备，不能让别的设备跟着
    /// 4 秒一次地唤醒、反复读 EEPROM。
    read_mode: Arc<AtomicU8>,
    tx: Option<Sender<QueuedCmd>>,
    rx: Option<Receiver<DeviceMsg>>,
    /// 采集线程句柄。退出时先关通道再 join，避免把正在写的 EEPROM 扇区
    /// 截断在 commit 之前。
    join: Option<std::thread::JoinHandle<()>>,
    /// 被替换时置位：旧线程退出前不再排空队列，避免和新线程同时写设备。
    abort: Option<Arc<AtomicBool>>,
    /// 旧线程还没退出，暂缓启动新 worker；由 `DeviceManager::reap_retired`
    /// 在线程结束后接续。
    needs_start: bool,
    /// 采集线程崩溃时留下的“命令结果未知”提示。线程重新创建成功还不算
    /// 重连完成；收到第一份成功快照后再追加“已重新连接并重读配置”。
    reconnect_note: Option<String>,
}

impl Entry {
    /// 绑定接收器的初始值属于配对鼠标，不能沿用接收器级缓存。
    pub(crate) fn is_receiver_bound(&self) -> bool {
        matches!(
            self.spec.map(|spec| spec.protocol.layout()),
            Some(driver::Layout::HidppRuntime(layout)) if layout.wireless_pid.is_some()
        )
    }
}

/// 已被替换、等待退出的采集线程。
///
/// `JoinHandle` 不能直接丢弃：丢弃等于分离线程，旧线程可能在退出排空阶段
/// 继续写 EEPROM，而新线程已经打开同一路径。这里保留句柄，等它结束后再
/// 启动新 worker。
struct RetiredWorker {
    id: DeviceId,
    /// 旧线程打开过的 HID 路径。设备 id 来自 container id，枚举时可能回退成
    /// 父节点 id，同一个物理接口会因此换一个 id；路径不会变，两个线索都要留。
    path: Option<Vec<u16>>,
    join: std::thread::JoinHandle<()>,
    /// 旧线程仍持有的写入计数。退出统计必须把它算进去，否则正在写
    /// EEPROM 的被替换线程会被当成空闲，只等 1.5 秒就结束进程。
    busy: Option<Arc<AtomicUsize>>,
    /// 进入回收队列的时刻，用于给“旧线程迟迟不退”一个明确的用户提示。
    since: Instant,
    warned: bool,
}

type WorkerParts = (
    Sender<QueuedCmd>,
    Receiver<DeviceMsg>,
    std::thread::JoinHandle<()>,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
);

/// Take everything that is already queued, so a burst of edits is applied as
/// one batch instead of being interleaved with read-backs of older state.
///
/// `Disconnected` 只表示队列已取空且发送端不在了；已经取出的命令仍要执行
/// 完再退出，否则"调完参数立刻退出"会丢掉最后一批修改。退出在 `Disconnected`
/// 之后的排空阶段完成（见 `run_worker` 的 `Draining` 分支）。
fn drain_queue(rx: &Receiver<QueuedCmd>, first: Option<QueuedCmd>) -> Vec<QueuedCmd> {
    let mut cmds = Vec::new();
    if let Some(c) = first {
        cmds.push(c);
    }
    while let Ok(c) = rx.try_recv() {
        cmds.push(c);
    }
    cmds
}

/// 相当于"d 之前"的时刻；系统刚开机单调钟不足 d 时退化为现在，只会推迟
/// 一个轮询周期，避免直接相减在理论上 panic。
fn ago(d: Duration) -> Instant {
    Instant::now().checked_sub(d).unwrap_or_else(Instant::now)
}

/// 同一条后台错误只记一次日志。
///
/// 鼠标休眠时 `battery()` 返回 Err 是常态，而电量是 20 秒一轮的后台轮询：
/// 照直记一晚就是几千条，1 MB 的滚动日志会被这些噪音冲掉，真正的现场反而
/// 没了。返回值表示"这条内容和上次不同，需要写日志"。
fn is_new_error(last: &mut Option<String>, msg: &str) -> bool {
    if last.as_deref() == Some(msg) {
        return false;
    }
    *last = Some(msg.to_string());
    true
}

/// 采集线程"正在做可能写 EEPROM 的调用"的计数，归零才算空闲。
///
/// 必须是计数而不是布尔量：退出排空期间外层守卫一直举着它，内层单次
/// 调用的守卫结束时直接清零，会让 `shutdown` 把仍在排空的线程当成空闲，
/// 把 6 秒宽限缩短到 1.5 秒。
struct BusyGuard(Arc<AtomicUsize>);

impl BusyGuard {
    fn new(flag: &Arc<AtomicUsize>) -> Self {
        flag.fetch_add(1, Ordering::Relaxed);
        Self(flag.clone())
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 起一个采集线程并返回它与主线程之间的两条通道（外加句柄，退出时好收尾）。
///
/// 线程创建失败不再 panic：热插拔高峰或安全软件拦截时，整个界面崩溃的
/// 代价远大于这台设备暂时不可用。
fn spawn_worker(
    spec: DriverSpec,
    path: Vec<u16>,
    read_mode: Arc<AtomicU8>,
    ctx: egui::Context,
) -> Result<WorkerParts, String> {
    let (tx, rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    let busy = Arc::new(AtomicUsize::new(0));
    let abort = Arc::new(AtomicBool::new(false));
    let worker_busy = busy.clone();
    let worker_abort = abort.clone();
    let handle = std::thread::Builder::new()
        .name(format!("{}-worker", spec.protocol.name()))
        .spawn(move || {
            real_worker(
                path,
                spec,
                rx,
                msg_tx,
                ctx,
                read_mode,
                worker_busy,
                worker_abort,
            )
        })
        .map_err(|e| format!("启动设备采集线程失败：{e}"))?;
    Ok((tx, msg_rx, handle, busy, abort))
}

/// 给条目起一个新的采集线程，并把界面状态切回"连接中"。只读设备没有
/// 驱动规格，直接跳过。
fn start_worker(entry: &mut Entry, ctx: &egui::Context, read_mode: &Arc<AtomicU8>) {
    let (Some(spec), Some(path)) = (entry.spec, entry.path.clone()) else {
        return;
    };
    // 能走到重建说明旧线程已结束（消息通道断开）或正在被回收。只回收已
    // 完成的句柄，未完成的由 manager 的 retired 队列负责，绝不在这里等。
    if let Some(old) = entry.join.take() {
        if old.is_finished() {
            let _ = old.join();
        }
    }
    let (tx, rx, join, busy, abort) = match spawn_worker(spec, path, read_mode.clone(), ctx.clone())
    {
        Ok(parts) => parts,
        Err(e) => {
            crate::log::line("WARN", &e);
            entry.tx = None;
            entry.rx = None;
            entry.busy = None;
            entry.abort = None;
            entry.needs_start = false;
            entry.state.snap = None;
            entry.state.link = Link::Offline(e);
            entry.state.writing = false;
            entry.state.pending_confirm = false;
            entry.state.write_unconfirmed = false;
            entry.state.sync = SyncState::default();
            return;
        }
    };
    entry.tx = Some(tx);
    entry.rx = Some(rx);
    entry.join = Some(join);
    entry.busy = Some(busy);
    entry.abort = Some(abort);
    entry.needs_start = false;
    entry.sent = 0;
    entry.unacked.clear();
    entry.state.snap = None;
    entry.state.editor = EditorState::default();
    entry.state.link = Link::Connecting;
    entry.state.synced = None;
    entry.state.writing = false;
    entry.state.pending_confirm = false;
    entry.state.write_unconfirmed = false;
    entry.state.sync = SyncState::default();
    // 旧连接的失败提示不属于新连接：留着会让用户以为刚重连就写失败了。
    entry.state.last_error = None;
}

/// 采集线程崩溃后的自愈：先把状态摊给用户，再重建一个（有限次）。
///
/// 之前这里只是 `break`，于是线程 panic 之后条目永远停在 `Connecting`：
/// 没有错误、不会重连、`scan()` 又因为 path 没变而保留它，只能靠重插设备。
fn restart_worker(entry: &mut Entry, ctx: &egui::Context, read_mode: &Arc<AtomicU8>) {
    entry.tx = None;
    entry.rx = None;
    // 消息通道断开说明线程已经结束，join 只会立即返回。句柄不能直接丢，
    // 否则这个线程永远没人回收。
    if let Some(old) = entry.join.take() {
        let _ = old.join();
    }
    entry.abort = None;
    if entry.spec.is_none() || entry.path.is_none() {
        return;
    }
    // 同一帧坏数据会让新线程立刻再崩一次，所以按 60 秒窗口计数，别打转。
    let recent = entry
        .last_restart
        .is_some_and(|t| t.elapsed() < Duration::from_secs(60));
    entry.restarts = if recent {
        entry.restarts.saturating_add(1)
    } else {
        1
    };
    entry.last_restart = Some(Instant::now());
    crate::log::line(
        "WARN",
        &format!(
            "{} {} 的采集线程异常退出（60 秒内第 {} 次）",
            entry.info.brand, entry.info.model, entry.restarts
        ),
    );
    // 崩溃时还挂着的命令永远不会再有结果了。新连接不能继承旧的失败提示，
    // 但也不能假装它们成功了：结算数量要如实告诉用户，尤其是写入途中崩掉
    // 的那批——设备有没有落盘是未知的。
    let dropped = entry.unacked.len();
    let note = (dropped > 0).then(|| format!("采集线程异常退出，{dropped} 条命令结果未知"));
    if entry.restarts > MAX_RESTARTS {
        entry.state.link =
            Link::Offline("设备读取线程反复异常退出，请重新扫描或重插设备".to_string());
        entry.state.snap = None;
        entry.state.writing = false;
        entry.state.pending_confirm = false;
        entry.state.write_unconfirmed = false;
        entry.state.sync = SyncState::default();
        entry.state.last_error = note;
        entry.reconnect_note = None;
        entry.unacked.clear();
        entry.needs_start = false;
        return;
    }
    start_worker(entry, ctx, read_mode);
    // `start_worker` 会清掉 `last_error`（旧连接的错误不该压着新连接），
    // 所以这条提示必须放在它之后。线程创建成功只说明线程起来了，打开设备
    // 和读取仍可能失败；“已重新连接”要等第一份成功快照，见 `poll`。
    entry.reconnect_note = if entry.tx.is_some() {
        note.clone()
    } else {
        None
    };
    entry.state.last_error = note;
    ctx.request_repaint();
}

// 这些参数就是采集线程的全部状态；打包成结构体只会把同一组字段搬来搬去。
#[allow(clippy::too_many_arguments)]
fn real_worker(
    path: Vec<u16>,
    spec: DriverSpec,
    rx: Receiver<QueuedCmd>,
    tx: Sender<DeviceMsg>,
    ctx: egui::Context,
    read_mode: Arc<AtomicU8>,
    busy: Arc<AtomicUsize>,
    abort: Arc<AtomicBool>,
) {
    run_worker(
        move || driver::open(spec, &path),
        rx,
        tx,
        ctx,
        read_mode,
        busy,
        abort,
    );
}

/// 周期读取、失败退避与写后确认的期限。
///
/// 所有时间都从“上一次请求结束”起算。快速恢复预算用完后不再密集重试，
/// 但仍保持在线：只有句柄失效或扫描确认设备移除才进入离线。
#[derive(Clone, Copy, Debug)]
struct SyncSchedule {
    last_ok: Option<Instant>,
    retries: u8,
    budget_until: Option<Instant>,
    slow: bool,
    not_before: Instant,
}

impl SyncSchedule {
    fn new(now: Instant) -> Self {
        Self {
            last_ok: None,
            retries: 0,
            budget_until: None,
            slow: false,
            not_before: now,
        }
    }

    /// 是否该发起一次全量读。刷新和“还没有快照”都不能绕过退避期限。
    fn due(&self, now: Instant, mode: ReadMode, force: bool, no_snap: bool) -> bool {
        if now < self.not_before {
            return false;
        }
        // 失败后的重试不依赖页面的周期策略：浮窗模式没有周期全量读，
        // 也要把尚未恢复的配置读回来。
        if self.retries > 0 || force || no_snap {
            return true;
        }
        match self.last_ok {
            Some(at) => mode
                .full_every()
                .is_some_and(|every| now.saturating_duration_since(at) >= every),
            None => true,
        }
    }

    fn ok(&mut self, now: Instant) {
        self.last_ok = Some(now);
        self.retries = 0;
        self.budget_until = None;
        self.slow = false;
        self.not_before = now;
    }

    /// 记录一次读取失败。返回 true 表示快速恢复预算已耗尽，配置应标记过期。
    fn failed(&mut self, now: Instant, mode: ReadMode) -> bool {
        self.retries = self.retries.saturating_add(1);
        let budget = *self.budget_until.get_or_insert(now + RECOVERY_BUDGET);
        let backoff = READ_RETRY
            .get(self.retries.saturating_sub(1) as usize)
            .copied();
        match backoff {
            Some(delay) if now + delay <= budget => self.not_before = now + delay,
            _ => {
                self.slow = true;
                self.not_before = now + slow_every(mode);
            }
        }
        self.slow
    }

    /// 写后确认成功：周期读取从此刻重新起算。
    fn defer(&mut self, now: Instant) {
        self.ok(now);
    }

    /// 故障纠正：允许尽快重读，但仍要等驱动的通信保护间隔。
    fn expedite(&mut self, now: Instant) {
        self.not_before = now;
    }

    /// 下一次读取任务的期限；`None` 表示当前模式没有周期全量读。
    ///
    /// 不能用 `not_before` 代替：成功读取后它等于“现在”，把它当唤醒期限
    /// 会让采集线程在下一个周期前空转。
    fn next_due(&self, mode: ReadMode) -> Option<Instant> {
        if self.retries > 0 || self.last_ok.is_none() {
            return Some(self.not_before);
        }
        match (self.last_ok, mode.full_every()) {
            (Some(last), Some(every)) => Some((last + every).max(self.not_before)),
            _ => None,
        }
    }
}

fn slow_every(mode: ReadMode) -> Duration {
    if mode == ReadMode::Full {
        SLOW_FULL
    } else {
        SLOW_SUMMARY
    }
}

/// 电量心跳的稳态间隔：读数连续不变时退避，变化时重置回 20s。
fn battery_every(unchanged: u8) -> Duration {
    if unchanged >= BATTERY_SLOW_AFTER {
        BATTERY_SLOW_EVERY
    } else {
        BATTERY_EVERY
    }
}

/// 按读取模式选择电量心跳间隔：配置页保持 20s（用户正在看），其余模式
/// 允许按读数稳定性退避。
fn battery_interval(mode: ReadMode, unchanged: u8) -> Duration {
    if mode == ReadMode::Full {
        BATTERY_EVERY
    } else {
        battery_every(unchanged)
    }
}

/// 读取快照时已经结算到的命令序号。
///
/// 只要还有一条命令没结算，快照就停在它之前，避免旧值覆盖用户的乐观编辑。
fn settled_through(unresolved: &BTreeSet<u64>, max_seen: u64) -> u64 {
    unresolved
        .iter()
        .next()
        .map_or(max_seen, |seq| seq.saturating_sub(1))
}

fn emit(tx: &Sender<DeviceMsg>, ctx: &egui::Context, msg: DeviceMsg) {
    let _ = tx.send(msg);
    ctx.request_repaint();
}

/// 发送命令结果。`AwaitingConfirm` 只是阶段反馈，不算结算。
fn resolve(
    tx: &Sender<DeviceMsg>,
    ctx: &egui::Context,
    unresolved: &mut BTreeSet<u64>,
    results: Vec<(u64, CmdOutcome)>,
) {
    if results.is_empty() {
        return;
    }
    for (seq, outcome) in &results {
        if !matches!(outcome, CmdOutcome::AwaitingConfirm) {
            unresolved.remove(seq);
        }
    }
    emit(tx, ctx, DeviceMsg::Results(results));
}

/// 采集线程与界面之间的通道、设备读写计数和替换标志。
struct WorkerIo {
    rx: Receiver<QueuedCmd>,
    tx: Sender<DeviceMsg>,
    ctx: egui::Context,
    read_mode: Arc<AtomicU8>,
    busy: Arc<AtomicUsize>,
    abort: Arc<AtomicBool>,
}

/// 当前链路与最近一次打开设备的结果。
struct ConnectionState {
    /// 当前是否有打开的驱动；驱动对象本身放在 `Worker::run` 的局部槽里，
    /// 避免设备借用横跨整轮循环。
    connected: bool,
    link: Link,
    last_open: Instant,
    last_open_error: Option<String>,
}

/// 全量读、电量轮询与通信保护期的调度状态。
struct ReadState {
    schedule: SyncSchedule,
    next_battery: Instant,
    guard: Instant,
    last_battery_error: Option<String>,
    /// 上一次成功读到的电量；用来判断读数是否连续不变。
    last_battery: Option<u8>,
    /// 连续不变次数；读数变化时清零。
    battery_unchanged: u8,
    sync_error: Option<String>,
    stale: bool,
    force_read: bool,
    manual_refresh: bool,
}

/// 写后确认的显式阶段。`AwaitingConfirm` / `Correcting` 都带下次重试时刻、
/// 起算点和已重试次数，分别对应“已提交待确认”和“结果未知、只能回读纠正”。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WritePhase {
    #[default]
    Idle,
    AwaitingConfirm {
        retry_at: Instant,
        started: Instant,
        attempts: u8,
    },
    Correcting {
        retry_at: Instant,
        started: Instant,
        attempts: u8,
    },
}

impl WritePhase {
    fn is_idle(self) -> bool {
        matches!(self, WritePhase::Idle)
    }

    fn retry_at(self) -> Option<Instant> {
        match self {
            WritePhase::Idle => None,
            WritePhase::AwaitingConfirm { retry_at, .. }
            | WritePhase::Correcting { retry_at, .. } => Some(retry_at),
        }
    }

    fn is_correcting(self) -> bool {
        matches!(self, WritePhase::Correcting { .. })
    }

    fn started(self) -> Instant {
        match self {
            WritePhase::AwaitingConfirm { started, .. }
            | WritePhase::Correcting { started, .. } => started,
            // 确认块内先排除 Idle 才会读起点，这里的兜底不会被业务路径使用。
            WritePhase::Idle => Instant::now(),
        }
    }

    fn attempts(self) -> u8 {
        match self {
            WritePhase::AwaitingConfirm { attempts, .. }
            | WritePhase::Correcting { attempts, .. } => attempts,
            WritePhase::Idle => 0,
        }
    }
}

/// 待写命令、写后确认与读改写基准。
struct WritePipeline {
    pending: Vec<QueuedCmd>,
    /// 队列里最早那条命令进队的时刻。写入被挡住（配置过期/基准不可信/还没
    /// 快照）时用它判断该不该放弃等待，见 `WRITE_STALL`。
    pending_since: Option<Instant>,
    awaiting: Vec<QueuedCmd>,
    phase: WritePhase,
    /// 读改写基准是否可信。写后未确认、确认读取又失败时必须先重新读回
    /// 实际配置，之后才允许执行后续写入。
    baseline_dirty: bool,
    /// 写入结果是否尚未确认（界面据此显示“写入未确认”）。
    unconfirmed: bool,
    /// 未确认后是否已经成功回读设备实际配置。
    reread: bool,
}

/// 已发出但还没拿到最终结果的命令序号。
struct CommandTracker {
    unresolved: BTreeSet<u64>,
    max_seen: u64,
}

/// 采集线程的生命周期：运行中，或通道关闭后的退出排空。
enum Lifecycle {
    Running,
    Draining {
        deadline: Instant,
        /// 排空期间一直举着 busy（仅作存活载体，不参与读取），shutdown 才会
        /// 按“正在写”给足宽限期。
        #[allow(dead_code)]
        exit_busy: Option<BusyGuard>,
    },
}

impl Lifecycle {
    fn is_draining(&self) -> bool {
        matches!(self, Lifecycle::Draining { .. })
    }
}

/// 采集循环在当前时刻该做什么。只决定何时唤醒，不改变各分支的执行逻辑。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextAction {
    Stop,
    FinishShutdown,
    Open,
    Confirm,
    ApplyBatch,
    ReadSnapshot,
    ReadBattery,
    Wait(Duration),
}

/// 一台设备的采集线程。字段按职责分组，为后续把隐式状态收敛成显式状态机
/// 做准备；当前行为与分组前完全一致。
struct Worker<F> {
    open: F,
    io: WorkerIo,
    conn: ConnectionState,
    read: ReadState,
    write: WritePipeline,
    cmds: CommandTracker,
    lifecycle: Lifecycle,
}

/// 采集线程主体。驱动由 `open` 提供，测试可以注入假实现验证超时、写入失败
/// 和退出落盘，不必接真机。
fn run_worker<F>(
    open: F,
    rx: Receiver<QueuedCmd>,
    tx: Sender<DeviceMsg>,
    ctx: egui::Context,
    read_mode: Arc<AtomicU8>,
    busy: Arc<AtomicUsize>,
    abort: Arc<AtomicBool>,
) where
    F: FnMut() -> Result<Box<dyn Driver>, String>,
{
    let mut worker = Worker {
        open,
        io: WorkerIo {
            rx,
            tx,
            ctx,
            read_mode,
            busy,
            abort,
        },
        conn: ConnectionState {
            connected: false,
            link: Link::Connecting,
            last_open: ago(RETRY_EVERY),
            last_open_error: None,
        },
        read: ReadState {
            schedule: SyncSchedule::new(Instant::now()),
            next_battery: Instant::now(),
            guard: Instant::now(),
            last_battery_error: None,
            last_battery: None,
            battery_unchanged: 0,
            sync_error: None,
            stale: false,
            force_read: false,
            manual_refresh: false,
        },
        write: WritePipeline {
            pending: Vec::new(),
            pending_since: None,
            awaiting: Vec::new(),
            phase: WritePhase::Idle,
            baseline_dirty: false,
            unconfirmed: false,
            reread: false,
        },
        cmds: CommandTracker {
            unresolved: BTreeSet::new(),
            max_seen: 0,
        },
        lifecycle: Lifecycle::Running,
    };
    worker.run();
}

impl<F> Worker<F>
where
    F: FnMut() -> Result<Box<dyn Driver>, String>,
{
    /// 上报写入阶段。文案字段固定只有这两项，集中在这里避免各处拼装。
    fn emit_write(&self, pending_confirm: bool, unconfirmed: bool) {
        emit(
            &self.io.tx,
            &self.io.ctx,
            DeviceMsg::Write {
                pending_confirm,
                unconfirmed,
                reread: self.write.reread,
            },
        );
    }

    /// 上报快照。结算序号必须在调用时按当前 `unresolved` 计算，调用点不能
    /// 提前算好再传入，否则两处口径会分叉。
    fn emit_snapshot(&self, snap: Snapshot) {
        let settled = settled_through(&self.cmds.unresolved, self.cmds.max_seen);
        emit(
            &self.io.tx,
            &self.io.ctx,
            DeviceMsg::Snapshot { snap, settled },
        );
    }

    /// 只读当前状态，选出下一步动作；不产生任何副作用。
    fn next_action(&self, now: Instant, mode: ReadMode, has_snap: bool) -> NextAction {
        if self.io.abort.load(Ordering::Relaxed) {
            return NextAction::Stop;
        }
        if let Lifecycle::Draining { deadline, .. } = self.lifecycle {
            let blocked = !has_snap || self.read.stale || self.write.baseline_dirty;
            let done = self.write.pending.is_empty() && self.write.phase.is_idle();
            if !self.conn.connected
                || done
                || now >= deadline
                || (blocked && self.write.phase.is_idle())
            {
                return NextAction::FinishShutdown;
            }
            let mut wait = deadline - now;
            if let Some(at) = self.write.phase.retry_at() {
                wait = wait.min(at.saturating_duration_since(now));
            }
            wait = wait.min(self.read.guard.saturating_duration_since(now));
            return NextAction::Wait(wait);
        }

        let idle = Duration::from_millis(mode.wait_ms());
        if !self.conn.connected {
            let at = self.conn.last_open + RETRY_EVERY;
            if now >= at {
                return NextAction::Open;
            }
            return NextAction::Wait((at - now).min(idle));
        }

        let guard_ok = now >= self.read.guard;
        if let Some(at) = self.write.phase.retry_at() {
            if at <= now && guard_ok {
                return NextAction::Confirm;
            }
            let wait = if at > now {
                at - now
            } else {
                self.read.guard - now
            };
            return NextAction::Wait(wait.min(idle));
        }

        if !self.write.pending.is_empty()
            && has_snap
            && !self.read.stale
            && !self.write.baseline_dirty
            && guard_ok
        {
            return NextAction::ApplyBatch;
        }

        let mut wait = idle;
        if self.read.schedule.due(
            now,
            mode,
            self.read.force_read || self.read.stale,
            !has_snap,
        ) {
            if guard_ok {
                return NextAction::ReadSnapshot;
            }
            wait = wait.min(self.read.guard - now);
        } else if let Some(at) = self.read.schedule.next_due(mode) {
            wait = wait.min(at.saturating_duration_since(now));
        }

        // 确认/写入期间已在上面提前返回，这里只排电量轮询。
        if now >= self.read.next_battery {
            if guard_ok {
                return NextAction::ReadBattery;
            }
            wait = wait.min(self.read.guard - now);
        } else {
            wait = wait.min(self.read.next_battery - now);
        }

        NextAction::Wait(wait)
    }

    /// 退出排空收尾：结算未写入命令、标记未确认批次并 flush。
    /// 调用方负责在返回后退出循环。
    fn finish_shutdown(&mut self, dev: &mut Option<Box<dyn Driver>>, has_snap: bool) {
        // 通道已关，不会有新命令：pending 里可能还有被通信保护期挡住的
        // 修改，直接退出会静默丢掉。这里继续遵守保护期写完并确认，再
        // flush；预算耗尽或基准不可信时结算成“未写入”，不无限拖住退出。
        let reason = if self.read.stale {
            "设备配置同步异常，命令未写入"
        } else if !has_snap {
            "还没读到设备配置，命令未写入"
        } else {
            "上一批写入尚未结算，命令未写入"
        };
        let batch = std::mem::take(&mut self.write.pending);
        if !batch.is_empty() {
            crate::log::line(
                "WARN",
                &format!("退出前放弃写入：{reason}（{} 条命令）", batch.len()),
            );
        }
        let results = batch
            .iter()
            .map(|q| (q.seq, CmdOutcome::Unavailable(reason.to_string())))
            .collect();
        resolve(
            &self.io.tx,
            &self.io.ctx,
            &mut self.cmds.unresolved,
            results,
        );
        let batch = std::mem::take(&mut self.write.awaiting);
        let results = batch
            .iter()
            .map(|q| {
                (
                    q.seq,
                    CmdOutcome::Unconfirmed("退出前未能确认写入结果".into()),
                )
            })
            .collect();
        resolve(
            &self.io.tx,
            &self.io.ctx,
            &mut self.cmds.unresolved,
            results,
        );
        if let Some(d) = dev.as_mut() {
            if let Err(e) = d.flush() {
                crate::log::line("WARN", &format!("退出前保存设备配置失败：{e}"));
            }
        }
    }

    /// 处理一次写后确认的结果。只有驱动句柄失效（`link_alive` 为假）时返回
    /// 断开原因，其余分支就地结算并返回 `None`。
    fn handle_confirm_result(
        &mut self,
        d: &mut dyn Driver,
        target: &mut Snapshot,
        phase: WritePhase,
        correcting: bool,
        now: Instant,
    ) -> Option<String> {
        let _busy = BusyGuard::new(&self.io.busy);
        let result = d.confirm(target);
        drop(_busy);
        if let Some(t) = d.next_io_at() {
            self.read.guard = self.read.guard.max(t);
        }
        // 提交结果本来就未确认时，即使回读到了目标值，也只能说明
        // 当前配置是什么，不能据此宣称已经持久化。
        let result = match result {
            Ok(ConfirmResult::Verified) if correcting => Ok(ConfirmResult::ReadOnly),
            other => other,
        };
        match result {
            Ok(ConfirmResult::Verified) => {
                let batch = std::mem::take(&mut self.write.awaiting);
                let recovered = self.write.unconfirmed;
                self.write.unconfirmed = false;
                self.write.reread = false;
                self.write.baseline_dirty = false;
                // 这次读取已经刷新了 `snap`，第 3 步不必再读一遍。
                self.read.force_read = false;
                self.read.schedule.defer(Instant::now());
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Confirmed))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.emit_write(false, false);
                self.emit_snapshot(target.clone());
                if recovered {
                    crate::log::line(
                        "INFO",
                        &format!("设备写入确认恢复（{} 条命令）", batch.len()),
                    );
                }
                None
            }
            Ok(ConfirmResult::ReadOnly) => {
                // 驱动没有待确认的提交目标：这次只刷新了设备实际值，
                // 不能宣称持久化。若确实还有一批命令在等确认，必须
                // 给它们一个明确结果，否则这些 seq 会永久留在
                // `unresolved` 里，`settled_through` 从此停在它们之前，
                // 之后所有快照都会被判成过期、配置页冻结在乐观值。
                let batch = std::mem::take(&mut self.write.awaiting);
                let reason = "设备未返回本次写入的确认目标";
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Unconfirmed(reason.into())))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                if !batch.is_empty() {
                    self.write.unconfirmed = true;
                }
                // 这次 confirm 已经成功回读了设备实际配置。
                if self.write.unconfirmed {
                    self.write.reread = true;
                }
                // 没有待确认目标时保持原值：correcting 路径本来就为
                // true，而一次普通只读刷新不该凭空标成「写入未确认」。
                self.write.baseline_dirty = false;
                self.read.force_read = false;
                self.read.schedule.defer(Instant::now());
                self.emit_write(false, self.write.unconfirmed);
                self.emit_snapshot(target.clone());
                None
            }
            Ok(ConfirmResult::Mismatch(m)) => {
                let batch = std::mem::take(&mut self.write.awaiting);
                self.write.unconfirmed = false;
                self.write.reread = false;
                self.write.baseline_dirty = false;
                self.read.force_read = false;
                self.read.schedule.defer(Instant::now());
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Failed(m.clone())))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.emit_write(false, false);
                self.emit_snapshot(target.clone());
                None
            }
            Err(e) => {
                if !d.link_alive() {
                    Some(e)
                } else if now.saturating_duration_since(phase.started()) >= RECOVERY_BUDGET
                    || phase.attempts() as usize >= CONFIRM_RETRY.len()
                {
                    // 只能继续读，不能重放写入。
                    if !correcting {
                        let batch = std::mem::take(&mut self.write.awaiting);
                        let results = batch
                            .iter()
                            .map(|q| (q.seq, CmdOutcome::Unconfirmed(e.clone())))
                            .collect();
                        resolve(
                            &self.io.tx,
                            &self.io.ctx,
                            &mut self.cmds.unresolved,
                            results,
                        );
                    }
                    self.write.unconfirmed = true;
                    self.write.reread = false;
                    // 只能先读回实际配置，之后才允许新的读改写。
                    self.write.baseline_dirty = true;
                    self.read.force_read = true;
                    self.read.schedule.expedite(Instant::now());
                    self.emit_write(false, true);
                    crate::log::line("WARN", &format!("写入已提交但确认读取失败：{e}"));
                    None
                } else {
                    let attempts = phase.attempts();
                    let retry_at = Instant::now() + CONFIRM_RETRY[attempts as usize];
                    let started = phase.started();
                    self.write.phase = if correcting {
                        WritePhase::Correcting {
                            retry_at,
                            started,
                            attempts: attempts.saturating_add(1),
                        }
                    } else {
                        WritePhase::AwaitingConfirm {
                            retry_at,
                            started,
                            attempts: attempts.saturating_add(1),
                        }
                    };
                    None
                }
            }
        }
    }

    /// 执行一批待写命令，按驱动的写入结果结算并推进写入阶段。
    fn handle_write_batch(&mut self, d: &mut dyn Driver, target: &mut Snapshot) {
        let batch = std::mem::take(&mut self.write.pending);
        self.write.pending_since = None;
        let cmds: Vec<Cmd> = batch.iter().map(|q| q.cmd).collect();
        let _busy = BusyGuard::new(&self.io.busy);
        let outcome = d.apply_batch(&cmds, target);
        drop(_busy);
        if let Some(t) = d.next_io_at() {
            self.read.guard = self.read.guard.max(t);
        }
        match outcome {
            Ok(WriteOutcome::Unchanged) => {
                self.write.baseline_dirty = false;
                // 设备本来就是这个值：写入目标已经成立，之前那条
                // “未确认”可以收了（和 Confirmed 同一处理）。
                if self.write.unconfirmed {
                    self.write.unconfirmed = false;
                    self.write.reread = false;
                    self.emit_write(false, false);
                }
                self.read.schedule.defer(Instant::now());
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Unchanged))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
            }
            Ok(WriteOutcome::Confirmed) => {
                self.write.baseline_dirty = false;
                // 驱动已经回读确认，之前“未确认”的提示可以清了。
                if self.write.unconfirmed {
                    self.write.unconfirmed = false;
                    self.write.reread = false;
                    self.emit_write(false, false);
                }
                self.read.schedule.defer(Instant::now());
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Confirmed))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.emit_snapshot(target.clone());
            }
            Ok(WriteOutcome::Committed) => {
                // 提交之后、确认之前，基准值不能再拿来做下一次读改写。
                self.write.baseline_dirty = true;
                let at = d.next_io_at().unwrap_or_else(Instant::now);
                self.write.phase = WritePhase::AwaitingConfirm {
                    retry_at: at,
                    started: Instant::now(),
                    attempts: 0,
                };
                self.write.awaiting = batch;
                let results = self
                    .write
                    .awaiting
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::AwaitingConfirm))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.emit_write(true, self.write.unconfirmed);
            }
            Err(WriteError::Rejected(m)) => {
                // 参数被拒绝、尚未写入：失败是明确的，立刻安排一次
                // 只读把界面上的乐观值纠正回来。
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Failed(m.clone())))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.write.baseline_dirty = false;
                self.read.force_read = true;
                self.read.schedule.expedite(Instant::now());
                crate::log::line("WARN", &format!("设备拒绝写入：{m}"));
            }
            Err(WriteError::Unconfirmed(m)) => {
                // 是否落盘未知：不重放，只读实际配置。命令结果明确
                // 标记为“未确认”，不能宣称持久化成功。
                let results = batch
                    .iter()
                    .map(|q| (q.seq, CmdOutcome::Unconfirmed(m.clone())))
                    .collect();
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    results,
                );
                self.write.unconfirmed = true;
                self.write.reread = false;
                self.write.baseline_dirty = true;
                self.write.phase = WritePhase::Correcting {
                    retry_at: Instant::now() + CONFIRM_RETRY[0],
                    started: Instant::now(),
                    attempts: 1,
                };
                self.read.force_read = true;
                self.emit_write(false, true);
                crate::log::line("WARN", &format!("写入结果未确认：{m}"));
            }
        }
    }

    /// 执行一次全量读，刷新快照、同步状态与链路提示。
    /// 只有句柄失效时返回断开原因。
    fn handle_read_snapshot(
        &mut self,
        d: &mut dyn Driver,
        snap: &mut Option<Snapshot>,
        mode: ReadMode,
    ) -> Option<String> {
        let _busy = BusyGuard::new(&self.io.busy);
        let result = d.snapshot();
        drop(_busy);
        if let Some(t) = d.next_io_at() {
            self.read.guard = self.read.guard.max(t);
        }
        match result {
            Ok(s) => {
                *snap = Some(s.clone());
                self.read.schedule.ok(Instant::now());
                self.read.force_read = false;
                self.write.baseline_dirty = false;
                self.write.phase = WritePhase::Idle;
                // 手动刷新是显式操作：成功读到实际值后清掉旧的
                // “写入结果未确认”，但不会把它伪装成写入成功。
                if self.read.manual_refresh && self.write.unconfirmed {
                    self.write.unconfirmed = false;
                    self.write.reread = false;
                    self.emit_write(false, false);
                }
                self.read.manual_refresh = false;
                // 未确认后的强制回读成功：界面可以从“正在读取”切到“已读取”。
                // 不清 `unconfirmed`：读到当前值不等于写入已经持久化。
                if self.write.unconfirmed && !self.write.reread {
                    self.write.reread = true;
                    self.emit_write(false, true);
                }
                let was_stale = self.read.stale;
                self.read.stale = false;
                let had_error = self.read.sync_error.take().is_some();
                if had_error || was_stale {
                    crate::log::line("INFO", "设备配置同步已恢复");
                    emit(
                        &self.io.tx,
                        &self.io.ctx,
                        DeviceMsg::Sync(SyncState::default()),
                    );
                }
                if self.conn.link != Link::Online {
                    self.conn.link = Link::Online;
                    emit(
                        &self.io.tx,
                        &self.io.ctx,
                        DeviceMsg::Link(self.conn.link.clone()),
                    );
                }
                self.emit_snapshot(s);
                None
            }
            Err(e) => {
                if !d.link_alive() {
                    Some(e)
                } else {
                    let was_stale = self.read.stale;
                    self.read.stale = self.read.schedule.failed(Instant::now(), mode);
                    let new_error = is_new_error(&mut self.read.sync_error, &e);
                    if new_error {
                        crate::log::line(
                            "WARN",
                            &format!("读取设备配置失败（保持在线并重试）：{e}"),
                        );
                    }
                    if new_error || was_stale != self.read.stale {
                        emit(
                            &self.io.tx,
                            &self.io.ctx,
                            DeviceMsg::Sync(SyncState {
                                error: self.read.sync_error.clone(),
                                stale: self.read.stale,
                            }),
                        );
                    }
                    let next_link = if snap.is_some() {
                        Link::Online
                    } else {
                        Link::Connecting
                    };
                    if self.conn.link != next_link {
                        self.conn.link = next_link;
                        emit(
                            &self.io.tx,
                            &self.io.ctx,
                            DeviceMsg::Link(self.conn.link.clone()),
                        );
                    }
                    None
                }
            }
        }
    }

    /// 执行一次电量心跳；失败只记日志，句柄失效时返回断开原因。
    ///
    /// 非配置页把稳定读数退避到 60s，避免浮窗常驻时每 20s 唤醒无线设备；
    /// 配置页保持 20s，因为用户正在看电量。读数变化或手动刷新会重置退避。
    fn handle_battery(&mut self, d: &mut dyn Driver, mode: ReadMode) -> Option<String> {
        let _busy = BusyGuard::new(&self.io.busy);
        let result = d.battery();
        drop(_busy);
        if let Some(t) = d.next_io_at() {
            self.read.guard = self.read.guard.max(t);
        }
        match result {
            Ok(Some(b)) => {
                self.read.last_battery_error = None;
                if self.read.last_battery == Some(b) {
                    self.read.battery_unchanged = self.read.battery_unchanged.saturating_add(1);
                } else {
                    self.read.last_battery = Some(b);
                    self.read.battery_unchanged = 0;
                }
                let every = battery_interval(mode, self.read.battery_unchanged);
                self.read.next_battery = Instant::now() + every;
                emit(&self.io.tx, &self.io.ctx, DeviceMsg::Battery(b));
                None
            }
            Ok(None) => {
                self.read.last_battery_error = None;
                // 设备没有可读的电量：没必要每 20s 问一次。
                self.read.next_battery = Instant::now() + BATTERY_ABSENT_EVERY;
                None
            }
            Err(e) => {
                self.read.next_battery = Instant::now() + BATTERY_EVERY;
                if !d.link_alive() {
                    Some(e)
                } else if is_new_error(&mut self.read.last_battery_error, &e) {
                    crate::log::line("WARN", &format!("读取电量失败：{e}"));
                    None
                } else {
                    None
                }
            }
        }
    }

    fn run(&mut self) {
        // 驱动槽放在局部的意图：设备借用只活一轮循环，后续按阶段拆处理器时
        // 不会与 `&mut self` 互相牵制。
        let mut dev: Option<Box<dyn Driver>> = None;
        let mut snap: Option<Snapshot> = None;
        loop {
            // 条目已被替换：不再排空写入，尽快让出设备。正常退出不会走这条，
            // 它会带预算排空待写命令。
            if self.io.abort.load(Ordering::Relaxed) {
                break;
            }
            debug_assert_eq!(
                self.conn.connected,
                dev.is_some(),
                "connected 必须与驱动槽一致"
            );
            debug_assert!(
                !matches!(self.write.phase, WritePhase::AwaitingConfirm { .. })
                    || !self.write.awaiting.is_empty(),
                "AwaitingConfirm 必须保留待确认批次"
            );
            debug_assert!(
                !self.write.phase.is_correcting() || self.write.baseline_dirty,
                "Correcting 必须保持基准不可信"
            );
            debug_assert!(
                self.write.pending.is_empty() || self.write.pending_since.is_some(),
                "pending 非空必须有入队时间"
            );
            let mode = ReadMode::from_u8(self.io.read_mode.load(Ordering::Relaxed));
            let now = Instant::now();

            let first = if self.lifecycle.is_draining() {
                match self.next_action(now, mode, snap.is_some()) {
                    NextAction::FinishShutdown => {
                        self.finish_shutdown(&mut dev, snap.is_some());
                        break;
                    }
                    NextAction::Wait(wait) => {
                        std::thread::sleep(wait.max(Duration::from_millis(1)));
                        None
                    }
                    NextAction::Stop => break,
                    // 排空阶段只会出现 FinishShutdown / Wait；其余保守等一拍。
                    _ => {
                        std::thread::sleep(Duration::from_millis(1));
                        None
                    }
                }
            } else {
                // recv_timeout 跟着最近的任务期限缩短；浮窗的 900ms 空闲等待不能
                // 拖慢写后确认。
                let wait = match self.next_action(now, mode, snap.is_some()) {
                    NextAction::Stop => break,
                    NextAction::Wait(wait) => wait.max(Duration::from_millis(1)),
                    // 其余动作表示现在就该执行：用 1ms 超时让循环走到公共执行逻辑。
                    _ => Duration::from_millis(1),
                };

                match self.io.rx.recv_timeout(wait) {
                    Ok(c) => Some(c),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        // 队列已取空且界面不会再发命令：进入退出排空，把保护期里
                        // 的修改写完，再提交延迟落盘的档位。
                        self.lifecycle = Lifecycle::Draining {
                            deadline: Instant::now() + SHUTDOWN_DRAIN,
                            exit_busy: Some(BusyGuard::new(&self.io.busy)),
                        };
                        None
                    }
                }
            };

            // recv 刚被唤醒时也可能已经进入替换流程（通道关闭 + abort 置位）。
            if self.io.abort.load(Ordering::Relaxed) {
                break;
            }
            let incoming = drain_queue(&self.io.rx, first);
            for q in &incoming {
                self.cmds.max_seen = self.cmds.max_seen.max(q.seq);
                self.cmds.unresolved.insert(q.seq);
            }
            let mut writes = Vec::with_capacity(incoming.len());
            for q in incoming {
                if matches!(q.cmd, Cmd::Refresh) {
                    self.read.manual_refresh = true;
                    self.read.force_read = true;
                    // 手动/聚焦刷新也把电量心跳提前：用户此刻就在看，不能
                    // 让 60s 退避把电量留在旧值上。
                    self.read.next_battery = Instant::now();
                    resolve(
                        &self.io.tx,
                        &self.io.ctx,
                        &mut self.cmds.unresolved,
                        vec![(q.seq, CmdOutcome::Confirmed)],
                    );
                } else {
                    writes.push(q);
                }
            }
            if !writes.is_empty() {
                self.write.pending.extend(writes);
                if self.write.pending_since.is_none() {
                    self.write.pending_since = Some(Instant::now());
                }
                let superseded = coalesce_tagged(&mut self.write.pending);
                resolve(
                    &self.io.tx,
                    &self.io.ctx,
                    &mut self.cmds.unresolved,
                    superseded,
                );
            }

            if !self.lifecycle.is_draining()
                && dev.is_none()
                && self.conn.last_open.elapsed() >= RETRY_EVERY
            {
                self.conn.last_open = Instant::now();
                match (self.open)() {
                    Ok(d) => {
                        dev = Some(d);
                        self.conn.connected = true;
                        snap = None;
                        self.conn.link = Link::Connecting;
                        self.read.schedule = SyncSchedule::new(Instant::now());
                        self.read.next_battery = Instant::now();
                        self.read.guard = Instant::now();
                        self.conn.last_open_error = None;
                        self.read.last_battery_error = None;
                        self.read.last_battery = None;
                        self.read.battery_unchanged = 0;
                        self.read.sync_error = None;
                        self.read.stale = false;
                        self.read.force_read = false;
                        self.read.manual_refresh = false;
                        self.write.baseline_dirty = false;
                        self.write.phase = WritePhase::Idle;
                        // 断线时特意保留的“写入未确认”只属于上一条链路：新链路
                        // 会重新读实际配置，旧警告再挂着就是误报。这里和
                        // `start_worker` 保持一致（它也是重连即清零），否则休眠
                        // 唤醒后这条标志会一直显示到下一次成功写入。
                        if self.write.unconfirmed {
                            self.write.unconfirmed = false;
                            self.write.reread = false;
                            self.emit_write(false, false);
                        }
                        emit(
                            &self.io.tx,
                            &self.io.ctx,
                            DeviceMsg::Link(self.conn.link.clone()),
                        );
                        emit(
                            &self.io.tx,
                            &self.io.ctx,
                            DeviceMsg::Sync(SyncState::default()),
                        );
                    }
                    Err(e) => {
                        if self.conn.last_open_error.as_deref() != Some(e.as_str()) {
                            self.conn.last_open_error = Some(e.clone());
                            crate::log::line("WARN", &format!("打开设备失败：{e}"));
                            self.conn.link = Link::Offline(e);
                            emit(
                                &self.io.tx,
                                &self.io.ctx,
                                DeviceMsg::Link(self.conn.link.clone()),
                            );
                        }
                    }
                }
            }

            let Some(d) = dev.as_mut() else {
                // 离线时命令不能无限挂着：每条都要有明确结果。
                let reason = match &self.conn.link {
                    Link::Offline(e) => e.clone(),
                    _ => "设备尚未连接".to_string(),
                };
                self.write.pending.clear();
                self.write.pending_since = None;
                self.write.awaiting.clear();
                self.write.phase = WritePhase::Idle;
                if !self.cmds.unresolved.is_empty() {
                    let items = self
                        .cmds
                        .unresolved
                        .iter()
                        .map(|seq| (*seq, CmdOutcome::Unavailable(reason.clone())))
                        .collect();
                    self.cmds.unresolved.clear();
                    resolve(&self.io.tx, &self.io.ctx, &mut self.cmds.unresolved, items);
                }
                continue;
            };

            let mut did_io = false;
            let mut drop_reason: Option<String> = None;
            let now = Instant::now();

            // 1) 写后确认优先：它决定后续写入能不能开始。
            if let Some(at) = self.write.phase.retry_at() {
                if now >= at && now >= self.read.guard {
                    // 先取出当前阶段并立即回到 Idle，后续按取出的阶段判定。
                    let phase = std::mem::take(&mut self.write.phase);
                    let correcting = phase.is_correcting();
                    did_io = true;
                    // 正常路径下 `dev = None` 会同时清掉 `phase` 和 `snap`，
                    // 所以这里拿不到基准说明状态机被破坏了。也不能 panic：那会把
                    // 整条采集线程连同队列里还没执行的命令一起丢掉。
                    let Some(target) = snap.as_mut() else {
                        let batch = std::mem::take(&mut self.write.awaiting);
                        let results = batch
                            .iter()
                            .map(|q| {
                                (
                                    q.seq,
                                    CmdOutcome::Unconfirmed("确认时已没有配置基准".into()),
                                )
                            })
                            .collect();
                        resolve(
                            &self.io.tx,
                            &self.io.ctx,
                            &mut self.cmds.unresolved,
                            results,
                        );
                        self.write.unconfirmed = true;
                        self.write.reread = false;
                        self.write.baseline_dirty = false;
                        self.read.force_read = true;
                        self.emit_write(false, true);
                        continue;
                    };
                    if let Some(reason) =
                        self.handle_confirm_result(&mut **d, target, phase, correcting, now)
                    {
                        drop_reason = Some(reason);
                    }
                }
            }

            // 2) 写入：基准配置没有恢复时暂停，命令继续留在队列里合并。
            if !did_io
                && self.write.phase.is_idle()
                && !self.write.baseline_dirty
                && now >= self.read.guard
                && !self.read.stale
            {
                if let Some(target) = snap.as_mut().filter(|_| !self.write.pending.is_empty()) {
                    did_io = true;
                    self.handle_write_batch(&mut **d, target);
                }
            }

            // 2b) 被挡住的写入不能无限期挂着。
            //
            // 配置过期、基准不可信或还没读到快照时，第 2 步会一直跳过写入，命令
            // 留在队列里等恢复。设备彻底不响应时这个“等待”没有尽头：界面会显示
            // “正在写入设备”而实际上一个字节都没写。给队列一个期限，超时就结算
            // 成“未写入”，让用户知道要等设备恢复后重来。
            if !self.write.pending.is_empty() {
                let limit = WRITE_STALL.max(slow_every(mode));
                if self
                    .write
                    .pending_since
                    .is_some_and(|at| now.saturating_duration_since(at) >= limit)
                {
                    let reason = if self.read.stale {
                        "设备配置同步异常，命令未写入"
                    } else if snap.is_none() {
                        "还没读到设备配置，命令未写入"
                    } else {
                        "上一批写入尚未结算，命令未写入"
                    };
                    let batch = std::mem::take(&mut self.write.pending);
                    self.write.pending_since = None;
                    let results = batch
                        .iter()
                        .map(|q| (q.seq, CmdOutcome::Unavailable(reason.to_string())))
                        .collect();
                    resolve(
                        &self.io.tx,
                        &self.io.ctx,
                        &mut self.cmds.unresolved,
                        results,
                    );
                    crate::log::line(
                        "WARN",
                        &format!("{reason}（{} 条命令，已放弃等待）", batch.len()),
                    );
                }
            }

            // 3) 全量读：退避与通信保护间隔都不能绕过。退出排空只写不读。
            if !did_io
                && self.write.phase.is_idle()
                && now >= self.read.guard
                && !self.lifecycle.is_draining()
            {
                // snap 为空、手动刷新和故障恢复都不能绕过退避期限。
                let due = self.read.schedule.due(
                    now,
                    mode,
                    self.read.force_read || self.read.stale,
                    snap.is_none(),
                );
                if due {
                    did_io = true;
                    if let Some(reason) = self.handle_read_snapshot(&mut **d, &mut snap, mode) {
                        drop_reason = Some(reason);
                    }
                }
            }

            // 4) 电量心跳。失败不影响连接状态，除非句柄失效。
            if !did_io
                && self.write.phase.is_idle()
                && now >= self.read.guard
                && !self.lifecycle.is_draining()
                && Instant::now() >= self.read.next_battery
            {
                if let Some(reason) = self.handle_battery(&mut **d, mode) {
                    drop_reason = Some(reason);
                }
            }

            if let Some(reason) = drop_reason {
                dev = None;
                self.conn.connected = false;
                snap = None;
                self.conn.link = Link::Offline(reason.clone());
                self.read.schedule = SyncSchedule::new(Instant::now());
                self.read.next_battery = Instant::now();
                self.read.last_battery = None;
                self.read.battery_unchanged = 0;
                self.read.force_read = false;
                self.read.manual_refresh = false;
                self.read.stale = false;
                self.read.sync_error = None;
                self.write.baseline_dirty = false;
                self.write.pending.clear();
                self.write.pending_since = None;
                self.write.phase = WritePhase::Idle;
                self.conn.last_open = Instant::now();
                crate::log::line("WARN", &format!("设备已断开：{reason}"));
                // 已提交、等待确认的命令结果未知，不能和“尚未执行”混在一起。
                // 先单独结算为 Unconfirmed，仅剩下的 pending 才算不可用。
                let awaiting = std::mem::take(&mut self.write.awaiting);
                if !awaiting.is_empty() {
                    self.write.unconfirmed = true;
                    self.write.reread = false;
                    let results = awaiting
                        .iter()
                        .map(|q| {
                            (
                                q.seq,
                                CmdOutcome::Unconfirmed(format!(
                                    "设备已断开，写入结果未确认：{reason}"
                                )),
                            )
                        })
                        .collect();
                    resolve(
                        &self.io.tx,
                        &self.io.ctx,
                        &mut self.cmds.unresolved,
                        results,
                    );
                }
                emit(
                    &self.io.tx,
                    &self.io.ctx,
                    DeviceMsg::Link(self.conn.link.clone()),
                );
                emit(
                    &self.io.tx,
                    &self.io.ctx,
                    DeviceMsg::Sync(SyncState::default()),
                );
                self.emit_write(false, self.write.unconfirmed);
                if !self.cmds.unresolved.is_empty() {
                    let items = self
                        .cmds
                        .unresolved
                        .iter()
                        .map(|seq| (*seq, CmdOutcome::Unavailable(reason.clone())))
                        .collect();
                    self.cmds.unresolved.clear();
                    resolve(&self.io.tx, &self.io.ctx, &mut self.cmds.unresolved, items);
                }
            }
        }
    }
}

fn demo_worker(
    mut snap: Snapshot,
    battery: Option<u8>,
    rx: Receiver<QueuedCmd>,
    tx: Sender<DeviceMsg>,
    ctx: egui::Context,
) {
    emit(
        &tx,
        &ctx,
        DeviceMsg::Snapshot {
            snap: snap.clone(),
            settled: 0,
        },
    );
    emit(&tx, &ctx, DeviceMsg::Link(Link::Online));
    if let Some(b) = battery {
        emit(&tx, &ctx, DeviceMsg::Battery(b));
    }

    let mut unresolved: BTreeSet<u64> = BTreeSet::new();
    let mut max_seen = 0u64;
    loop {
        let first = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(c) => Some(c),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let mut cmds = drain_queue(&rx, first);
        for q in &cmds {
            max_seen = max_seen.max(q.seq);
            unresolved.insert(q.seq);
        }
        // Same batching rule as the real worker: one write per field per burst,
        // so the demo shell shows the same behaviour the device does.
        let mut results = coalesce_tagged(&mut cmds);
        std::thread::sleep(Duration::from_millis(40));
        for q in cmds {
            if !matches!(q.cmd, Cmd::Refresh) {
                demo::apply(&mut snap, q.cmd);
            }
            results.push((q.seq, CmdOutcome::Confirmed));
        }
        resolve(&tx, &ctx, &mut unresolved, results);
        let settled = settled_through(&unresolved, max_seen);
        emit(
            &tx,
            &ctx,
            DeviceMsg::Snapshot {
                snap: snap.clone(),
                settled,
            },
        );
    }
}

/// 把最新枚举到的身份写回一个已经在列表里的条目。
///
/// 同一个 container id 不等于同一个身份：三模键盘插线是 `258A:010C`（有线），
/// 走接收器是 `3554:FA09`（2.4G），落在同一个 container 里但 VID/PID 不同。
/// 连接方式是型号表加实例路径算出来的，不随快照更新，所以不在这里刷新就会
/// 永远停在第一次枚举时的值——线拔了卡片还写着"有线"。
fn refresh_info(entry: &mut Entry, dev: &hid::HidDevice) {
    entry.info.connection = dev.connection;
    entry.info.brand = dev.brand.clone();
    entry.info.limits = dev.limits;
    entry.info.reason = dev.reason;
    // 设备自己报的名字（HID++ 读回来的真实型号）比型号表里的占位名准：已经
    // 有快照时不要用表里的通用名把它盖回去。
    if entry.state.snap.is_none() {
        entry.info.model = dev.model.clone();
        entry.info.kind = dev.kind;
    }
}

/// 仅对绑定无线型号的接收器更新权限，允许匹配成功后从初始只读恢复。
fn receiver_writable(spec: Option<DriverSpec>, caps: driver::Caps) -> Option<bool> {
    let spec = spec?;
    match spec.protocol.layout() {
        driver::Layout::HidppRuntime(layout) if layout.wireless_pid.is_some() => {
            Some(spec.writable && (caps.dpi.write || caps.polling.write))
        }
        _ => None,
    }
}

/// 一轮枚举的结果。失败时必须保留现有设备表，不能把空/部分列表当成
/// “设备都已移除”。
type ScanResult = Result<Vec<hid::HidDevice>, String>;

pub struct DeviceManager {
    entries: Vec<Entry>,
    demo: bool,
    ctx: egui::Context,
    /// 当前页面的基础读取策略；配置页会把它提升为 `Full`，但只对
    /// `focused` 指向的设备生效，其余设备保持摘要频率。
    mode: ReadMode,
    /// 当前正在查看配置的设备。`None` 表示没有设备需要高频刷新。
    focused: Option<DeviceId>,
    /// 后台枚举线程的结果通道。
    ///
    /// `hid::enumerate` 会对系统里每个 HID 接口打开句柄、读产品串和
    /// preparsed data；几十个接口时是几百毫秒的量级，蓝牙设备更慢。
    /// 放在 UI 线程上，点一次"重新扫描"界面就僵一下，所以扫描整体挪到
    /// 后台，结果回到 `poll` 里再合并进设备表。
    scan_rx: Option<Receiver<ScanResult>>,
    /// 扫描进行中又收到了重扫请求；值表示那一轮是否由用户显式发起。
    rescan_queued: Option<bool>,
    /// 本轮正在跑的扫描是否由用户显式发起。只有手动重扫才清零采集线程的
    /// 自愈计数；自动插拔扫描不能把“反复崩溃”的 60 秒窗口洗掉。
    scan_manual: bool,
    /// 系统插拔通知的"有新事件"位。回调线程只置位，枚举仍由 UI 线程发起。
    dirty: Arc<AtomicBool>,
    /// 这一波通知里第一条的时刻。到 `HOTPLUG_DEBOUNCE` 之后才真正扫描。
    dirty_since: Option<Instant>,
    /// 最近一次真正把枚举结果合并进设备表的时刻；手动与自动扫描共用。
    last_scan_completed: Option<Instant>,
    /// 最近一次枚举线程中断且结果没有应用的时刻，用于在界面上承认失败。
    last_scan_failed: Option<Instant>,
    /// 插拔订阅的句柄。只为了生存期而拿着它：Drop 时注销，回调不会打到已经
    /// 销毁的管理器上。
    _watch: Option<hid::DeviceWatch>,
    /// 已被替换、等待退出的采集线程。等它们真正结束后才允许同一设备重建
    /// worker，避免两个句柄同时写一块 EEPROM。
    retired: Vec<RetiredWorker>,
}

impl DeviceManager {
    pub fn new(ctx: &egui::Context) -> Self {
        let demo = std::env::var("PERIPHHUB_DEMO")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // 订阅插拔通知：回调只置位，扫描还是回到 `poll` 里发起。订阅失败就
        // 退回手动扫描，功能不受影响。
        let dirty = Arc::new(AtomicBool::new(false));
        let watch = if demo {
            None
        } else {
            hid::watch(ctx, dirty.clone())
        };
        if !demo && watch.is_none() {
            crate::log::line("WARN", "订阅设备插拔通知失败，插拔后只能手动重新扫描");
        }
        let mut manager = Self {
            entries: Vec::new(),
            demo,
            ctx: ctx.clone(),
            mode: ReadMode::Full,
            focused: None,
            scan_rx: None,
            rescan_queued: None,
            scan_manual: false,
            dirty,
            dirty_since: None,
            last_scan_completed: None,
            last_scan_failed: None,
            _watch: watch,
            retired: Vec::new(),
        };
        manager.start_scan(false);
        manager
    }

    pub fn is_demo(&self) -> bool {
        self.demo
    }

    /// 枚举线程还在跑，或插拔事件正在等合并窗口。界面据此显示"正在扫描"，
    /// 而不是"没有发现设备"。
    pub fn is_scanning(&self) -> bool {
        self.scan_rx.is_some() || self.dirty_since.is_some()
    }

    /// 自动插拔检测是否可用。订阅失败时界面必须明示手动扫描兜底，而不是
    /// 继续宣称"自动检测已开启"。
    pub fn auto_detect_enabled(&self) -> bool {
        self.demo || self._watch.is_some()
    }

    /// 最近一次真正合并了枚举结果的时间。自动扫描完成后也要刷新它。
    pub fn last_scan_completed(&self) -> Option<Instant> {
        self.last_scan_completed
    }

    /// 最近一次结果没有合并的时间；用于让"扫描失败"覆盖旧的"已更新"。
    pub fn last_scan_failed(&self) -> Option<Instant> {
        self.last_scan_failed
    }

    /// 插拔合并窗口还有多久关闭。界面据此把重绘提前到窗口关闭那一刻，否则
    /// 要等下一次常规重绘（最长 1 秒）才会真正发起扫描。
    pub fn pending_scan_in(&self) -> Option<Duration> {
        self.dirty_since
            .map(|t| HOTPLUG_DEBOUNCE.saturating_sub(t.elapsed()))
    }

    /// 页面切换时更新读取策略。配置页只让当前设备高频刷新，其余设备回落到
    /// 摘要频率：一台设备的配置页不该把所有设备的 EEPROM 都叫醒。
    pub fn set_read_mode(&mut self, mode: ReadMode, focused: Option<&DeviceId>) {
        // UI 每帧都会调用：只有策略真的变了才广播，别又变成「每帧扫一遍
        // 设备列表」。新插入的设备在 scan() 里按 self.mode_for() 初始化。
        let same_focus = match (focused, self.focused.as_ref()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => true,
            _ => false,
        };
        if mode == self.mode && same_focus {
            return;
        }
        let previous_mode = self.mode;
        self.mode = mode;
        let focused = focused.cloned();
        self.focused = focused.clone();
        for entry in &self.entries {
            entry
                .read_mode
                .store(self.mode_for(&entry.info.id) as u8, Ordering::Relaxed);
        }
        // 进入 Full 只发生在打开配置页或窗口重新获得焦点时：立刻刷新一次，
        // 否则 worker 可能还按上一模式的 20s 节奏睡到下一次唤醒。
        if mode == ReadMode::Full && (previous_mode != ReadMode::Full || !same_focus) {
            if let Some(id) = focused {
                self.send(&id, Cmd::Refresh);
            }
        }
    }

    fn mode_for(&self, id: &DeviceId) -> ReadMode {
        match self.mode {
            ReadMode::Full if self.focused.as_ref() != Some(id) => ReadMode::Summary,
            mode => mode,
        }
    }

    /// 把一个即将被丢弃的条目转为"等待退出"：先置 abort、关通道，再保留
    /// `JoinHandle`。旧线程可能在退出排空阶段继续写 EEPROM，不能直接分离。
    fn retire(&mut self, mut entry: Entry) {
        if let Some(abort) = entry.abort.take() {
            abort.store(true, Ordering::Relaxed);
        }
        entry.tx = None;
        entry.rx = None;
        let busy = entry.busy.take();
        let path = entry.path.clone();
        if let Some(join) = entry.join.take() {
            self.retired.push(RetiredWorker {
                id: entry.info.id.clone(),
                path,
                join,
                busy,
                since: Instant::now(),
                warned: false,
            });
        }
    }

    /// 这个条目是不是被回收线程占着的那台设备。
    ///
    /// id 未必稳定：container 信息缺失时同一接口会回退成父节点 id。HID 路径
    /// 是物理接口，一旦相同就一定是同一台设备，必须等旧线程退出才接管。
    fn is_retired_interface(entry: &Entry, r: &RetiredWorker) -> bool {
        entry.info.id == r.id
            || matches!(
                (entry.path.as_deref(), r.path.as_deref()),
                (Some(a), Some(b)) if a == b
            )
    }

    /// 回收已经结束的旧线程，并启动因此被推迟的 worker。
    ///
    /// 只在 UI 线程做 `is_finished` 检查，绝不阻塞等待。
    fn reap_retired(&mut self) -> bool {
        if self.retired.is_empty() {
            return false;
        }
        let mut finished = Vec::new();
        let mut alive = Vec::with_capacity(self.retired.len());
        for mut r in self.retired.drain(..) {
            if r.join.is_finished() {
                finished.push(r);
                continue;
            }
            if r.since.elapsed() >= RETIRED_WAIT_LIMIT {
                if let Some(entry) = self
                    .entries
                    .iter_mut()
                    .find(|e| e.needs_start && Self::is_retired_interface(e, &r))
                {
                    // 旧线程可能卡在没有超时的同步发送里。新 worker 不能
                    // 与它同时打开设备，只能明确告诉用户如何恢复。
                    // 只标记正在等 worker 的条目：设备改成只读时不需要它。
                    entry.state.link =
                        Link::Offline("上一连接未能退出，请重新插拔设备或重启应用".to_string());
                }
                if !r.warned {
                    r.warned = true;
                    crate::log::line("WARN", &format!("设备 {} 的旧采集线程迟迟没有退出", r.id.0));
                }
            }
            alive.push(r);
        }
        self.retired = alive;
        if finished.is_empty() {
            return false;
        }
        let ctx = self.ctx.clone();
        for r in finished {
            // 先算目标下标：`join` 会移走句柄，之后不能再借 `r`。
            let target = self
                .entries
                .iter()
                .position(|e| Self::is_retired_interface(e, &r));
            let _ = r.join.join();
            let Some(i) = target else { continue };
            let entry = &mut self.entries[i];
            if entry.needs_start && entry.tx.is_none() {
                let read_mode = entry.read_mode.clone();
                start_worker(entry, &ctx, &read_mode);
            }
        }
        true
    }

    /// 退出前收尾：关掉命令通道让采集线程从 `recv_timeout` 退出，再等它把手上
    /// 那一帧做完。HID++ 写扇区是 startWrite → 16 字节块 → commit 的多步序列，
    /// 进程被直接杀掉可能留下 CRC 不匹配的扇区。
    ///
    /// 等待有总时长上限：真卡在超时轮询里的线程不该让"退出"点了没反应。
    pub fn shutdown(&mut self) {
        // Confirmed 可能只确认了运行值，驱动内的默认档位仍等着 flush。
        // 上层看不到这份状态，活动可写线程必须保守地获得完整收尾预算。
        let write_grace_needed = self.entries.iter().any(|entry| {
            (entry.join.is_some() && entry.spec.is_some_and(|spec| spec.writable))
                || entry.state.writing
                || entry.state.pending_confirm
                || !entry.unacked.is_empty()
        });
        // 被替换的线程已经不在 entries 里，但仍可能握着 EEPROM 写序列；
        // 它们的 busy 标志随 RetiredWorker 保留，必须一起并入宽限期判断。
        let mut busy_flags: Vec<Arc<AtomicUsize>> =
            self.entries.iter().filter_map(|e| e.busy.clone()).collect();
        busy_flags.extend(self.retired.iter().filter_map(|r| r.busy.clone()));
        let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
        for mut entry in self.entries.drain(..) {
            // 先丢发送端：`recv_timeout` 才会立刻返回 Disconnected 而不是等超时。
            entry.tx = None;
            entry.rx = None;
            if let Some(handle) = entry.join.take() {
                handles.push(handle);
            }
        }
        // 被替换的线程已经置 abort，会跳过退出排空；仍然要 join，避免进程
        // 退出时截断它当前那次 HID 调用。
        for r in self.retired.drain(..) {
            handles.push(r.join);
        }
        let started = Instant::now();
        let write_deadline = started + WRITE_SHUTDOWN_WAIT;
        let mut deadline = started
            + if write_grace_needed {
                WRITE_SHUTDOWN_WAIT
            } else {
                SHUTDOWN_WAIT
            };
        while !handles.is_empty() {
            // 在途写入不能依赖线程何时得到调度；退出期间新进入的 flush 也
            // 要获得宽限期，但所有线程仍共享同一个总截止点。
            if busy_flags.iter().any(|b| b.load(Ordering::Relaxed) > 0) {
                deadline = write_deadline;
            }
            let mut i = 0;
            while i < handles.len() {
                if handles[i].is_finished() {
                    let _ = handles.swap_remove(i).join();
                } else {
                    i += 1;
                }
            }
            if handles.is_empty() {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
        if !handles.is_empty() {
            crate::log::line(
                "WARN",
                &format!(
                    "退出时仍有 {} 个采集线程没结束，只能直接终止进程",
                    handles.len()
                ),
            );
        }
    }

    pub fn list(&self) -> &[Entry] {
        &self.entries
    }

    pub fn rescan(&mut self) {
        self.start_scan(true);
    }

    /// 起一轮后台枚举。已有扫描在跑时不叠加：记一个标记，等结果回来再补
    /// 一轮，按钮连点也不会同时开一堆线程。
    fn start_scan(&mut self, manual: bool) {
        if self.demo {
            self.seed_demo_devices();
            // 演示数据不会走枚举通道，但“重新扫描”确实完成了：刷新完成时间，
            // 让按钮的“已更新”反馈保持一致。
            self.last_scan_completed = Some(Instant::now());
            return;
        }
        if self.scan_rx.is_some() {
            // 手动请求优先；自动插拔排队不能把手动标记覆盖掉。
            self.rescan_queued = Some(self.rescan_queued.unwrap_or(false) || manual);
            return;
        }
        self.scan_manual = manual;
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("hid-scan".into())
            .spawn(move || {
                let _ = tx.send(hid::enumerate());
                // 线程自己叫醒界面，否则结果要等下一次交互才被看到。
                ctx.request_repaint();
            });
        if let Err(e) = spawned {
            // 开不出线程就只能回到同步枚举：慢一点，但列表不能空着。
            crate::log::line("WARN", &format!("启动设备枚举线程失败：{e}，改为同步扫描"));
            let found = hid::enumerate();
            let manual = std::mem::replace(&mut self.scan_manual, false);
            match found {
                Ok(found) => {
                    self.reconcile(found, manual);
                    self.last_scan_completed = Some(Instant::now());
                }
                Err(e) => {
                    // 枚举失败不能当成空列表：保留现有设备，只报告失败。
                    self.last_scan_failed = Some(Instant::now());
                    crate::log::line("WARN", &format!("设备枚举失败，保留现有设备列表：{e}"));
                }
            }
            return;
        }
        self.scan_rx = Some(rx);
    }

    /// 后台扫描的结果到了就并进设备表；返回 true 表示列表发生了变化。
    fn apply_scan_result(&mut self) -> bool {
        let result = self.scan_rx.as_ref().map(|rx| rx.try_recv());
        match result {
            Some(Ok(Ok(found))) => {
                self.scan_rx = None;
                // 只有结果真的应用了才算“已更新”；发起时间不算完成时间。
                self.last_scan_completed = Some(Instant::now());
                let manual = std::mem::replace(&mut self.scan_manual, false);
                self.reconcile(found, manual);
                // 排队那一轮保留它自己的来源：可能是用户点的，也可能是
                // 插拔事件触发的，不能一律当成手动扫描。
                if let Some(queued_manual) = self.rescan_queued.take() {
                    self.start_scan(queued_manual);
                }
                true
            }
            Some(Ok(Err(e))) => {
                // 枚举失败不是“设备都没有了”：保留现有列表，只显示失败。
                self.scan_rx = None;
                self.scan_manual = false;
                self.last_scan_failed = Some(Instant::now());
                crate::log::line("WARN", &format!("设备枚举失败，保留现有设备列表：{e}"));
                if let Some(queued_manual) = self.rescan_queued.take() {
                    self.start_scan(queued_manual);
                }
                true
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                // 枚举线程没能把结果送回来（panic 或进程在退）；别让界面
                // 永远停在"正在扫描"。
                self.scan_rx = None;
                self.scan_manual = false;
                // 这不是完成：不能刷新“已更新”，让界面显示失败态。
                self.last_scan_failed = Some(Instant::now());
                crate::log::line("WARN", "设备枚举线程中断，本轮扫描结果没有应用");
                if let Some(queued_manual) = self.rescan_queued.take() {
                    self.start_scan(queued_manual);
                }
                true
            }
            _ => false,
        }
    }

    /// 插拔通知的状态机：只回答"现在该扫了吗"，真正的扫描由 `poll` 发起。
    ///
    /// 拆出来是为了能单独测——直接调 `start_scan` 会真的去枚举系统设备。
    fn hotplug_due(&mut self) -> bool {
        if self.dirty.swap(false, Ordering::Relaxed) {
            // 只认这一波里第一条的时间：持续插拔不应该把窗口一直往后推，
            // 否则界面上永远等不到更新。
            self.dirty_since.get_or_insert_with(Instant::now);
        }
        if self
            .dirty_since
            .is_some_and(|t| t.elapsed() >= HOTPLUG_DEBOUNCE)
        {
            self.dirty_since = None;
            return true;
        }
        false
    }

    fn seed_demo_devices(&mut self) {
        if !self.entries.is_empty() {
            return;
        }
        for d in demo::devices() {
            let (tx, rx) = mpsc::channel();
            let queue_tx = tx.clone();
            let (msg_tx, msg_rx) = mpsc::channel();
            let ctx = self.ctx.clone();
            let join = match std::thread::Builder::new()
                .name(format!("demo-{}", d.info.id.0))
                .spawn(move || demo_worker(d.snap, d.battery, rx, msg_tx, ctx))
            {
                Ok(join) => join,
                Err(e) => {
                    crate::log::line("WARN", &format!("启动演示线程失败：{e}"));
                    continue;
                }
            };
            self.entries.push(Entry {
                info: d.info,
                state: DeviceState::default(),
                sent: 0,
                unacked: BTreeSet::new(),
                path: None,
                spec: None,
                restarts: 0,
                last_restart: None,
                busy: None,
                read_mode: Arc::new(AtomicU8::new(ReadMode::BatteryOnly as u8)),
                tx: Some(queue_tx),
                rx: Some(msg_rx),
                join: Some(join),
                abort: None,
                needs_start: false,
                reconnect_note: None,
            });
        }
    }

    /// 把一次枚举结果并进设备表。`manual` 表示用户显式要求重试，
    /// 只有这时才清零采集线程的自愈计数。
    fn reconcile(&mut self, found: Vec<hid::HidDevice>, manual: bool) {
        // 同 id（container id）但 path 变了 = 设备重插过，旧 worker 一直重试
        // 失效 path 会永远离线；丢弃条目让下面的循环重建 worker（旧 worker
        // 随 channel 关闭自然退出）。
        //
        // 驱动规格变了同样要重建：三模键盘插线和走接收器是两个 PID，落在同
        // 一个 container 里但通道和能力都不同，沿用旧 worker 会一直读不到。
        // 只读设备（无驱动、无 worker）本来就不存 path，重插也无需重建。
        // 要丢弃的条目先转成“等待退出”，不能像 retain 那样直接分离线程：
        // 旧线程退出前仍可能写 EEPROM，必须确认它结束后才允许新线程接管。
        let mut kept = Vec::with_capacity(self.entries.len());
        let mut replaced = Vec::new();
        for entry in self.entries.drain(..) {
            let keep = found
                .iter()
                .find(|d| d.id == entry.info.id.0.as_ref())
                .is_some_and(|d| {
                    entry.spec == d.driver
                        && (entry.spec.is_none()
                            || entry.path.as_deref() == Some(d.path.as_slice()))
                });
            if keep {
                kept.push(entry);
            } else {
                replaced.push(entry);
            }
        }
        self.entries = kept;
        for entry in replaced {
            self.retire(entry);
        }
        // 必须在 retire 之后取快照：同一轮里刚被替换的 worker 也要算进
        // “尚未退出”，否则新条目会立刻打开设备，与旧线程重叠。
        let retired: Vec<(DeviceId, Option<Vec<u16>>)> = self
            .retired
            .iter()
            .map(|r| (r.id.clone(), r.path.clone()))
            .collect();
        // 旧线程可能还握着 EEPROM 写序列；即使是用户显式重扫也不能越过它
        // 直接打开新句柄。等 `reap_retired` 确认线程结束后再接管。
        // 除了 id 还要看 HID 路径：同一接口的 id 可能从 container 回退成
        // 父节点 id，只看 id 会当场放进第二个采集线程。
        let blocked = |id: &DeviceId, path: Option<&[u16]>| {
            retired.iter().any(|(rid, rpath)| {
                rid == id || matches!((rpath.as_deref(), path), (Some(a), Some(b)) if a == b)
            })
        };
        // 手动重扫是用户明确要求"再试一次"，把自愈计数清零。自愈次数用尽
        // 后 worker 已经被丢掉（tx/rx 为空），只清零不会恢复，必须真的
        // 重建线程；否则同 id/path 的设备会一直停在离线状态。
        for e in &mut self.entries {
            // 同一个 container 里身份可能已经变了（插线 ↔ 接收器），连接方式
            // 和型号都得跟着换，否则线拔了卡片还挂着"有线"。
            if let Some(d) = found.iter().find(|d| d.id == e.info.id.0.as_ref()) {
                refresh_info(e, d);
            }
            if manual {
                e.restarts = 0;
                e.last_restart = None;
            }
            if e.tx.is_none() {
                // 自愈次数用尽后只有用户显式重扫才复活；自动插拔扫描不能
                // 把反复崩溃的驱动重新拉起来打转。
                if !manual && e.restarts > MAX_RESTARTS {
                    continue;
                }
                if blocked(&e.info.id, e.path.as_deref()) {
                    // 旧线程还没退出：等 reap_retired 接续，避免两个句柄
                    // 同时访问同一台设备。只读设备没有 worker 可起。
                    e.needs_start = e.spec.is_some();
                    if manual {
                        crate::log::line(
                            "WARN",
                            &format!("{} 的旧采集线程尚未退出，等它结束后再重建", e.info.model),
                        );
                    }
                } else {
                    e.needs_start = false;
                    let read_mode = e.read_mode.clone();
                    start_worker(e, &self.ctx, &read_mode);
                }
            }
        }
        for dev in found {
            if self.entries.iter().any(|e| e.info.id.0.as_ref() == dev.id) {
                continue;
            }
            let spec = dev.driver;
            let has_worker = spec.is_some();
            let path = dev.path.clone();
            let id = DeviceId(Arc::from(dev.id));
            let read_mode = Arc::new(AtomicU8::new(self.mode_for(&id) as u8));
            let deferred = blocked(&id, Some(path.as_slice()));
            let mut worker: Option<WorkerParts> = None;
            let mut spawn_error: Option<String> = None;
            if let Some(spec) = spec {
                if deferred {
                    // 同 id 的旧 worker 还在退出，先把条目建出来，稍后启动。
                } else {
                    match spawn_worker(spec, path.clone(), read_mode.clone(), self.ctx.clone()) {
                        Ok(parts) => worker = Some(parts),
                        Err(e) => spawn_error = Some(e),
                    }
                }
            }
            if let Some(e) = &spawn_error {
                crate::log::line("WARN", e);
            }
            let link = if let Some(e) = &spawn_error {
                Link::Offline(e.clone())
            } else if has_worker {
                Link::Connecting
            } else {
                Link::Online
            };
            let (tx, rx, join, busy, abort) = match worker {
                Some((tx, rx, join, busy, abort)) => {
                    (Some(tx), Some(rx), Some(join), Some(busy), Some(abort))
                }
                None => (None, None, None, None, None),
            };
            self.entries.push(Entry {
                info: DeviceInfo {
                    id,
                    brand: dev.brand,
                    model: dev.model,
                    unit_id: None,
                    kind: dev.kind,
                    connection: dev.connection,
                    has_config: has_worker,
                    writable: dev.writable,
                    evidence: dev.evidence,
                    limits: dev.limits,
                    reason: dev.reason,
                },
                state: DeviceState {
                    link,
                    ..DeviceState::default()
                },
                path: has_worker.then_some(path),
                spec,
                sent: 0,
                unacked: BTreeSet::new(),
                restarts: 0,
                last_restart: None,
                busy,
                read_mode,
                tx,
                rx,
                join,
                abort,
                needs_start: has_worker && deferred,
                reconnect_note: None,
            });
        }
    }

    /// Drain worker messages; returns true if any visible state changed.
    pub fn poll(&mut self) -> bool {
        // 先回收已退出的旧线程，再处理扫描结果：被推迟的重建要尽早接上。
        let mut changed = self.reap_retired();
        changed |= self.apply_scan_result();
        if self.hotplug_due() {
            self.start_scan(false);
            // 只有真的开始枚举才要求立即重绘；扫描进行中重复触发只会排队，
            // 真正的状态变化会随结果合并出现。
            changed |= self.scan_rx.is_some();
        }
        for entry in &mut self.entries {
            let receiver_bound = entry.is_receiver_bound();
            let mut died = false;
            if let Some(rx) = &entry.rx {
                loop {
                    match rx.try_recv() {
                        Ok(msg) => {
                            changed = true;
                            match msg {
                                DeviceMsg::Snapshot { snap, settled } => {
                                    let writable = receiver_writable(entry.spec, snap.caps);
                                    // 旧快照不能回滚编辑，但只读信息必须立即撤销权限；
                                    // 重新授权仍要等当前编辑结算后的快照。
                                    if writable == Some(false) {
                                        entry.info.writable = false;
                                    }
                                    // 读取发生在最新编辑之前时，这份快照描述的是
                                    // 用户已经越过的状态，应用它会把编辑回滚。
                                    if settled >= entry.sent {
                                        // Logitech receivers all enumerate as "USB
                                        // Receiver"; the mouse tells us its own
                                        // name. 名字里带形态时图标也一起纠正。
                                        if !snap.model.is_empty() && snap.model != entry.info.model
                                        {
                                            if let Some(kind) = DeviceType::from_name(&snap.model) {
                                                entry.info.kind = kind;
                                            }
                                            entry.info.model = snap.model.clone();
                                        }
                                        // 实例编号跟着快照走：换配同型号鼠标时
                                        // 名字不变，只有它能让上层重新采集基线。
                                        entry.info.unit_id = snap.unit_id.clone();
                                        if let Some(writable) = writable {
                                            entry.info.writable = writable;
                                            if writable {
                                                entry.info.kind = DeviceType::Mouse;
                                            }
                                        }
                                        entry.state.editor = EditorState::from_snapshot(&snap);
                                        entry.state.snap = Some(Arc::new(snap));
                                        entry.state.synced = Some(Instant::now());
                                    }
                                    // 线程创建成功不代表设备已打开、配置已读回：
                                    // 只有真正拿到快照才补上“已重新连接”，并且
                                    // 只在提示仍是崩溃通知时追加，不覆盖新错误。
                                    if let Some(note) = entry.reconnect_note.take() {
                                        if entry.state.last_error.as_deref() == Some(note.as_str())
                                        {
                                            entry.state.last_error =
                                                Some(format!("{note}；已重新连接并重读配置"));
                                        }
                                    }
                                }
                                DeviceMsg::Battery(b) => entry.state.battery = Some(b),
                                DeviceMsg::Link(link) => {
                                    if matches!(link, Link::Offline(_)) {
                                        if receiver_bound {
                                            entry.info.writable = false;
                                        }
                                        entry.state.writing = false;
                                        entry.state.pending_confirm = false;
                                        entry.unacked.clear();
                                    }
                                    entry.state.link = link;
                                }
                                DeviceMsg::Sync(sync) => entry.state.sync = sync,
                                DeviceMsg::Write {
                                    pending_confirm,
                                    unconfirmed,
                                    reread,
                                } => {
                                    entry.state.pending_confirm = pending_confirm;
                                    entry.state.write_unconfirmed = unconfirmed;
                                    entry.state.write_reread = reread && unconfirmed;
                                }
                                DeviceMsg::Results(results) => {
                                    for (seq, outcome) in results {
                                        // `AwaitingConfirm` 只是阶段反馈：命令
                                        // 还没结算，留在 `unacked` 里，“写入中”
                                        // 才不会被提前收掉。
                                        if !matches!(outcome, CmdOutcome::AwaitingConfirm) {
                                            entry.unacked.remove(&seq);
                                        }
                                        match outcome {
                                            CmdOutcome::Confirmed
                                            | CmdOutcome::Unchanged
                                            | CmdOutcome::Superseded => {}
                                            CmdOutcome::AwaitingConfirm => {
                                                entry.state.pending_confirm = true;
                                            }
                                            CmdOutcome::Unconfirmed(_) => {
                                                entry.state.write_unconfirmed = true;
                                                entry.state.write_reread = false;
                                            }
                                            CmdOutcome::Failed(m) | CmdOutcome::Unavailable(m) => {
                                                entry.state.last_error = Some(m);
                                            }
                                        }
                                    }
                                    if entry.unacked.is_empty() {
                                        entry.state.writing = false;
                                    }
                                }
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        // 采集线程只会在 panic 之后让消息通道断开（正常退出
                        // 只在条目被丢弃、发送端一起消失时发生）。
                        Err(mpsc::TryRecvError::Disconnected) => {
                            died = true;
                            break;
                        }
                    }
                }
            }
            if died {
                let read_mode = entry.read_mode.clone();
                restart_worker(entry, &self.ctx, &read_mode);
                changed = true;
            }
        }
        changed
    }

    pub fn send(&mut self, id: &DeviceId, cmd: Cmd) {
        let Some(entry) = self.entries.iter_mut().find(|e| &e.info.id == id) else {
            return;
        };
        if !matches!(cmd, Cmd::Refresh) {
            if let Some(s) = entry.state.snap.as_mut() {
                // 界面上可能还持有本帧开始时的 Arc（配置页会 clone 一份用来
                // 渲染），所以这里必须 make_mut：有别的读者时复制一份再改，
                // 不能把已经画出去的数据就地改掉。
                let s = Arc::make_mut(s);
                match cmd {
                    Cmd::Polling(hz) => s.polling_hz = hz,
                    Cmd::Motion(v) => s.motion = v,
                    Cmd::Line(v) => s.line_corr = v,
                    Cmd::Wave(v) => s.wave_corr = v,
                    Cmd::Debounce(v, press) => {
                        if press {
                            s.debounce_press = v;
                        } else {
                            s.debounce_release = v;
                        }
                    }
                    Cmd::Sleep(m) => s.sleep_min = m,
                    Cmd::Lod(v) => s.lod = v,
                    // 越界档位不再静默 clamp：驱动会拒绝，界面也不该先显示成
                    // 别的档位。
                    Cmd::Activate(i) => {
                        if i < s.stage_count {
                            s.stage_active = i;
                            s.dpi_current = s.dpi.get(i as usize).copied();
                        }
                    }
                    Cmd::Dpi(stage, v) => {
                        if let Some(d) = s.dpi.get_mut(stage as usize) {
                            *d = v;
                            if stage == s.stage_active {
                                s.dpi_current = Some(v);
                            }
                        }
                    }
                    Cmd::Refresh => {}
                }
                entry.state.editor = EditorState::from_snapshot(s);
            }
        }
        if let Some(tx) = &entry.tx {
            // Only a command the worker will actually see counts as pending;
            // otherwise a dead channel would block snapshots for good.
            let seq = entry.sent + 1;
            if tx.send(QueuedCmd { seq, cmd }).is_ok() {
                entry.sent = seq;
                entry.unacked.insert(seq);
                // 刷新只是重新读配置，不冒充“写入中”。
                if !matches!(cmd, Cmd::Refresh) {
                    // 连续编辑可能分成多条 Results；后一条成功不能抹掉
                    // 同一段在途写入中已经发生的失败。
                    if !entry.state.writing && !entry.state.pending_confirm {
                        entry.state.last_error = None;
                    }
                    entry.state.writing = true;
                }
            }
        }
    }

    pub fn entry(&self, id: &DeviceId) -> Option<&Entry> {
        self.entries.iter().find(|e| &e.info.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合批测试只关心字段合并，序号用出现顺序补齐。
    fn coalesce_cmds(cmds: &mut Vec<Cmd>) -> Vec<(u64, CmdOutcome)> {
        let mut tagged: Vec<QueuedCmd> = cmds
            .drain(..)
            .enumerate()
            .map(|(i, cmd)| QueuedCmd {
                seq: i as u64 + 1,
                cmd,
            })
            .collect();
        let superseded = coalesce_tagged(&mut tagged);
        *cmds = tagged.into_iter().map(|q| q.cmd).collect();
        superseded
    }

    /// Holding "+" queues one command per repeat; only the last value has to
    /// reach the device.
    #[test]
    fn burst_keeps_last_value_per_field() {
        let mut cmds = vec![
            Cmd::Debounce(9, true),
            Cmd::Debounce(10, true),
            Cmd::Debounce(11, true),
        ];
        coalesce_cmds(&mut cmds);
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Cmd::Debounce(11, true)));
    }

    /// Press and release debounce are two different fields, even though they
    /// live in the same EEPROM block.
    #[test]
    fn press_and_release_stay_separate() {
        let mut cmds = vec![Cmd::Debounce(9, true), Cmd::Debounce(4, false)];
        coalesce_cmds(&mut cmds);
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], Cmd::Debounce(9, true)));
        assert!(matches!(cmds[1], Cmd::Debounce(4, false)));
    }

    /// Each DPI stage is its own field: editing stage 2 must not swallow a
    /// pending edit of stage 5.
    #[test]
    fn dpi_stages_stay_separate() {
        let mut cmds = vec![Cmd::Dpi(2, 800), Cmd::Dpi(5, 3200), Cmd::Dpi(2, 900)];
        coalesce_cmds(&mut cmds);
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], Cmd::Dpi(2, 900)));
        assert!(matches!(cmds[1], Cmd::Dpi(5, 3200)));
    }

    /// 合批会把同名命令的值挪到首次出现的位置，不同字段的顺序可能重排。
    /// 最终状态仍然正确：每条命令都是对独立字段的绝对写入（见 `coalesce`
    /// 的契约注释）。这个测试把该行为钉死，防止有人无意中改成别的语义。
    #[test]
    fn coalesce_keeps_last_value_at_the_first_slot() {
        let mut cmds = vec![Cmd::Activate(2), Cmd::Dpi(2, 1600), Cmd::Activate(3)];
        coalesce_cmds(&mut cmds);
        assert_eq!(cmds.len(), 2);
        // Activate(3) 占据了 Activate(2) 的位置：顺序重排是预期行为。
        assert!(matches!(cmds[0], Cmd::Activate(3)));
        assert!(matches!(cmds[1], Cmd::Dpi(2, 1600)));
    }

    #[test]
    fn toggles_of_the_same_switch_collapse_to_the_last_state() {
        let mut cmds = vec![Cmd::Motion(false), Cmd::Motion(true), Cmd::Line(false)];
        coalesce_cmds(&mut cmds);
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], Cmd::Motion(true)));
        assert!(matches!(cmds[1], Cmd::Line(false)));
    }

    /// 主页只做摘要，配置页才需要秒级刷新；浮窗不应周期读配置。
    #[test]
    fn read_mode_controls_full_read_cadence() {
        assert_eq!(ReadMode::Full.full_every(), Some(FULL_EVERY));
        assert_eq!(
            ReadMode::Summary.full_every(),
            Some(Duration::from_secs(20))
        );
        assert_eq!(ReadMode::BatteryOnly.full_every(), None);
        assert_eq!(ReadMode::BatteryOnly.wait_ms(), 900);
        assert_eq!(ReadMode::Full.wait_ms(), 200);
    }

    /// 电量心跳只在读数稳定时退避到 60s；配置页保持 20s，变化时立即回到 20s。
    #[test]
    fn battery_heartbeat_backs_off_only_while_the_value_is_stable() {
        assert_eq!(battery_every(0), BATTERY_EVERY);
        assert_eq!(battery_every(BATTERY_SLOW_AFTER - 1), BATTERY_EVERY);
        assert_eq!(battery_every(BATTERY_SLOW_AFTER), BATTERY_SLOW_EVERY);
        assert_eq!(battery_every(u8::MAX), BATTERY_SLOW_EVERY);

        assert_eq!(battery_interval(ReadMode::Full, 0), BATTERY_EVERY);
        assert_eq!(
            battery_interval(ReadMode::Full, BATTERY_SLOW_AFTER),
            BATTERY_EVERY,
            "配置页正在展示电量，不能退避"
        );
        assert_eq!(
            battery_interval(ReadMode::BatteryOnly, BATTERY_SLOW_AFTER),
            BATTERY_SLOW_EVERY
        );
    }

    /// 走一次真实的电量处理：连续同值退避到 60s，变化/无电量时按各自
    /// 分支重置；Full 模式即使读数稳定也保持 20s。
    #[test]
    fn battery_handler_applies_the_heartbeat_backoff() {
        struct BatteryProbe(Vec<Option<u8>>);
        impl Driver for BatteryProbe {
            fn snapshot(&mut self) -> Result<Snapshot, String> {
                Ok(Snapshot::default())
            }
            fn battery(&mut self) -> Result<Option<u8>, String> {
                Ok(self.0.remove(0))
            }
            fn apply(
                &mut self,
                _cmd: Cmd,
                _snap: &mut Snapshot,
            ) -> Result<WriteOutcome, WriteError> {
                Err(WriteError::Rejected("test".into()))
            }
            fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
                Ok(ConfirmResult::ReadOnly)
            }
            fn link_alive(&self) -> bool {
                true
            }
        }

        let mut worker = selector_worker();
        let mut probe = BatteryProbe(vec![Some(80), Some(80), Some(80), Some(80), Some(79)]);

        // 第一次读数只建立基线；之后再读到同值才累计。
        for _ in 0..BATTERY_SLOW_AFTER {
            worker.handle_battery(&mut probe, ReadMode::BatteryOnly);
        }
        assert_eq!(worker.read.battery_unchanged, 2);
        let before = Instant::now();
        worker.handle_battery(&mut probe, ReadMode::BatteryOnly);
        assert_eq!(worker.read.battery_unchanged, BATTERY_SLOW_AFTER);
        assert!(
            worker.read.next_battery >= before + BATTERY_SLOW_EVERY,
            "连续同值应退避到 60s"
        );

        let before = Instant::now();
        worker.handle_battery(&mut probe, ReadMode::BatteryOnly);
        assert_eq!(worker.read.battery_unchanged, 0, "读数变化必须重置退避");
        assert!(
            worker.read.next_battery < before + BATTERY_SLOW_EVERY,
            "变化后的下一轮回到 20s"
        );

        // 配置页即使连续同值也保持 20s，避免用户正在看电量时读到旧值。
        worker.read.battery_unchanged = BATTERY_SLOW_AFTER;
        worker.read.last_battery = Some(70);
        let mut full_probe = BatteryProbe(vec![Some(70)]);
        let before = Instant::now();
        worker.handle_battery(&mut full_probe, ReadMode::Full);
        assert_eq!(worker.read.battery_unchanged, BATTERY_SLOW_AFTER + 1);
        assert!(
            worker.read.next_battery < before + BATTERY_SLOW_EVERY,
            "Full 模式不能退避"
        );

        // 设备明确不提供电量：5 分钟内不必再问。
        let mut absent = BatteryProbe(vec![None]);
        let before = Instant::now();
        worker.handle_battery(&mut absent, ReadMode::BatteryOnly);
        assert!(
            worker.read.next_battery >= before + BATTERY_ABSENT_EVERY,
            "没有电量读数时走长退避"
        );
    }

    /// 配置页只该让当前设备高频刷新；其他设备继续摘要频率，避免打开一台
    /// 设备的配置页就把所有设备的 EEPROM 都反复叫醒。
    #[test]
    fn full_read_mode_is_scoped_to_the_open_device() {
        let mut manager = test_manager();
        manager
            .entries
            .push(read_only_entry("c:a", "键盘 A", ConnectionType::Wired));
        manager
            .entries
            .push(read_only_entry("c:b", "键盘 B", ConnectionType::Wired));
        let a = manager.entries[0].info.id.clone();

        manager.set_read_mode(ReadMode::Full, Some(&a));
        assert_eq!(manager.entries[0].read_mode.load(Ordering::Relaxed), 2);
        assert_eq!(manager.entries[1].read_mode.load(Ordering::Relaxed), 1);

        manager.set_read_mode(ReadMode::BatteryOnly, None);
        assert_eq!(manager.entries[0].read_mode.load(Ordering::Relaxed), 0);
        assert_eq!(manager.entries[1].read_mode.load(Ordering::Relaxed), 0);
    }

    /// 进入 Full（打开配置页/窗口重新聚焦）立刻发一次只读 Refresh，
    /// 否则 worker 还按上一模式的 20s 节奏睡；策略没变时不能重复发。
    #[test]
    fn entering_full_mode_requests_an_immediate_refresh() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.state.snap = Some(Arc::new(Snapshot::default()));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        let (_msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);
        let id = DeviceId(Arc::from("c:abc"));

        manager.set_read_mode(ReadMode::Full, Some(&id));
        let queued = cmd_rx.try_recv().expect("进入 Full 应发送 Refresh");
        assert!(matches!(queued.cmd, Cmd::Refresh), "刷新不能伪装成写入");

        manager.set_read_mode(ReadMode::Full, Some(&id));
        assert!(cmd_rx.try_recv().is_err(), "策略未变不能重复刷新");
    }

    /// 鼠标休眠时电量轮询会一遍遍返回同一个错误；日志只在内容变化时写一条，
    /// 否则 1 MB 的滚动日志会被噪音冲掉。恢复正常后要能重新记录。
    #[test]
    fn repeated_background_errors_are_logged_once() {
        let mut last = None;
        assert!(is_new_error(&mut last, "设备无响应（超时）"));
        assert!(!is_new_error(&mut last, "设备无响应（超时）"));
        assert!(is_new_error(&mut last, "读取应答失败"));
        assert!(!is_new_error(&mut last, "读取应答失败"));
        // 成功一轮后清空，下一次失败仍然要留下痕迹。
        last = None;
        assert!(is_new_error(&mut last, "设备无响应（超时）"));
    }

    /// 一次失败后按 250/500ms 快速重试；预算耗尽后转为低频，但调度仍然
    /// 存在（离线只由句柄失效决定，不由读取失败决定）。
    #[test]
    fn read_failures_back_off_then_slow_down() {
        let t0 = Instant::now();
        let mut schedule = SyncSchedule::new(t0);
        assert!(schedule.due(t0, ReadMode::Full, false, false));
        assert!(!schedule.failed(t0, ReadMode::Full));
        assert_eq!(schedule.next_due(ReadMode::Full), Some(t0 + READ_RETRY[0]));

        let t1 = t0 + READ_RETRY[0];
        assert!(schedule.due(t1, ReadMode::Full, false, false));
        assert!(!schedule.failed(t1, ReadMode::Full));
        assert_eq!(schedule.next_due(ReadMode::Full), Some(t1 + READ_RETRY[1]));

        let t2 = t1 + READ_RETRY[1];
        assert!(schedule.failed(t2, ReadMode::Full));
        assert!(schedule.slow);
        assert_eq!(schedule.next_due(ReadMode::Full), Some(t2 + SLOW_FULL));
        assert!(schedule.due(t2 + SLOW_FULL, ReadMode::Full, false, false));
    }

    /// 成功读取后唤醒期限必须是“下一次周期”，不能是“现在”，否则采集
    /// 线程会在整个周期内空转。
    #[test]
    fn successful_read_schedules_the_next_period_not_now() {
        let t0 = Instant::now();
        let mut schedule = SyncSchedule::new(t0);
        schedule.ok(t0);
        assert_eq!(schedule.next_due(ReadMode::Full), Some(t0 + FULL_EVERY));
        assert_eq!(schedule.next_due(ReadMode::BatteryOnly), None);
    }

    /// 浮窗模式没有周期全量读，但失败后的恢复重试仍要发生。
    #[test]
    fn retries_still_happen_in_battery_only_mode() {
        let t0 = Instant::now();
        let mut schedule = SyncSchedule::new(t0);
        schedule.ok(t0);
        assert!(!schedule.due(t0, ReadMode::BatteryOnly, false, false));
        schedule.failed(t0, ReadMode::BatteryOnly);
        assert!(schedule.due(t0 + READ_RETRY[0], ReadMode::BatteryOnly, false, false));
    }

    /// 手动刷新可以提前发起，但不能绕过失败退避。
    #[test]
    fn refresh_cannot_bypass_the_read_backoff() {
        let t0 = Instant::now();
        let mut schedule = SyncSchedule::new(t0);
        schedule.failed(t0, ReadMode::Full);
        assert!(!schedule.due(t0 + READ_RETRY[0] / 2, ReadMode::Full, true, false));
        assert!(schedule.due(t0 + READ_RETRY[0], ReadMode::Full, true, false));
    }

    /// 被合并替代的命令也必须拿到结果，界面不能一直等。
    #[test]
    fn coalescing_reports_superseded_commands() {
        let mut cmds = vec![
            QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(250),
            },
            QueuedCmd {
                seq: 2,
                cmd: Cmd::Polling(500),
            },
            QueuedCmd {
                seq: 3,
                cmd: Cmd::Motion(true),
            },
        ];
        let superseded = coalesce_tagged(&mut cmds);
        assert_eq!(cmds.len(), 2);
        assert_eq!(superseded, vec![(1, CmdOutcome::Superseded)]);
    }

    /// 驱动 panic 时也要复位；嵌套守卫必须先归零计数，外层排空守卫仍算忙。
    #[test]
    fn busy_guard_counts_nested_borrows() {
        let flag = Arc::new(AtomicUsize::new(0));
        {
            let _outer = BusyGuard::new(&flag);
            assert!(flag.load(Ordering::Relaxed) > 0);
            {
                let _inner = BusyGuard::new(&flag);
                assert_eq!(flag.load(Ordering::Relaxed), 2);
            }
            assert_eq!(
                flag.load(Ordering::Relaxed),
                1,
                "内层结束不能清掉外层排空守卫"
            );
        }
        assert_eq!(flag.load(Ordering::Relaxed), 0);
    }

    /// 退出时发送端先被丢弃；已经排队的命令仍要取出来执行，不能因为通道
    /// 断开就连同已取出的这一批一起丢掉。
    #[test]
    fn queued_commands_survive_a_closed_sender() {
        let (tx, rx) = mpsc::channel();
        tx.send(QueuedCmd {
            seq: 1,
            cmd: Cmd::Polling(500),
        })
        .expect("queue polling");
        tx.send(QueuedCmd {
            seq: 2,
            cmd: Cmd::Activate(1),
        })
        .expect("queue activate");
        let first = rx.recv().expect("first command");
        drop(tx);
        let cmds = drain_queue(&rx, Some(first));
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0].cmd, Cmd::Polling(500)));
        assert!(matches!(cmds[1].cmd, Cmd::Activate(1)));
    }

    /// 调度延迟超过原来的 20ms 采样窗口时，已排队写入仍要获得完整收尾预算。
    #[test]
    fn shutdown_waits_for_pending_writes_before_the_worker_is_busy() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let busy = Arc::new(AtomicUsize::new(0));
        let worker_busy = busy.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        entry.tx = Some(cmd_tx);
        entry.busy = Some(busy);
        entry.join = Some(std::thread::spawn(move || {
            let queued = cmd_rx.recv().expect("应收到待写命令");
            assert!(matches!(queued.cmd, Cmd::Polling(500)));
            assert!(cmd_rx.recv().is_err(), "退出应关闭命令通道");
            std::thread::sleep(SHUTDOWN_WAIT + Duration::from_millis(100));
            let _busy = BusyGuard::new(&worker_busy);
            std::thread::sleep(Duration::from_millis(80));
            worker_finished.store(true, Ordering::SeqCst);
        }));
        manager.entries.push(entry);
        manager.send(&DeviceId(Arc::from("c:abc")), Cmd::Polling(500));

        manager.shutdown();

        assert!(
            finished.load(Ordering::SeqCst),
            "worker 尚未进入 busy 不能把已排队写入的预算缩短为 1.5 秒"
        );
        assert!(manager.entries.is_empty());
    }

    /// 写入已确认但驱动仍需延迟落盘时，UI 已清空在途状态也不能缩短收尾预算。
    #[test]
    fn shutdown_waits_for_delayed_flush_after_a_confirmed_write() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.spec = driver::profile(0x046D, 0xC53F)
            .expect("G304 应有注册资料")
            .driver;
        assert!(entry.spec.is_some_and(|spec| spec.writable));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let (confirmed_tx, confirmed_rx) = mpsc::channel();
        let busy = Arc::new(AtomicUsize::new(0));
        let worker_busy = busy.clone();
        let flushed = Arc::new(AtomicBool::new(false));
        let worker_flushed = flushed.clone();
        entry.tx = Some(cmd_tx);
        entry.rx = Some(msg_rx);
        entry.busy = Some(busy.clone());
        entry.join = Some(std::thread::spawn(move || {
            let mut probe = FlushProbe {
                flushed: worker_flushed,
                error: None,
            };
            let queued = cmd_rx.recv().expect("应收到切档命令");
            assert!(matches!(queued.cmd, Cmd::Activate(1)));
            assert_eq!(
                probe.apply(queued.cmd, &mut Snapshot::default()),
                Ok(WriteOutcome::Confirmed)
            );
            msg_tx
                .send(DeviceMsg::Results(vec![(
                    queued.seq,
                    CmdOutcome::Confirmed,
                )]))
                .unwrap();
            confirmed_tx.send(()).unwrap();
            assert!(cmd_rx.recv().is_err(), "退出应关闭命令通道");
            std::thread::sleep(SHUTDOWN_WAIT + Duration::from_millis(100));
            let _busy = BusyGuard::new(&worker_busy);
            probe.flush().expect("延迟落盘应完成");
        }));
        manager.entries.push(entry);
        manager.send(&DeviceId(Arc::from("c:abc")), Cmd::Activate(1));
        confirmed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("切档应先确认");
        manager.poll();
        assert!(!manager.list()[0].state.writing);
        assert!(!manager.list()[0].state.pending_confirm);
        assert!(manager.list()[0].unacked.is_empty());
        assert_eq!(busy.load(Ordering::Relaxed), 0);

        manager.shutdown();

        assert!(
            flushed.load(Ordering::SeqCst),
            "运行值已确认不能让仍在驱动内的延迟落盘被提前终止"
        );
    }

    /// 枚举结果走通道回到 UI 线程：结果没到之前保持"扫描中"，到了以后结束
    /// 扫描并报告列表变化。异步枚举的关键就是这个状态机。
    #[test]
    fn scan_results_are_applied_when_they_arrive() {
        let (tx, rx) = mpsc::channel();
        let mut manager = test_manager();
        manager.scan_rx = Some(rx);
        assert!(manager.is_scanning());
        assert!(!manager.poll(), "结果还没到，不该报告列表变化");
        tx.send(Ok(Vec::new())).expect("send scan result");
        assert!(manager.poll());
        assert!(!manager.is_scanning());
        assert!(manager.list().is_empty());
        assert!(
            manager.last_scan_completed().is_some(),
            "结果合并后才算扫描完成"
        );
        assert!(manager.last_scan_failed().is_none());
    }

    /// 枚举线程崩溃/断开不是扫描完成：不能刷新“已更新”，界面要能看到失败。
    #[test]
    fn failed_scan_is_not_marked_completed() {
        let (tx, rx) = mpsc::channel();
        let mut manager = test_manager();
        manager.scan_rx = Some(rx);
        drop(tx);
        assert!(manager.poll());
        assert!(!manager.is_scanning());
        assert!(manager.last_scan_failed().is_some());
        assert!(manager.last_scan_completed().is_none());
        assert!(!manager.auto_detect_enabled(), "测试管理器没有订阅");
    }

    /// 枚举失败（SetupAPI 报错）不能当成“设备都已移除”：现有列表必须保留，
    /// 只显示扫描失败。
    #[test]
    fn failed_enumerate_keeps_the_device_list() {
        let (tx, rx) = mpsc::channel();
        let mut manager = test_manager();
        manager.entries.push(read_only_entry(
            "c:abc",
            "通用有线键盘",
            ConnectionType::Wired,
        ));
        manager.scan_rx = Some(rx);
        tx.send(Err("枚举 HID 接口中断（错误码 5）".to_string()))
            .expect("send scan error");
        assert!(manager.poll());
        assert!(!manager.is_scanning());
        assert_eq!(manager.list().len(), 1, "枚举失败不能移除现有设备");
        assert!(manager.last_scan_failed().is_some());
        assert!(manager.last_scan_completed().is_none());
    }

    /// 插拔事件等待合并窗口的 400ms 也是“检测中”，首页/浮窗要给出反馈。
    #[test]
    fn pending_hotplug_window_counts_as_scanning() {
        let mut manager = test_manager();
        manager.dirty.store(true, Ordering::Relaxed);
        assert!(!manager.poll());
        assert!(manager.dirty_since.is_some());
        assert!(manager.is_scanning());
        assert!(manager.pending_scan_in().is_some());
    }

    fn test_manager() -> DeviceManager {
        DeviceManager {
            entries: Vec::new(),
            demo: false,
            ctx: egui::Context::default(),
            mode: ReadMode::Summary,
            focused: None,
            scan_rx: None,
            rescan_queued: None,
            scan_manual: false,
            dirty: Arc::new(AtomicBool::new(false)),
            dirty_since: None,
            last_scan_completed: None,
            last_scan_failed: None,
            _watch: None,
            retired: Vec::new(),
        }
    }

    fn found_device(id: &str, model: &str, connection: ConnectionType) -> hid::HidDevice {
        hid::HidDevice {
            id: id.to_string(),
            physical: id.to_string(),
            path: vec![0x5c, 0, 0],
            vid: 0x258A,
            pid: 0x010C,
            brand: "BY Tech".to_string(),
            model: model.to_string(),
            product: model.to_string(),
            usage_page: 0x0001,
            usage: 0x0006,
            input_report_len: 9,
            output_report_len: 9,
            collections: Vec::new(),
            kind: DeviceType::Keyboard,
            connection,
            // 只读设备：reconcile 不会给它起采集线程，测试里没有副作用。
            driver: None,
            evidence: None,
            writable: false,
            limits: Limits::default(),
            reason: None,
        }
    }

    fn read_only_entry(id: &str, model: &str, connection: ConnectionType) -> Entry {
        Entry {
            info: DeviceInfo {
                id: DeviceId(Arc::from(id)),
                brand: "BY Tech".to_string(),
                model: model.to_string(),
                unit_id: None,
                kind: DeviceType::Keyboard,
                connection,
                has_config: false,
                writable: false,
                evidence: None,
                limits: Limits::default(),
                reason: None,
            },
            state: DeviceState::default(),
            sent: 0,
            unacked: BTreeSet::new(),
            path: None,
            spec: None,
            restarts: 0,
            last_restart: None,
            busy: None,
            read_mode: Arc::new(AtomicU8::new(ReadMode::Summary as u8)),
            tx: None,
            rx: None,
            join: None,
            abort: None,
            needs_start: false,
            reconnect_note: None,
        }
    }

    /// 用真实注册规格与假消息通道检查权限接管，不启动 HID 采集线程。
    fn receiver_manager() -> (DeviceManager, mpsc::Sender<DeviceMsg>) {
        let mut manager = test_manager();
        let mut entry = read_only_entry(
            "c:receiver",
            "Lightspeed 接收器",
            ConnectionType::Wireless24G,
        );
        entry.info.kind = DeviceType::Receiver;
        entry.info.has_config = true;
        entry.info.evidence = Some(Verification::Imported);
        entry.spec = driver::profile(0x046D, 0xC539).and_then(|profile| profile.driver);
        let (tx, rx) = mpsc::channel();
        entry.rx = Some(rx);
        manager.entries.push(entry);
        (manager, tx)
    }

    /// 实际能力可以恢复初始只读，也可以撤销写入；旧布尔值不能成为永久门槛。
    #[test]
    fn receiver_permission_follows_each_accepted_snapshot() {
        let (mut manager, messages) = receiver_manager();
        assert!(!manager.list()[0].info.writable);
        let writable = driver::Caps {
            dpi: driver::Access::READ_WRITE,
            battery: driver::Access::READ_ONLY,
            ..driver::Caps::default()
        };
        for (caps, expected) in [
            (writable, true),
            (writable.read_only(), false),
            (writable, true),
        ] {
            messages
                .send(DeviceMsg::Snapshot {
                    snap: Snapshot {
                        model: "PRO Wireless Gaming Mouse".into(),
                        unit_id: Some("00112233".into()),
                        caps,
                        dpi: vec![800],
                        dpi_current: Some(800),
                        stage_count: 1,
                        ..Snapshot::default()
                    },
                    settled: 0,
                })
                .unwrap();
            manager.poll();
            assert_eq!(manager.list()[0].info.writable, expected);
        }
    }

    /// 旧快照不能恢复权限，只有当前编辑已结算的快照才可授权。
    #[test]
    fn stale_receiver_snapshot_does_not_unlock_writes() {
        let (mut manager, messages) = receiver_manager();
        manager.entries[0].sent = 1;
        let snap = Snapshot {
            caps: driver::Caps::MOUSE_DPI,
            ..Snapshot::default()
        };
        messages
            .send(DeviceMsg::Snapshot {
                snap: snap.clone(),
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].info.writable);
        messages
            .send(DeviceMsg::Snapshot { snap, settled: 1 })
            .unwrap();
        manager.poll();
        assert!(manager.list()[0].info.writable);
    }

    /// 撤销权限不等编辑结算，旧快照仍不能覆盖参数或重新授权。
    #[test]
    fn stale_read_only_receiver_snapshot_withdraws_permission_immediately() {
        let (mut manager, messages) = receiver_manager();
        let original = Snapshot {
            model: "PRO Wireless Gaming Mouse".into(),
            unit_id: Some("00112233".into()),
            caps: driver::Caps::MOUSE_DPI,
            dpi: vec![800],
            dpi_current: Some(800),
            stage_count: 1,
            ..Snapshot::default()
        };
        messages
            .send(DeviceMsg::Snapshot {
                snap: original.clone(),
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(manager.list()[0].info.writable);
        manager.entries[0].sent = 1;

        let mut readonly = original.clone();
        readonly.caps = readonly.caps.read_only();
        readonly.unit_id = Some("44556677".into());
        readonly.dpi = vec![400];
        readonly.dpi_current = Some(400);
        messages
            .send(DeviceMsg::Snapshot {
                snap: readonly,
                settled: 0,
            })
            .unwrap();
        manager.poll();
        let entry = &manager.list()[0];
        assert!(!entry.info.writable, "撤销不能被未结算编辑阻挡");
        assert_eq!(entry.state.snap.as_ref().unwrap().current_dpi(), Some(800));
        assert_eq!(entry.info.unit_id.as_deref(), Some("00112233"));

        let mut updated = original;
        updated.unit_id = Some("44556677".into());
        updated.dpi = vec![1600];
        updated.dpi_current = Some(1600);
        messages
            .send(DeviceMsg::Snapshot {
                snap: updated.clone(),
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].info.writable, "旧可写快照不能重新授权");
        assert_eq!(
            manager.list()[0].state.snap.as_ref().unwrap().current_dpi(),
            Some(800)
        );

        messages
            .send(DeviceMsg::Snapshot {
                snap: updated,
                settled: 1,
            })
            .unwrap();
        manager.poll();
        let entry = &manager.list()[0];
        assert!(entry.info.writable, "当前快照才能重新授权");
        assert_eq!(entry.state.snap.as_ref().unwrap().current_dpi(), Some(1600));
        assert_eq!(entry.info.unit_id.as_deref(), Some("44556677"));
    }

    /// 驱动的只读规格不能被快照里的写位覆盖。
    #[test]
    fn receiver_snapshot_cannot_override_a_read_only_spec() {
        let (mut manager, messages) = receiver_manager();
        manager.entries[0].spec.as_mut().unwrap().writable = false;
        messages
            .send(DeviceMsg::Snapshot {
                snap: Snapshot {
                    caps: driver::Caps::MOUSE_DPI,
                    ..Snapshot::default()
                },
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].info.writable);
    }

    /// 已验证型号的元数据策略保留，动态接管只针对有无线型号约束的布局。
    #[test]
    fn receiver_permission_update_does_not_change_g304_metadata_policy() {
        let (mut manager, messages) = receiver_manager();
        manager.entries[0].spec =
            driver::profile(0x046D, 0xC53F).and_then(|profile| profile.driver);
        manager.entries[0].info.writable = true;
        messages
            .send(DeviceMsg::Snapshot {
                snap: Snapshot::default(),
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(manager.list()[0].info.writable);
    }

    /// 逻辑会话失效后立即撤销旧权限，重开期间不能把旧快照当成新配对的授权。
    #[test]
    fn receiver_disconnect_withdraws_old_write_permission() {
        let (mut manager, messages) = receiver_manager();
        assert!(manager.list()[0].is_receiver_bound());
        messages
            .send(DeviceMsg::Snapshot {
                snap: Snapshot {
                    caps: driver::Caps::MOUSE_DPI,
                    ..Snapshot::default()
                },
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert!(manager.list()[0].info.writable);
        messages
            .send(DeviceMsg::Link(Link::Offline("配对身份变化".into())))
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].info.writable);
        messages.send(DeviceMsg::Link(Link::Connecting)).unwrap();
        manager.poll();
        assert!(!manager.list()[0].info.writable, "重新获得快照后才可授权");
    }

    /// 已绑定鼠标的形态由协议确定，设备别名不必包含英文 mouse。
    #[test]
    fn bound_receiver_alias_is_displayed_as_a_mouse() {
        let (mut manager, messages) = receiver_manager();
        messages
            .send(DeviceMsg::Snapshot {
                snap: Snapshot {
                    model: "G Pro Wireless".into(),
                    caps: driver::Caps::MOUSE_DPI,
                    unit_id: Some("AABBCCDD".into()),
                    ..Snapshot::default()
                },
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert_eq!(manager.list()[0].info.kind, DeviceType::Mouse);
    }

    /// 一台复合设备插上会连着报好几条接口通知；它们必须合成一轮扫描，而且
    /// 要等最后一波事件过去再扫（否则扫到的是半注册状态）。
    #[test]
    fn hotplug_events_are_coalesced_into_one_scan() {
        let mut manager = test_manager();
        for _ in 0..5 {
            manager.dirty.store(true, Ordering::Relaxed);
            assert!(!manager.hotplug_due(), "窗口没关就扫，等于每条通知扫一遍");
        }
        assert!(manager.pending_scan_in().is_some());
        // 窗口已过（不想在测试里真睡 400 ms，直接把起点往前挪）。
        manager.dirty_since = Some(ago(HOTPLUG_DEBOUNCE));
        assert!(manager.hotplug_due());
        assert!(!manager.hotplug_due(), "扫过一轮之后没有新事件，不该再扫");
        assert!(manager.pending_scan_in().is_none());
    }

    /// 没有通知时不该自己扫：`pending_scan_in` 是界面用的提前重绘量，一直
    /// 有值会让界面不停重绘。
    #[test]
    fn no_hotplug_event_means_no_scan() {
        let mut manager = test_manager();
        assert!(!manager.hotplug_due());
        assert!(manager.pending_scan_in().is_none());
    }

    /// 三模键盘从有线切到 2.4G：container id 不变，但连接方式必须跟着换，
    /// 不然线拔了首页还写着"有线"。
    #[test]
    fn reconcile_refreshes_the_identity_of_a_kept_entry() {
        let mut manager = test_manager();
        manager.entries.push(read_only_entry(
            "c:abc",
            "通用有线键盘",
            ConnectionType::Wired,
        ));
        manager.reconcile(
            vec![found_device("c:abc", "F87", ConnectionType::Wireless24G)],
            false,
        );
        assert_eq!(manager.entries.len(), 1);
        assert_eq!(
            manager.entries[0].info.connection,
            ConnectionType::Wireless24G
        );
        assert_eq!(manager.entries[0].info.model, "F87");
    }

    /// 拔掉的设备必须从列表里消失——这就是"键盘拔了卡片还在"的根因。
    #[test]
    fn reconcile_drops_devices_that_are_gone() {
        let mut manager = test_manager();
        manager.entries.push(read_only_entry(
            "c:abc",
            "通用有线键盘",
            ConnectionType::Wired,
        ));
        manager.reconcile(Vec::new(), false);
        assert!(manager.entries.is_empty());
    }

    /// 旧采集线程还没退出时，即使用户显式重扫也不能启动新 worker：两个
    /// 线程同时打开设备会交错写入。超过等待期限也不行，必须等线程结束。
    #[test]
    fn reconcile_never_takes_over_a_running_retired_worker() {
        let mut manager = test_manager();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let join = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        manager.retired.push(RetiredWorker {
            id: DeviceId(Arc::from("c:abc")),
            // 只读设备没有采集线程，也就没有路径；这条用例靠 id 命中。
            path: None,
            join,
            busy: None,
            // 已经等了超过期限：旧实现会在这里强制重建。
            since: ago(RETIRED_WAIT_LIMIT),
            warned: false,
        });

        let profile = crate::driver::profile(0x24AE, 0x1214).expect("VT1 接收器");
        let mut dev = found_device("c:abc", "VT1 Pro", ConnectionType::Wireless24G);
        dev.vid = 0x24AE;
        dev.pid = 0x1214;
        dev.driver = profile.driver;
        manager.reconcile(vec![dev], true);

        let entry = &manager.list()[0];
        assert!(entry.tx.is_none(), "旧线程退出前不能启动新 worker");
        assert!(entry.needs_start, "旧线程结束后要自动接续");

        let _ = release_tx.send(());
        for r in manager.retired.drain(..) {
            let _ = r.join.join();
        }
    }

    /// 同一个物理接口的 id 可能从 container id 回退成父节点 id（container
    /// 信息缺失时）。只按 id 判断会当场放行第二个采集线程，两个线程同时
    /// 打开同一路径、交错写 EEPROM。路径相同就必须继续等。
    #[test]
    fn identity_fallback_still_waits_for_the_old_worker() {
        let mut manager = test_manager();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let join = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let path = vec![0x5c, 0, 0];
        manager.retired.push(RetiredWorker {
            id: DeviceId(Arc::from("c:abc")),
            path: Some(path.clone()),
            join,
            busy: None,
            since: Instant::now(),
            warned: false,
        });

        let profile = crate::driver::profile(0x24AE, 0x1214).expect("VT1 接收器");
        let mut dev = found_device("parent:receiver", "VT1 Pro", ConnectionType::Wireless24G);
        dev.path = path;
        dev.vid = 0x24AE;
        dev.pid = 0x1214;
        dev.driver = profile.driver;
        manager.reconcile(vec![dev], true);

        let entry = &manager.list()[0];
        assert_ne!(
            entry.info.id, manager.retired[0].id,
            "这条用例要求 id 已经变了"
        );
        assert!(
            entry.tx.is_none(),
            "同一路径的旧线程退出前不能启动新 worker"
        );
        assert!(entry.needs_start, "旧线程结束后要自动接续");
        assert!(
            DeviceManager::is_retired_interface(entry, &manager.retired[0]),
            "回收结束时必须能找回这个条目并接续"
        );

        let _ = release_tx.send(());
        for r in manager.retired.drain(..) {
            let _ = r.join.join();
        }
    }

    /// 已经有了快照（设备自报的真实型号），就别让型号表里的占位名把它盖
    /// 回去；连接方式仍然要刷新。
    #[test]
    fn reconcile_keeps_a_snapshot_derived_model() {
        let mut manager = test_manager();
        let mut entry = read_only_entry(
            "c:abc",
            "G304 Lightspeed Wireless Gaming Mouse",
            ConnectionType::Wired,
        );
        entry.state.snap = Some(Arc::new(Snapshot::default()));
        entry.info.kind = DeviceType::Mouse;
        manager.entries.push(entry);
        manager.reconcile(
            vec![found_device("c:abc", "接收器", ConnectionType::Wireless24G)],
            false,
        );
        assert_eq!(
            manager.entries[0].info.model,
            "G304 Lightspeed Wireless Gaming Mouse"
        );
        assert_eq!(manager.entries[0].info.kind, DeviceType::Mouse);
        assert_eq!(
            manager.entries[0].info.connection,
            ConnectionType::Wireless24G
        );
    }

    /// 切档和改当前档时，本地的运行态值必须立刻跟上：`current_dpi()`
    /// 优先读 `dpi_current`，只改 `dpi`/`stage_active` 会让摘要继续显示旧值。
    #[test]
    fn optimistic_dpi_updates_the_live_value() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.state.snap = Some(Arc::new(Snapshot {
            dpi: vec![400, 800, 1600],
            stage_count: 3,
            stage_active: 0,
            dpi_current: Some(400),
            ..Snapshot::default()
        }));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        manager.entries.push(entry);
        let id = DeviceId(Arc::from("c:abc"));

        manager.send(&id, Cmd::Activate(2));
        assert_eq!(
            manager.entries[0]
                .state
                .snap
                .as_ref()
                .unwrap()
                .current_dpi(),
            Some(1600)
        );

        manager.send(&id, Cmd::Dpi(2, 1800));
        assert_eq!(
            manager.entries[0]
                .state
                .snap
                .as_ref()
                .unwrap()
                .current_dpi(),
            Some(1800)
        );
    }

    /// 写命令发出到采集线程回报之间算“写入中”；结果回来就结束，失败由
    /// `last_error` 表达，不继续挂着写入状态。
    #[test]
    fn writing_flag_tracks_the_worker_result() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.state.snap = Some(Arc::new(Snapshot::default()));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);

        let id = DeviceId(Arc::from("c:abc"));
        manager.send(&id, Cmd::Polling(500));
        assert!(manager.list()[0].state.writing, "写命令发出后应为写入中");
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500)
            })
        ));

        msg_tx
            .send(DeviceMsg::Results(vec![(1, CmdOutcome::Confirmed)]))
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].state.writing, "结果回来应结束写入中");
    }

    /// 失败与后续成功分属不同消息或不同帧时，同一段在途写入都要保留失败。
    #[test]
    fn later_results_keep_the_failure_of_pending_writes() {
        for poll_between in [false, true] {
            let mut manager = test_manager();
            let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
            let (cmd_tx, _cmd_rx) = mpsc::channel();
            let (msg_tx, msg_rx) = mpsc::channel();
            entry.tx = Some(cmd_tx);
            entry.rx = Some(msg_rx);
            manager.entries.push(entry);
            let id = DeviceId(Arc::from("c:abc"));
            manager.send(&id, Cmd::Polling(500));
            manager.send(&id, Cmd::Motion(true));
            msg_tx
                .send(DeviceMsg::Results(vec![(
                    1,
                    CmdOutcome::Failed("回报率写入失败".into()),
                )]))
                .unwrap();
            if poll_between {
                manager.poll();
                assert!(manager.list()[0].state.writing);
            }
            msg_tx
                .send(DeviceMsg::Results(vec![(2, CmdOutcome::Confirmed)]))
                .unwrap();
            manager.poll();

            assert!(!manager.list()[0].state.writing);
            assert_eq!(
                manager.list()[0].state.last_error.as_deref(),
                Some("回报率写入失败"),
                "另一批成功不能清掉前一批失败，poll_between={poll_between}"
            );

            manager.send(&id, Cmd::Polling(500));
            msg_tx
                .send(DeviceMsg::Results(vec![(3, CmdOutcome::Confirmed)]))
                .unwrap();
            manager.poll();
            assert!(
                manager.list()[0].state.last_error.is_none(),
                "上一段写入结算后，新写入应能恢复正常状态"
            );
        }
    }

    /// 后续编辑仍加入未结算的写入序列时，不能在发送阶段清掉已有失败。
    #[test]
    fn continued_edits_keep_the_failure_until_the_queue_settles() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);
        let id = DeviceId(Arc::from("c:abc"));
        manager.send(&id, Cmd::Polling(500));
        manager.send(&id, Cmd::Motion(true));
        msg_tx
            .send(DeviceMsg::Results(vec![(
                1,
                CmdOutcome::Failed("回报率写入失败".into()),
            )]))
            .unwrap();
        manager.poll();

        manager.send(&id, Cmd::Line(true));

        assert_eq!(
            manager.list()[0].state.last_error.as_deref(),
            Some("回报率写入失败")
        );
        msg_tx
            .send(DeviceMsg::Results(vec![
                (2, CmdOutcome::Confirmed),
                (3, CmdOutcome::Confirmed),
            ]))
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].state.writing);
        assert_eq!(
            manager.list()[0].state.last_error.as_deref(),
            Some("回报率写入失败")
        );
    }

    /// 提交只是阶段反馈：确认回来之前命令还没结算，界面不能提前结束
    /// “写入中”，否则一次确认失败会悄悄跳过“还在写”的展示。
    #[test]
    fn awaiting_confirm_keeps_the_command_in_flight() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.state.snap = Some(Arc::new(Snapshot::default()));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);

        let id = DeviceId(Arc::from("c:abc"));
        manager.send(&id, Cmd::Polling(500));

        msg_tx
            .send(DeviceMsg::Write {
                pending_confirm: true,
                unconfirmed: false,
                reread: false,
            })
            .unwrap();
        msg_tx
            .send(DeviceMsg::Results(vec![(1, CmdOutcome::AwaitingConfirm)]))
            .unwrap();
        manager.poll();
        assert!(manager.list()[0].state.writing, "确认前仍应算写入中");
        assert!(manager.list()[0].state.pending_confirm);
        assert_eq!(
            manager.list()[0].unacked.len(),
            1,
            "阶段反馈不能把命令从在途集合里摘掉"
        );

        msg_tx
            .send(DeviceMsg::Results(vec![(1, CmdOutcome::Confirmed)]))
            .unwrap();
        manager.poll();
        assert!(!manager.list()[0].state.writing);
        assert!(manager.list()[0].unacked.is_empty());
    }

    /// 电量是独立心跳：它不能清掉用户操作产生的写入失败。
    #[test]
    fn battery_updates_keep_write_errors() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.state.last_error = Some("写入失败".into());
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);

        msg_tx.send(DeviceMsg::Battery(71)).unwrap();
        manager.poll();
        let state = &manager.list()[0].state;
        assert_eq!(state.battery, Some(71));
        assert_eq!(
            state.last_error.as_deref(),
            Some("写入失败"),
            "电量更新不能清掉写入失败"
        );
    }

    /// 旧快照不能覆盖更新的用户编辑；已结算的快照才可以应用。
    #[test]
    fn stale_snapshot_does_not_undo_a_newer_edit() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.state.snap = Some(Arc::new(Snapshot::default()));
        let (cmd_tx, _cmd_rx) = mpsc::channel();
        entry.tx = Some(cmd_tx);
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);

        let id = DeviceId(Arc::from("c:abc"));
        manager.send(&id, Cmd::Polling(500));

        let old = Snapshot {
            polling_hz: 125,
            ..Snapshot::default()
        };
        msg_tx
            .send(DeviceMsg::Snapshot {
                snap: old,
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert_eq!(
            manager.list()[0].state.snap.as_ref().map(|s| s.polling_hz),
            Some(500),
            "读取发生在编辑之前的快照必须丢弃，保留乐观值"
        );

        let fresh = Snapshot {
            polling_hz: 250,
            ..Snapshot::default()
        };
        msg_tx
            .send(DeviceMsg::Snapshot {
                snap: fresh,
                settled: 1,
            })
            .unwrap();
        manager.poll();
        assert_eq!(
            manager.list()[0].state.snap.as_ref().map(|s| s.polling_hz),
            Some(250)
        );
    }

    /// 线程重建成功不等于重连完成：打开设备、读回配置仍可能失败，
    /// “已重新连接并重读配置”必须等第一份成功快照。
    #[test]
    fn reconnect_note_waits_for_first_snapshot() {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        let note = "采集线程异常退出，2 条命令结果未知".to_string();
        entry.state.last_error = Some(note.clone());
        entry.reconnect_note = Some(note.clone());
        let (msg_tx, msg_rx) = mpsc::channel();
        entry.rx = Some(msg_rx);
        manager.entries.push(entry);

        msg_tx.send(DeviceMsg::Sync(SyncState::default())).unwrap();
        manager.poll();
        assert_eq!(
            manager.list()[0].state.last_error.as_deref(),
            Some(note.as_str()),
            "首份快照之前不能宣称已重新连接"
        );

        msg_tx
            .send(DeviceMsg::Snapshot {
                snap: Snapshot::default(),
                settled: 0,
            })
            .unwrap();
        manager.poll();
        assert_eq!(
            manager.list()[0].state.last_error.as_deref(),
            Some(format!("{note}；已重新连接并重读配置").as_str())
        );
    }

    /// 首帧读取失败一次、随后恢复的假驱动：验证超时不会把设备切成离线，
    /// 恢复后命令仍能正常结算。
    struct FlakyProbe {
        snapshots: u8,
        applied: Arc<AtomicU8>,
    }

    impl Driver for FlakyProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            self.snapshots += 1;
            if self.snapshots == 1 {
                Err("设备无响应（超时）".into())
            } else {
                Ok(Snapshot::default())
            }
        }

        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }

        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            self.applied.fetch_add(1, Ordering::SeqCst);
            Ok(WriteOutcome::Confirmed)
        }

        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::Verified)
        }

        fn link_alive(&self) -> bool {
            true
        }
    }

    /// 一次超时只进入重试状态：不离线、不重新打开驱动；恢复后命令照常结算。
    #[test]
    fn a_single_timeout_keeps_the_device_online_and_recovers() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let applied = Arc::new(AtomicU8::new(0));
        let count = applied.clone();
        let handle = std::thread::spawn(move || {
            run_worker(
                move || {
                    Ok(Box::new(FlakyProbe {
                        snapshots: 0,
                        applied: count.clone(),
                    }) as Box<dyn Driver>)
                },
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });

        let mut online = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && !online {
            match msg_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(DeviceMsg::Link(Link::Offline(e))) => {
                    panic!("一次读取超时不能进入离线：{e}");
                }
                Ok(DeviceMsg::Link(Link::Online)) => online = true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(online, "重试成功后应恢复在线");

        cmd_tx
            .send(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut confirmed = false;
        while Instant::now() < deadline && !confirmed {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(500))
            {
                confirmed = results
                    .iter()
                    .any(|(_, r)| matches!(r, CmdOutcome::Confirmed));
            }
        }
        assert!(confirmed, "恢复后命令应得到明确结果");
        assert_eq!(applied.load(Ordering::SeqCst), 1);

        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
    }

    /// 只实现 `apply` 的驱动：默认合批必须保留 Committed，否则采集线程
    /// 会以为不需要再调 confirm。
    struct CommitProbe {
        calls: Arc<AtomicU8>,
    }

    impl Driver for CommitProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }
        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }
        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(WriteOutcome::Committed)
        }
        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::Verified)
        }
        fn link_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn default_batch_preserves_committed() {
        let calls = Arc::new(AtomicU8::new(0));
        let mut dev = CommitProbe {
            calls: calls.clone(),
        };
        let mut snap = Snapshot::default();
        assert_eq!(
            dev.apply_batch(&[Cmd::Polling(500), Cmd::Polling(250)], &mut snap)
                .unwrap(),
            WriteOutcome::Committed
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            dev.apply_batch(&[], &mut snap).unwrap(),
            WriteOutcome::Unchanged
        );
    }

    struct StopOnErrorProbe {
        calls: Arc<AtomicU8>,
    }

    impl Driver for StopOnErrorProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }
        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }
        fn apply(&mut self, cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if matches!(cmd, Cmd::Polling(_)) {
                Err(WriteError::Unconfirmed("提交应答超时".into()))
            } else {
                Ok(WriteOutcome::Confirmed)
            }
        }
        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::Verified)
        }
        fn link_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn default_batch_stops_at_the_first_error() {
        let calls = Arc::new(AtomicU8::new(0));
        let mut dev = StopOnErrorProbe {
            calls: calls.clone(),
        };
        let mut snap = Snapshot::default();
        let err = dev
            .apply_batch(
                &[Cmd::Lod(3), Cmd::Polling(500), Cmd::Line(true)],
                &mut snap,
            )
            .unwrap_err();
        assert!(matches!(err, WriteError::Unconfirmed(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "可能已落盘的失败之后不能再继续写"
        );
    }

    /// 提交成功后驱动却说「没有待确认目标」：契约允许这个结果，采集线程
    /// 必须把在等的命令结算掉，否则 unresolved 永久悬空、之后所有快照都
    /// 会被 UI 判成过期，配置页冻结在乐观值。
    struct ReadOnlyProbe;

    impl Driver for ReadOnlyProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }
        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }
        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            Ok(WriteOutcome::Committed)
        }
        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::ReadOnly)
        }
        fn link_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn readonly_confirmation_still_settles_the_queue() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            run_worker(
                || Ok(Box::new(ReadOnlyProbe) as Box<dyn Driver>),
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });
        cmd_tx
            .send(QueuedCmd {
                seq: 7,
                cmd: Cmd::Polling(500),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut settled = false;
        let mut snapshot_settled = None;
        while Instant::now() < deadline {
            match msg_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DeviceMsg::Results(results)) => {
                    settled |= results.iter().any(|(seq, outcome)| {
                        *seq == 7 && matches!(outcome, CmdOutcome::Unconfirmed(_))
                    });
                }
                Ok(DeviceMsg::Snapshot { settled: s, .. }) if settled => {
                    snapshot_settled = Some(s);
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(settled, "ReadOnly 确认后命令必须有明确结果");
        assert_eq!(
            snapshot_settled,
            Some(7),
            "结算后 settled 必须追上 sent，否则后续快照会被丢弃"
        );
        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
    }

    /// 提交后、确认前断线：命令结果必须是“未确认”，不能混成“未执行”的
    /// Unavailable；界面也要看到写入结果未知的提示。
    struct CommitThenDropProbe;

    impl Driver for CommitThenDropProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }
        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }
        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            Ok(WriteOutcome::Committed)
        }
        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Err("设备已断开".into())
        }
        fn link_alive(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_disconnect_after_commit_reports_unconfirmed() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            run_worker(
                || Ok(Box::new(CommitThenDropProbe) as Box<dyn Driver>),
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });
        cmd_tx
            .send(QueuedCmd {
                seq: 7,
                cmd: Cmd::Polling(500),
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut outcome = None;
        let mut unconfirmed_shown = false;
        while Instant::now() < deadline && (outcome.is_none() || !unconfirmed_shown) {
            match msg_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DeviceMsg::Results(results)) => {
                    if let Some((_, result)) = results.iter().find(|(seq, _)| *seq == 7) {
                        outcome = Some(result.clone());
                    }
                }
                Ok(DeviceMsg::Write { unconfirmed, .. }) => {
                    unconfirmed_shown |= unconfirmed;
                }
                Ok(_) | Err(_) => {}
            }
        }
        match outcome {
            Some(CmdOutcome::Unconfirmed(message)) => {
                assert!(message.contains("断开"), "{message}");
            }
            other => panic!("提交后断线必须结算为未确认，实际 {other:?}"),
        }
        assert!(unconfirmed_shown, "界面必须看到写入未确认状态");
        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
    }

    /// 写结果未确认时，采集线程必须先回读实际配置，再允许下一条写入。
    struct ReadBeforeRetryProbe {
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        applies: u8,
    }

    impl Driver for ReadBeforeRetryProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            self.log.lock().unwrap().push("read");
            Ok(Snapshot::default())
        }

        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }

        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            self.log.lock().unwrap().push("apply");
            self.applies += 1;
            if self.applies == 1 {
                Err(WriteError::Unconfirmed("提交应答超时".into()))
            } else {
                Ok(WriteOutcome::Confirmed)
            }
        }

        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            self.log.lock().unwrap().push("confirm");
            Ok(ConfirmResult::ReadOnly)
        }

        fn link_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn unconfirmed_write_reads_before_the_next_write() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe_log = log.clone();
        let handle = std::thread::spawn(move || {
            run_worker(
                move || {
                    Ok(Box::new(ReadBeforeRetryProbe {
                        log: probe_log.clone(),
                        applies: 0,
                    }) as Box<dyn Driver>)
                },
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut initial = false;
        while Instant::now() < deadline && !initial {
            if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                initial = true;
            }
        }
        assert!(initial, "采集线程应上报首帧快照");

        cmd_tx
            .send(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500),
            })
            .unwrap();
        let mut unconfirmed = false;
        while Instant::now() < deadline && !unconfirmed {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                unconfirmed = results.iter().any(|(seq, outcome)| {
                    *seq == 1 && matches!(outcome, CmdOutcome::Unconfirmed(_))
                });
            }
        }
        assert!(unconfirmed, "首条写入应结算为未确认");

        // 未确认之后必须先有一次回读/确认，才允许下一条写入。
        let mut reread = false;
        while Instant::now() < deadline && !reread {
            if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                reread = true;
            }
        }
        assert!(reread, "未确认后应回读实际配置");

        cmd_tx
            .send(QueuedCmd {
                seq: 2,
                cmd: Cmd::Polling(250),
            })
            .unwrap();
        let mut confirmed = false;
        while Instant::now() < deadline && !confirmed {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                confirmed = results
                    .iter()
                    .any(|(seq, outcome)| *seq == 2 && matches!(outcome, CmdOutcome::Confirmed));
            }
        }
        assert!(confirmed, "回读后下一条写入应正常完成");

        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
        let log = log.lock().unwrap();
        let apply_at = |n: usize| {
            log.iter()
                .enumerate()
                .filter(|(_, entry)| **entry == "apply")
                .nth(n)
                .map(|(i, _)| i)
        };
        let first_apply = apply_at(0).expect("第一条写入");
        let confirm = log
            .iter()
            .position(|entry| *entry == "confirm")
            .expect("确认回读");
        let second_apply = apply_at(1).expect("第二条写入");
        assert!(first_apply < confirm, "确认必须发生在第二批写入前");
        assert!(confirm < second_apply, "未确认后必须先回读再写");
    }

    /// 纠正回读可以被测试卡住的驱动：用来证明“纠正屏障期间排队的写入”
    /// 不会在回读完成前落盘。
    struct BarrierProbe {
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        applies: u8,
        confirm_entered: mpsc::Sender<()>,
        release: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
    }

    impl Driver for BarrierProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            self.log.lock().unwrap().push("read");
            Ok(Snapshot::default())
        }

        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }

        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            self.log.lock().unwrap().push("apply");
            self.applies += 1;
            if self.applies == 1 {
                Err(WriteError::Unconfirmed("提交应答超时".into()))
            } else {
                Ok(WriteOutcome::Confirmed)
            }
        }

        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            self.log.lock().unwrap().push("confirm");
            // 通知测试“屏障已经挡住队列”，并停在这里让第二条写入排队。
            let _ = self.confirm_entered.send(());
            let _ = self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            Ok(ConfirmResult::ReadOnly)
        }

        fn link_alive(&self) -> bool {
            true
        }
    }

    /// 第二条写入必须能在纠正回读完成前就排进队列，并一直等到回读结束。
    /// 旧测试等回读快照到达后才发第二条命令，即使屏障失效也看不出来。
    #[test]
    fn queued_write_waits_for_the_correction_reread() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let probe_log = log.clone();
        let release = Arc::new(std::sync::Mutex::new(release_rx));
        let handle = std::thread::spawn(move || {
            run_worker(
                move || {
                    Ok(Box::new(BarrierProbe {
                        log: probe_log.clone(),
                        applies: 0,
                        confirm_entered: entered_tx.clone(),
                        release: release.clone(),
                    }) as Box<dyn Driver>)
                },
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut initial = false;
        while Instant::now() < deadline && !initial {
            if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                initial = true;
            }
        }
        assert!(initial, "采集线程应上报首帧快照");

        cmd_tx
            .send(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500),
            })
            .unwrap();
        let mut unconfirmed = false;
        while Instant::now() < deadline && !unconfirmed {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                unconfirmed = results.iter().any(|(seq, outcome)| {
                    *seq == 1 && matches!(outcome, CmdOutcome::Unconfirmed(_))
                });
            }
        }
        assert!(unconfirmed, "首条写入应结算为未确认");

        // 未确认之后立刻排队第二条：此时纠正回读还没完成（甚至还没开始）。
        cmd_tx
            .send(QueuedCmd {
                seq: 2,
                cmd: Cmd::Polling(250),
            })
            .unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("纠正回读应开始");

        // 回读被卡住时写入不能落盘：屏障必须先于下一条读改写完成。
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|entry| **entry == "apply")
                .count(),
            1,
            "已排队的写入越过了纠正屏障"
        );

        release_tx.send(()).unwrap();
        let mut confirmed = false;
        while Instant::now() < deadline && !confirmed {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100))
            {
                confirmed = results
                    .iter()
                    .any(|(seq, outcome)| *seq == 2 && matches!(outcome, CmdOutcome::Confirmed));
            }
        }
        assert!(confirmed, "回读结束后第二条写入应完成");

        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
        let log = log.lock().unwrap();
        let first_apply = log
            .iter()
            .position(|entry| *entry == "apply")
            .expect("第一条写入");
        let confirm = log
            .iter()
            .position(|entry| *entry == "confirm")
            .expect("纠正回读");
        let second_apply = log
            .iter()
            .enumerate()
            .filter(|(_, entry)| **entry == "apply")
            .nth(1)
            .map(|(i, _)| i)
            .expect("第二条写入");
        assert!(first_apply < confirm, "第一条写入必须先结算");
        assert!(confirm < second_apply, "排队写入必须先等纠正回读");
    }

    /// 读配置永远超时、但句柄还活着的设备：配置读不回来时写入会被一直
    /// 挡在队列里，这正是“正在写入设备”可能永远不结束的场景。
    struct DeafProbe;

    impl Driver for DeafProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Err("设备无响应（超时）".into())
        }
        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }
        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            Ok(WriteOutcome::Confirmed)
        }
        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::Verified)
        }
        fn link_alive(&self) -> bool {
            true
        }
    }

    /// 排队写入要有期限：设备一直读不回配置时，命令必须结算成“未写入”，
    /// 而不是永远挂在队列里让界面停在进行中。
    #[test]
    fn stalled_writes_are_settled_instead_of_hanging() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            run_worker(
                || Ok(Box::new(DeafProbe) as Box<dyn Driver>),
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });
        std::thread::sleep(Duration::from_millis(50));
        cmd_tx
            .send(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500),
            })
            .unwrap();

        let deadline = Instant::now() + WRITE_STALL * 3;
        let mut settled = false;
        while Instant::now() < deadline && !settled {
            if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(500))
            {
                settled = results
                    .iter()
                    .any(|(seq, r)| *seq == 1 && matches!(r, CmdOutcome::Unavailable(_)));
            }
        }
        assert!(settled, "读不回配置时写入必须超时结算，不能一直挂着");
        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
    }

    struct FlushProbe {
        flushed: Arc<AtomicBool>,
        error: Option<&'static str>,
    }
    impl Driver for FlushProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }

        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }

        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            Ok(WriteOutcome::Confirmed)
        }

        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            Ok(ConfirmResult::Verified)
        }

        fn flush(&mut self) -> Result<(), String> {
            self.flushed.store(true, Ordering::SeqCst);
            match self.error {
                Some(e) => Err(e.to_string()),
                None => Ok(()),
            }
        }

        fn link_alive(&self) -> bool {
            true
        }
    }

    /// 起一个只跑一轮的采集线程：等它真正打开驱动并上报首帧快照，再关命令
    /// 通道，让它走到“退出前 flush”这一支。
    fn run_flush_probe(error: Option<&'static str>) -> Arc<AtomicBool> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let flushed = Arc::new(AtomicBool::new(false));
        let flag = flushed.clone();
        let handle = std::thread::spawn(move || {
            run_worker(
                move || {
                    Ok(Box::new(FlushProbe {
                        flushed: flag.clone(),
                        error,
                    }) as Box<dyn Driver>)
                },
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });
        msg_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("采集线程应上报首帧快照");
        drop(cmd_tx);
        handle.join().expect("采集线程应正常退出");
        flushed
    }

    /// 退出时采集线程必须先 flush 再结束：切档后立即退出，重新上电仍应是
    /// 用户最后选的那一档。
    #[test]
    fn worker_flushes_deferred_writes_before_exit() {
        let flushed = run_flush_probe(None);
        assert!(flushed.load(Ordering::SeqCst), "退出前必须调用 flush");
    }

    /// flush 失败不能让退出流程 panic，也不能阻止线程结束。
    #[test]
    fn worker_exits_even_when_flush_fails() {
        let flushed = run_flush_probe(Some("保存失败"));
        assert!(flushed.load(Ordering::SeqCst));
    }

    /// 提交与确认都会推进通信保护期：第一批写入后关通道，第二批修改还卡
    /// 在保护期里，退出前必须把它写完，而不是只 flush 就丢掉。
    struct GuardedProbe {
        applied: Arc<std::sync::Mutex<Vec<Cmd>>>,
        flushed: Arc<AtomicBool>,
        guard_until: Instant,
    }
    impl Driver for GuardedProbe {
        fn snapshot(&mut self) -> Result<Snapshot, String> {
            Ok(Snapshot::default())
        }

        fn battery(&mut self) -> Result<Option<u8>, String> {
            Ok(None)
        }

        fn apply(&mut self, cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
            let mut applied = self.applied.lock().unwrap();
            let first = applied.is_empty();
            applied.push(cmd);
            self.guard_until = Instant::now() + Duration::from_millis(150);
            Ok(if first {
                WriteOutcome::Committed
            } else {
                WriteOutcome::Confirmed
            })
        }

        fn confirm(&mut self, _snap: &mut Snapshot) -> Result<ConfirmResult, String> {
            self.guard_until = Instant::now() + Duration::from_millis(150);
            Ok(ConfirmResult::Verified)
        }

        fn next_io_at(&self) -> Option<Instant> {
            Some(self.guard_until)
        }

        fn flush(&mut self) -> Result<(), String> {
            self.flushed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn link_alive(&self) -> bool {
            true
        }
    }

    #[test]
    fn worker_drains_guarded_pending_writes_before_exit() {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let applied = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flushed = Arc::new(AtomicBool::new(false));
        let probe_applied = applied.clone();
        let probe_flushed = flushed.clone();
        let handle = std::thread::spawn(move || {
            run_worker(
                move || {
                    Ok(Box::new(GuardedProbe {
                        applied: probe_applied.clone(),
                        flushed: probe_flushed.clone(),
                        guard_until: Instant::now(),
                    }) as Box<dyn Driver>)
                },
                cmd_rx,
                msg_tx,
                egui::Context::default(),
                Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
        });
        cmd_tx
            .send(QueuedCmd {
                seq: 1,
                cmd: Cmd::Polling(500),
            })
            .unwrap();
        // 等第一批真正写入后再发第二批并关通道：此刻 worker 在保护期里，
        // 第二批只能留在 pending，正好复现“退出丢队列”的现场。
        let deadline = Instant::now() + Duration::from_secs(5);
        while applied.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "没等到第一批写入");
            std::thread::sleep(Duration::from_millis(5));
        }
        cmd_tx
            .send(QueuedCmd {
                seq: 2,
                cmd: Cmd::Polling(250),
            })
            .unwrap();
        drop(cmd_tx);

        let mut second = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && second.is_none() {
            match msg_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DeviceMsg::Results(results)) => {
                    for (seq, r) in results {
                        if seq == 2 {
                            second = Some(r);
                        }
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        handle.join().expect("采集线程应正常退出");
        assert!(
            matches!(second, Some(CmdOutcome::Confirmed)),
            "退出前排队修改必须写入并确认，实际 {second:?}"
        );
        let applied = applied.lock().unwrap();
        assert_eq!(applied.len(), 2, "两批修改都要写到设备");
        assert!(matches!(applied[0], Cmd::Polling(500)));
        assert!(matches!(applied[1], Cmd::Polling(250)));
        assert!(flushed.load(Ordering::SeqCst), "排空后仍要 flush");
    }

    /// 测试用的打开函数类型，避免 helper 签名重复复杂类型。
    type TestOpen = fn() -> Result<Box<dyn Driver>, String>;

    /// 未连接、无队列的 Worker，只用于单独验证动作选择器。
    fn selector_worker() -> Worker<TestOpen> {
        fn never_opens() -> Result<Box<dyn Driver>, String> {
            Err("测试不打开设备".into())
        }
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, _msg_rx) = mpsc::channel();
        Worker {
            open: never_opens,
            io: WorkerIo {
                rx: cmd_rx,
                tx: msg_tx,
                ctx: egui::Context::default(),
                read_mode: Arc::new(AtomicU8::new(ReadMode::Full as u8)),
                busy: Arc::new(AtomicUsize::new(0)),
                abort: Arc::new(AtomicBool::new(false)),
            },
            conn: ConnectionState {
                connected: false,
                link: Link::Connecting,
                last_open: Instant::now(),
                last_open_error: None,
            },
            read: ReadState {
                schedule: SyncSchedule::new(Instant::now()),
                next_battery: Instant::now(),
                guard: Instant::now(),
                last_battery_error: None,
                last_battery: None,
                battery_unchanged: 0,
                sync_error: None,
                stale: false,
                force_read: false,
                manual_refresh: false,
            },
            write: WritePipeline {
                pending: Vec::new(),
                pending_since: None,
                awaiting: Vec::new(),
                phase: WritePhase::Idle,
                baseline_dirty: false,
                unconfirmed: false,
                reread: false,
            },
            cmds: CommandTracker {
                unresolved: BTreeSet::new(),
                max_seen: 0,
            },
            lifecycle: Lifecycle::Running,
        }
    }

    #[test]
    fn selector_stops_when_aborted() {
        let worker = selector_worker();
        worker.io.abort.store(true, Ordering::SeqCst);
        assert_eq!(
            worker.next_action(Instant::now(), ReadMode::Full, false),
            NextAction::Stop
        );
    }

    #[test]
    fn selector_opens_after_retry_interval() {
        let mut worker = selector_worker();
        worker.conn.last_open = ago(RETRY_EVERY);
        let now = Instant::now();
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::Open
        );

        worker.conn.last_open = now;
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::Wait(Duration::from_millis(ReadMode::Full.wait_ms()))
        );
    }

    #[test]
    fn selector_confirms_only_after_guard() {
        let mut worker = selector_worker();
        worker.conn.connected = true;
        let now = Instant::now();
        let past = ago(Duration::from_millis(1));

        worker.write.phase = WritePhase::AwaitingConfirm {
            retry_at: past,
            started: past,
            attempts: 0,
        };
        worker.read.guard = past;
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::Confirm
        );

        worker.write.phase = WritePhase::AwaitingConfirm {
            retry_at: now + Duration::from_millis(50),
            started: now,
            attempts: 0,
        };
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::Wait(Duration::from_millis(50))
        );

        worker.write.phase = WritePhase::AwaitingConfirm {
            retry_at: past,
            started: past,
            attempts: 0,
        };
        worker.read.guard = now + Duration::from_millis(30);
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::Wait(Duration::from_millis(30))
        );
    }

    #[test]
    fn selector_applies_batch_only_with_clean_baseline() {
        let mut worker = selector_worker();
        worker.conn.connected = true;
        worker.read.guard = ago(Duration::from_millis(1));
        worker.write.pending = vec![QueuedCmd {
            seq: 1,
            cmd: Cmd::Polling(500),
        }];
        let now = Instant::now();
        assert_eq!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::ApplyBatch
        );

        worker.write.baseline_dirty = true;
        assert_ne!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::ApplyBatch
        );
    }

    #[test]
    fn selector_reads_snapshot_when_due() {
        let mut worker = selector_worker();
        worker.conn.connected = true;
        worker.read.guard = ago(Duration::from_millis(1));
        // 还没有快照，周期读一定到期。
        assert_eq!(
            worker.next_action(Instant::now(), ReadMode::Full, false),
            NextAction::ReadSnapshot
        );
    }

    #[test]
    fn selector_reads_battery_in_battery_only_mode() {
        let mut worker = selector_worker();
        worker.conn.connected = true;
        let now = Instant::now();
        worker.read.guard = ago(Duration::from_millis(1));
        worker.read.next_battery = ago(Duration::from_millis(1));
        // BatteryOnly 没有周期全量读：需要把调度器置为已成功过，电量才会被选中。
        worker.read.schedule = SyncSchedule::new(now);
        worker.read.schedule.ok(now);
        assert_eq!(
            worker.next_action(now, ReadMode::BatteryOnly, true),
            NextAction::ReadBattery
        );
    }

    #[test]
    fn selector_finishes_shutdown_when_drained() {
        let mut worker = selector_worker();
        let now = Instant::now();
        assert!(!worker.lifecycle.is_draining());
        worker.lifecycle = Lifecycle::Draining {
            deadline: now + SHUTDOWN_DRAIN,
            exit_busy: None,
        };
        assert!(worker.lifecycle.is_draining());
        // 没有设备：没有必要再排空。
        assert_eq!(
            worker.next_action(now, ReadMode::Full, false),
            NextAction::FinishShutdown
        );

        worker.conn.connected = true;
        worker.write.pending = vec![QueuedCmd {
            seq: 1,
            cmd: Cmd::Polling(500),
        }];
        worker.read.guard = now + Duration::from_millis(20);
        assert_eq!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::Wait(Duration::from_millis(20))
        );
    }

    /// 三种阶段分别对应原 confirm_* / correction 组合，selector 按它决策。
    #[test]
    fn write_phase_matches_confirm_transitions() {
        let mut worker = selector_worker();
        worker.conn.connected = true;
        let now = Instant::now();
        let past = ago(Duration::from_millis(1));
        worker.read.guard = past;

        // Committed 之后：待确认已到期，选择确认。
        worker.write.phase = WritePhase::AwaitingConfirm {
            retry_at: past,
            started: past,
            attempts: 0,
        };
        assert_eq!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::Confirm
        );

        // Unconfirmed 之后：纠正阶段同样只能确认，重试次数已计一次。
        worker.write.phase = WritePhase::Correcting {
            retry_at: past,
            started: past,
            attempts: 1,
        };
        assert_eq!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::Confirm
        );
        assert!(worker.write.phase.is_correcting());
        assert!(!worker.write.phase.is_idle());
        assert_eq!(worker.write.phase.attempts(), 1);

        // 确认成功或清理后回到 Idle：写入不再被确认阻塞。
        worker.write.phase = WritePhase::Idle;
        worker.write.pending = vec![QueuedCmd {
            seq: 1,
            cmd: Cmd::Polling(500),
        }];
        assert_eq!(
            worker.next_action(now, ReadMode::Full, true),
            NextAction::ApplyBatch
        );
        assert_eq!(worker.write.phase.retry_at(), None);
    }
}
