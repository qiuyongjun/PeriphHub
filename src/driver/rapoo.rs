//! Rapoo vendor protocol: 32-byte `0xBA` reports over the vendor collection
//! `0xFF00/0x0E`: `A5 A4` = read, `A5 A5` = write, `A5 A3` = commit,
//! `A5 AA` = battery.
//!
//! Frame format, timing and 4-byte-aligned read-modify-write are protocol-level
//! behavior. EEPROM addresses, flag bits, stage limits, battery reply flags and
//! capabilities are model data and live in [`RapooLayout`]; only layouts
//! verified on real hardware may be referenced from `registry/devices.toml`.
//! See `docs/protocol.md`.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::clock::{Clock, SystemClock};
use super::transport::{BlockingHid, HidTransport};
use super::{
    hz_from_interval_ms, interval_ms_from_hz, Caps, Cmd, ConfirmResult, Driver, Limits,
    ReadFailure, Snapshot, WriteError, WriteOutcome,
};

const RID: u8 = 0xBA;
const REPORT_LEN: usize = 32;
/// 提交后设备需要的时间。回读、下一条写、全量读和电量查询都要等过它。
const COMMIT_GUARD: Duration = Duration::from_millis(150);
/// 超时后设备可能补发上一条应答；返回前短等并丢弃一帧，避免被下一条
/// 请求当成自己的结果。
const LATE_REPLY_GRACE: Duration = Duration::from_millis(80);

/// 一个经过真机验证的 Rapoo 型号的 EEPROM 布局。
///
/// 帧构造、时序和 4 字节对齐读-改-写属于协议层，留在这个模块里；这里只放
/// "哪个地址、哪个字节"这类型号数据，全部来自注册表的 `[[rapoo_layout]]`，
/// 新增型号不必再写 Rust 常量。复用别的型号的布局，等于往未知的 EEPROM 单元
/// 里写数据，所以注册表要求每个 `[[device]]` 显式写出自己引用哪套布局。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RapooLayout {
    /// 注册表里的布局名（`[[rapoo_layout]]` 的 `name`），用于日志。
    pub name: &'static str,
    pub poll_addr: u32,
    pub lod_addr: u32,
    pub dpi_x_addr: u32,
    pub dpi_y_addr: u32,
    pub active_stage_addr: u32,
    /// 防抖、休眠与修正标志共用的 4 字节块。
    pub debounce_addr: u32,
    /// 标志字节在 [`Self::debounce_addr`] 块内的偏移。
    pub flags_offset: usize,
    /// 档位数在 `dpi_x` 读块中的偏移。
    pub stage_count_at: usize,
    /// 当前档位在 `dpi_x` 读块中的偏移。
    pub active_stage_at: usize,
    /// `dpi_x` / `dpi_y` 各读多少字节（含档位数与当前档位）。
    pub dpi_read_len: usize,
    pub max_stages: u8,
    /// `0xAA` 电量应答里已知的连接 flag。
    pub battery_link_flags: &'static [u8],
    /// 写应答 `[1]` 的期望值。接收器吞命令时会回放上一条应答，形状对不上就
    /// 不能算成功；不同型号的这一字节实测过不一样，所以放进布局而不是写死在
    /// 协议层——否则换型号后所有写入都会静默超时。
    pub write_ack: u8,
    /// 提交应答 `[1]` 的期望值（VT1 Pro 实测 `0x7d`）。
    pub commit_ack: u8,
    pub debounce_press_at: usize,
    pub debounce_release_at: usize,
    pub sleep_at: usize,
    /// 修正标志位；置位表示关闭。
    pub line_flag: u8,
    pub wave_flag: u8,
}

/// 这一帧是不是会改设备状态的命令：字节 2 是 `A5`（写块）或 `A3`（提交）。
///
/// 第一条字节固定是报告 ID，第二条是命令类别 `A5`，第三条才是操作码。
/// 回放测试用它证明只读会话没有写过设备；放在协议模块里，写操作码变了
/// 与 `write_frame` / `commit_frame` 在同一个文件，不会漏。
pub(crate) fn is_write_frame(frame: &[u8]) -> bool {
    frame.get(2).is_some_and(|op| *op == 0xA5 || *op == 0xA3)
}

/// `0x0896` 的原始值（档位数 − 1）→ 实际档位数。
///
/// `max` 是该型号 DPI 表的容量：`0x0888`/`0x08C8` 各 14 字节 = 7 档，档位数
/// 本身存在紧邻的 `0x0896`。以前这里写死 10：真读到大于 8 的档位数时，第 8/9
/// 档的"DPI"会取自档位数与当前档位这两个寄存器，`Cmd::Dpi` 还会反过来把 DPI
/// 写进它们。设备现在是 7 档，但这条约束必须是结构性的。
///
/// 用 `saturating_add`：坏帧里这个字节是 0xFF 时，`+ 1` 在 debug 下会 panic，
/// 直接把采集线程打死（虽然能被自愈逻辑重建，但没必要）。
fn stages_from_raw(raw: u8, max: u8) -> u8 {
    raw.saturating_add(1).min(max)
}

/// `0xAA` 应答 `[2]` 是百分比；不是百分比的字节一律当成"这一轮没有读数"。
///
/// 开机后第一帧实测回 `0x7F`（127%）——接收器此时还没从鼠标那里拿到电量，
/// 或者干脆是缓冲区里上一条应答被当成了电量。两种情况下把 127 画到界面上
/// 都是假的，宁可暂时显示"电量未知"。
fn battery_percent(raw: u8) -> Option<u8> {
    (raw <= 100).then_some(raw)
}

/// 一条应答算不算有效的电量读数：`[1]` 必须是该型号已知的连接 flag，
/// `[2]` 必须是百分比。
///
/// 只校验 `[2]` 挡不住旧应答回放：提交应答 `01 7d 00…` 的 `[2]` 是 0，
/// 被当电量就是 0%；`[2] ≤ 100` 的读应答回放同样会放行。flag 不在型号
/// 白名单里的帧一律不算电量。
fn battery_reply(resp: &[u8; 32], layout: &RapooLayout) -> Option<u8> {
    if !layout.battery_link_flags.contains(&resp[1]) {
        return None;
    }
    battery_percent(resp[2])
}

/// 32 字节帧的公共头：`BA A5 操作码`。
fn frame(op: u8) -> [u8; 32] {
    let mut f = [0u8; 32];
    f[0] = RID;
    f[1] = 0xA5;
    f[2] = op;
    f
}

/// 读帧：`A5 A4 len addr(LE)`，数据由设备填在 `[4..32]`。
fn read_frame(addr: u32, len: usize) -> Result<[u8; 32], String> {
    // 数据区是 r[4..32]，越界的长度只会变成一次 panic。
    if len > 28 {
        return Err(format!("读取长度超出 32 字节帧（{len}）"));
    }
    let mut f = frame(0xA4);
    f[3] = len as u8;
    f[4..8].copy_from_slice(&addr.to_le_bytes());
    Ok(f)
}

/// 写帧：`A5 A5 len addr(LE) data…`，数据区是 `[8..32]`。
fn write_frame(addr: u32, data: &[u8]) -> Result<[u8; 32], String> {
    if data.len() > 24 {
        return Err(format!("写入长度超出 32 字节帧（{}）", data.len()));
    }
    let mut f = frame(0xA5);
    f[3] = data.len() as u8;
    f[4..8].copy_from_slice(&addr.to_le_bytes());
    f[8..8 + data.len()].copy_from_slice(data);
    Ok(f)
}

fn commit_frame() -> [u8; 32] {
    frame(0xA3)
}

fn battery_frame() -> [u8; 32] {
    frame(0xAA)
}

/// 期望的应答种类。非读请求不能只看“来了一帧 status=1”：接收器被吞命令
/// 时会回放上一条应答，统一放行会让提交假成功。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reply {
    Read,
    Write,
    Commit,
    Battery,
}

impl Reply {
    fn accepts(self, resp: &[u8; 32], layout: &RapooLayout) -> bool {
        match self {
            // 读的新旧由 `is_fresh` 判定，这里不再加内容约束。
            Reply::Read => true,
            // 实测写应答 `01 00 00 00`。读应答的数据从 [4] 开始，[1] 同样
            // 是 0，所以这条只能挡住形状明显不对的帧，挡不住「回放上一条
            // 读应答」；真正判定写入有没有落盘的是 confirm() 的整块回读。
            Reply::Write => resp[1] == layout.write_ack,
            // 实测提交应答 `01 7d`；回放的读/写应答不会长这样。
            Reply::Commit => resp[1] == layout.commit_ack,
            // 电量帧没有可判定新旧的字段，交给 `battery_reply` 校验内容。
            Reply::Battery => true,
        }
    }

    /// 超时后能不能原样重发。
    ///
    /// 只有读取可以：设备吞掉一条读命令，重发只是再读一次，没有副作用。
    /// 写入和提交不行——它们可能已经生效，只是应答丢了；重发就是再写一次
    /// 寄存器、再提交一次 EEPROM，把一个"结果未知"变成"写过两遍"。
    fn retriable(self) -> bool {
        matches!(self, Reply::Read | Reply::Battery)
    }

    /// 本次应答至少要有多少字节，才覆盖了协议层真正会读的字段。
    ///
    /// 控制端点只返回实际写出的字节：4 字节读的完整应答可能只有 8 字节，
    /// 提交应答只有 `01 7d`。这里按请求类型给出下限，`xfer` 用它区分
    /// “短但完整”和“短到缺数据”，避免把补零后的 0 当成未请求的配置。
    fn need(self, len: usize) -> usize {
        match self {
            // 状态头 4 字节 + 本次请求的数据长度。
            Self::Read => 4 + len,
            // 写应答 `01 <ack>`：控制端点只返回实际写出的 2 字节，ack 已足够。
            Self::Write => 2,
            // 提交应答 `01 <ack>`。
            Self::Commit => 2,
            // 电量应答至少有连接 flag 与百分比两个字节。
            Self::Battery => 3,
        }
    }
}

/// 判断一条读应答是否算新应答：内容与上一条不同，或请求本身是上一次
/// 同一地址、同一长度的读取。后者是必要的：寄存器没变时合法应答与
/// 过期回放逐字节相同，只能靠请求区分（见 docs/protocol.md §3.2）。
///
/// 因此同一地址的读取长度必须固定：应答不保证回显长度，`0x08C0` 的 4 字节读
/// 紧跟 8 字节读时，多出的 4 字节若全零，两帧就逐字节相同，合法应答会被
/// 误判成过期。
fn is_fresh(read: bool, resp: &[u8; 32], prev: &[u8; 32], repeated_read: bool) -> bool {
    !read || resp[1..] != prev[1..] || repeated_read
}

/// 把一次任意起点、任意长度的写入切成 4 字节对齐块：返回
/// `(块地址, 块内偏移, 本次写入长度)`。
///
/// 驱动的读-改-写边界完全由它决定，所以单独抽出来离线钉死：非对齐起点、
/// 跨块、末尾不足一块这三种情况在真机上才会踩到，真机又不常在手边。
fn aligned_blocks(addr: u32, len: usize) -> impl Iterator<Item = (u32, usize, usize)> {
    let mut addr = addr;
    let mut left = len;
    std::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        let block = addr & !3;
        let off = (addr - block) as usize;
        let n = (4 - off).min(left);
        addr += n as u32;
        left -= n;
        Some((block, off, n))
    })
}

pub struct Rapoo {
    io: Box<dyn HidTransport>,
    /// 协议节奏与预算的唯一时间来源。生产走墙钟；回放测试注入与传输共享的
    /// 虚拟时钟，命令间隔、提交保护期和超时预算都不必真实等待。
    clock: Arc<dyn Clock>,
    layout: &'static RapooLayout,
    /// Last response the device handed us; its repeat is what a stale read
    /// returns after a command the device swallowed.
    last: Cell<[u8; 32]>,
    /// 上一次被接受的是哪条读命令（地址、长度）。同一地址的重复读取在内
    /// 容不变时与过期回放逐字节相同，只有这个信息能把两种情况分开。
    last_read: Cell<Option<(u32, usize)>>,
    /// 上一次记进日志的异常电量字节，用来把重复的 WARN 压成一条。
    bad_battery: Cell<Option<u8>>,
    /// 提交后的通信保护期限，见 [`COMMIT_GUARD`]。
    guard_until: Option<Instant>,
    /// 已提交、等待只读确认的寄存器块（地址与写入值）。
    pending: Vec<(u32, [u8; 4])>,
    /// 上一批没有拿到确认的写入，可能仍留在设备暂存区里。
    ///
    /// 协议只有 `0xA3` 提交、没有“丢弃暂存”的命令：写进暂存区的字节只能
    /// 被同一块的**下一次写入**顶掉。写命令回错或提交结果未定时，驱动分不清
    /// 设备到底收下了几块；这些块如果不管，下一批无关的提交会把它们一起
    /// 落盘——用户收到的是“未确认”，设备里却真的改了。
    staged_left: BTreeSet<u32>,
    limits: Limits,
    /// 注册表声明的能力块，来自 `[device.caps]`。
    caps: Caps,
    /// 只读诊断会话：变更路径在驱动边界一律拒绝。
    read_only: bool,
    /// 未验证型号：能读不能写，能力位在快照里降级。
    writable: bool,
}

impl Rapoo {
    pub fn open(
        path: &[u16],
        layout: &'static RapooLayout,
        limits: Limits,
        caps: Caps,
    ) -> Result<Rapoo, String> {
        Self::with_io(
            BlockingHid::open(path, RID, REPORT_LEN)?,
            layout,
            limits,
            caps,
            false,
            true,
        )
    }

    /// 未验证型号的入口：读取走普通传输（保留同步回退），但能力位降级为
    /// 只读、写入入口直接拒绝。
    pub fn with_policy(
        path: &[u16],
        layout: &'static RapooLayout,
        limits: Limits,
        caps: Caps,
        writable: bool,
    ) -> Result<Rapoo, String> {
        Self::with_io(
            BlockingHid::open(path, RID, REPORT_LEN)?,
            layout,
            limits,
            caps,
            false,
            writable,
        )
    }

    /// 只读诊断入口：读取都走带超时的 overlapped 路径；集合不支持时直接
    /// 失败，不会回退到没有超时的同步查询或同步发送。会话内的 `apply` /
    /// `apply_batch` 也在驱动边界拒绝。
    pub fn open_read_only(
        path: &[u16],
        layout: &'static RapooLayout,
        limits: Limits,
        caps: Caps,
    ) -> Result<Rapoo, ReadFailure> {
        Self::with_io(
            BlockingHid::open_strict(path, RID, REPORT_LEN)?,
            layout,
            limits,
            caps,
            true,
            false,
        )
        .map_err(ReadFailure::Failed)
    }

    fn with_io(
        io: BlockingHid,
        layout: &'static RapooLayout,
        limits: Limits,
        caps: Caps,
        read_only: bool,
        writable: bool,
    ) -> Result<Rapoo, String> {
        // 布局由注册表按 VID/PID 派发：没能引到已登记布局的设备根本走不到
        // 这里，所以不再在打开时比对型号白名单。
        Ok(Rapoo {
            io: Box::new(io),
            clock: Arc::new(SystemClock),
            layout,
            last: Cell::new([0u8; 32]),
            last_read: Cell::new(None),
            bad_battery: Cell::new(None),
            guard_until: None,
            pending: Vec::new(),
            staged_left: BTreeSet::new(),
            limits,
            caps,
            read_only,
            writable,
        })
    }

    fn xfer(&mut self, frame: &[u8; 32], reply: Reply) -> Result<[u8; 32], ReadFailure> {
        let read = reply == Reply::Read;
        let addr = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
        let len = frame[3] as usize;
        // 只重试读取：写入/提交可能已经生效，只是应答丢了，重发会把一次
        // 结果未知的写入变成两次。所以非读命令只发一次。
        // 400ms 是数据窗口；传输层还要从中预留取消确认宽限，所以传 450ms。
        let attempts = if reply.retriable() { 2 } else { 1 };
        let budget = 450;
        for _ in 0..attempts {
            // 每次真实发送都记一帧：读超时重发在报告里必须是两条请求，
            // 否则按 at_ms 还原时延会把两次尝试合并成一次慢应答。
            // 写入帧也记（诊断会话本身不会写，出现即异常证据）。
            crate::driver::trace::push("out", frame);
            self.io.send(frame).map_err(|e| {
                if e.timed_out() {
                    ReadFailure::NoResponse(e.message().to_string())
                } else {
                    ReadFailure::Failed(e.message().to_string())
                }
            })?;
            let prev = self.last.get();
            // 上一次成功应答也是同地址同长度的读：此时"内容没变"是正常
            // 结果，不是过期回放。
            let repeated_read = self.last_read.get() == Some((addr, len));
            let start = self.clock.now();
            let settle = Duration::from_millis(40);
            loop {
                // 先等满保护期再读：命令发得太早时设备可能还没刷新应答，
                // “读到后再等 40ms”会把早到的上一条应答误当成结果。
                let elapsed = self.clock.now().saturating_duration_since(start);
                if elapsed < settle {
                    self.clock.sleep(settle - elapsed);
                }
                let left = Duration::from_millis(budget)
                    .saturating_sub(self.clock.now().saturating_duration_since(start));
                if left.is_zero() {
                    break;
                }
                let resp = match self.io.recv(left) {
                    Ok(Some(resp)) => resp,
                    // 实现可以提前返回 None；留 1ms 防止空转，再继续用剩余预算。
                    Ok(None) => {
                        self.clock.sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(e) => return Err(ReadFailure::Failed(e)),
                };
                // 控制端点只回实际写出的字节，短帧也可能已经完整：4 字节
                // 读的应答是 8 字节，提交应答只有 `01 7d`。先按本次请求
                // 真正需要的长度判定，再补零到协议定长帧；补出来的 0 只
                // 位于请求范围之外，不会被当成配置。
                let need = reply.need(len);
                if resp.len() < need {
                    crate::driver::trace::push_in(&resp, "short");
                    continue;
                }
                if resp.len() > REPORT_LEN {
                    crate::driver::trace::push_in(&resp, "malformed");
                    continue;
                }
                let mut full = [0u8; REPORT_LEN];
                full[..resp.len()].copy_from_slice(&resp);
                if resp.len() < REPORT_LEN {
                    // 保留原始短帧的证据；协议层看到的是补零后的定长帧。
                    crate::driver::trace::push_in(&resp, "short-ok");
                }
                let resp = full;
                match resp[0] {
                    1 => {
                        // A stale answer repeats the previous response byte
                        // for byte. 主判据仍是"与上次不同"；同一地址的
                        // 重复读取允许内容不变，见 `is_fresh`。
                        let fresh = is_fresh(read, &resp, &prev, repeated_read);
                        // 非读请求还要看应答形状：被吞的提交可能收到
                        // 上一条读/写应答，不能算成功。
                        let accepted = fresh && reply.accepts(&resp, self.layout);
                        crate::driver::trace::push_in(
                            &resp,
                            if accepted { "accepted" } else { "stale" },
                        );
                        if accepted {
                            self.last.set(resp);
                            // 写应答也会进 last，它不能作为读的基线。
                            self.last_read.set(read.then_some((addr, len)));
                            self.clock.sleep(Duration::from_millis(15));
                            return Ok(resp);
                        }
                    }
                    2 => crate::driver::trace::push_in(&resp, "busy"),
                    other => {
                        crate::driver::trace::push_in(&resp, "error");
                        return Err(ReadFailure::Failed(format!("设备返回状态 0x{other:02x}")));
                    }
                }
                // 有些传输实现会立即回放缓冲区；留 1ms 防止保护期内的空转。
                self.clock.sleep(Duration::from_millis(1));
            }
            // 本轮超时：设备可能补发上一条应答，先丢弃一帧再重试/返回。
            self.discard_late_reply();
        }
        Err(ReadFailure::NoResponse("设备无响应（超时）".into()))
    }

    /// 超时后短暂等待并丢弃一帧迟到应答，避免它被下一条请求误收。
    ///
    /// 协议不回显地址，没法做精确关联；这是目前能做的最大缓解。
    fn discard_late_reply(&mut self) {
        // 等到一帧迟到应答或宽限期结束；结果本身直接丢弃，但诊断轨迹要留下。
        if let Ok(Some(resp)) = self.io.recv(LATE_REPLY_GRACE) {
            crate::driver::trace::push_in(&resp, "late");
        }
    }

    fn read(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, ReadFailure> {
        let f = read_frame(addr, len)?;
        let r = self.xfer(&f, Reply::Read)?;
        Ok(r[4..4 + len].to_vec())
    }

    fn write_raw(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        self.xfer(&write_frame(addr, data)?, Reply::Write)
            .map_err(String::from)?;
        Ok(())
    }

    fn commit(&mut self) -> Result<(), String> {
        self.xfer(&commit_frame(), Reply::Commit)
            .map_err(String::from)?;
        Ok(())
    }

    /// 电量查询。返回 `None` 表示这一轮拿到的不是有效百分比，调用方保留上
    /// 一次的值即可。
    ///
    /// 与读命令不同，`0xAA` 的应答里没有能判定新旧的字段，`xfer` 在 40 ms
    /// 就可能把缓冲区里**上一条**应答交出来（开机后第一条命令尤其如此：
    /// §3.6 说空闲后第一条要 150–250 ms 才回，40 ms 时缓冲区里还是上一轮
    /// 快照的读应答）。所以这里不能只靠 `xfer` 的接受条件，还要对内容做一
    /// 次校验（`battery_reply`）：连接 flag 或百分比不对就不算数，等接收器
    /// 把真正的应答放进来再问一次。
    fn battery_level(&mut self) -> Result<Option<u8>, ReadFailure> {
        let f = battery_frame();
        let mut r = self.xfer(&f, Reply::Battery)?;
        if battery_reply(&r, self.layout).is_none() {
            self.clock.sleep(Duration::from_millis(200));
            r = self.xfer(&f, Reply::Battery)?;
        }
        match battery_reply(&r, self.layout) {
            Some(p) => {
                self.bad_battery.set(None);
                Ok(Some(p))
            }
            None => {
                // 只在异常值变化时记一条：否则每 20 秒一条，把日志刷满。
                if self.bad_battery.replace(Some(r[2])) != Some(r[2]) {
                    crate::log::line(
                        "WARN",
                        &format!(
                            "电量应答异常：[1]=0x{:02x} [2]=0x{:02x}，帧头 {:02x?}",
                            r[1],
                            r[2],
                            &r[..8]
                        ),
                    );
                }
                Ok(None)
            }
        }
    }

    /// 读一个 4 字节对齐块；同一轮合批里只读一次。
    fn load_block<'a>(
        &mut self,
        blocks: &'a mut BTreeMap<u32, ([u8; 4], bool)>,
        addr: u32,
    ) -> Result<&'a mut ([u8; 4], bool), String> {
        use std::collections::btree_map::Entry;
        match blocks.entry(addr) {
            Entry::Occupied(slot) => Ok(slot.into_mut()),
            Entry::Vacant(slot) => {
                let b = self.read(addr, 4).map_err(String::from)?;
                Ok(slot.insert(([b[0], b[1], b[2], b[3]], false)))
            }
        }
    }

    /// 把一段连续读取切成 4 字节块。DPI 表按整表读、整表回读，避免相邻块
    /// 内容相同时被 `is_fresh` 误判成过期回放。
    fn read_blocks(&mut self, base: u32, len: usize) -> Result<Vec<(u32, [u8; 4])>, String> {
        let data = self.read(base, len).map_err(String::from)?;
        let mut out = Vec::new();
        for (i, chunk) in data.chunks(4).enumerate() {
            let mut arr = [0u8; 4];
            arr[..chunk.len()].copy_from_slice(chunk);
            out.push((base + i as u32 * 4, arr));
        }
        Ok(out)
    }

    /// 只读地读一遍完整配置，并返回按 4 字节块索引的原始字节。
    ///
    /// `snapshot()` 与 `confirm()` 共用它：确认路径必须只读，不能触发任何
    /// 补偿写入或落盘。
    fn read_config(&mut self) -> Result<(Snapshot, BTreeMap<u32, [u8; 4]>), ReadFailure> {
        let p = self.read(self.layout.poll_addr, 4)?;
        let lm = self.read(self.layout.lod_addr, 4)?;
        let d = self.read(self.layout.debounce_addr, 4)?;
        let x = self.read(self.layout.dpi_x_addr, self.layout.dpi_read_len)?;
        let y = self.read(self.layout.dpi_y_addr, self.layout.dpi_read_len)?;

        let stage_count = stages_from_raw(x[self.layout.stage_count_at], self.layout.max_stages);
        let mut dpi = Vec::with_capacity(stage_count as usize);
        for i in 0..stage_count as usize {
            dpi.push(u16::from_le_bytes([x[i * 2], x[i * 2 + 1]]));
        }
        let mut dpi_y = Vec::with_capacity(stage_count as usize);
        for i in 0..stage_count as usize {
            dpi_y.push(u16::from_le_bytes([y[i * 2], y[i * 2 + 1]]));
        }
        for (a, b) in dpi.iter_mut().zip(dpi_y.iter()) {
            if *a == 0 {
                *a = *b;
            }
        }

        let block = |b: &[u8]| [b[0], b[1], b[2], b[3]];
        let mut blocks = BTreeMap::new();
        blocks.insert(self.layout.poll_addr, block(&p));
        blocks.insert(self.layout.lod_addr, block(&lm));
        blocks.insert(self.layout.debounce_addr, block(&d));
        // X/Y 两段各 24 字节 = 6 个块；DPI 校验必须同时覆盖两个写入目标。
        // `as_chunks` 而不是 `chunks_exact(4)`：后者的长度是运行期才知道的，
        // 1.100 的 clippy 会要求用常量分块（`chunks_exact_to_as_chunks`）。
        for (base, raw) in [(self.layout.dpi_x_addr, &x), (self.layout.dpi_y_addr, &y)] {
            for (i, chunk) in raw.as_chunks::<4>().0.iter().enumerate() {
                blocks.insert(base + i as u32 * 4, block(chunk));
            }
        }

        Ok((
            Snapshot {
                model: String::new(),
                // 雷柏协议没有可读的设备实例编号，身份只能靠 container id。
                unit_id: None,
                caps: if self.writable {
                    self.caps
                } else {
                    self.caps.read_only()
                },
                polling_hz: hz_from_interval_ms(p[0]),
                polling_rates: Vec::new(),
                lod: lm[0],
                motion: lm[1] != 0,
                stage_count,
                stage_active: x[self.layout.active_stage_at].min(stage_count.saturating_sub(1)),
                dpi_current: None,
                dpi,
                dpi_min: self.limits.dpi.0,
                dpi_max: self.limits.dpi.1,
                dpi_step: 0,
                dpi_values: Vec::new(),
                debounce_press: d[self.layout.debounce_press_at],
                debounce_release: d[self.layout.debounce_release_at],
                sleep_min: d[self.layout.sleep_at],
                line_corr: d[self.layout.flags_offset] & self.layout.line_flag == 0,
                wave_corr: d[self.layout.flags_offset] & self.layout.wave_flag == 0,
                save_error: None,
            },
            blocks,
        ))
    }
}

impl Rapoo {
    /// 只读白名单：只发读命令，不补写、不提交、不保存。
    pub fn read_only_snapshot(&mut self) -> Result<Snapshot, ReadFailure> {
        self.read_config().map(|(snapshot, _)| snapshot)
    }

    /// 只读电量：协议没有写入电量的命令。
    pub fn read_only_battery(&mut self) -> Result<Option<u8>, ReadFailure> {
        if !self.caps.battery.read {
            return Ok(None);
        }
        self.battery_level()
    }
}

impl Driver for Rapoo {
    fn snapshot(&mut self) -> Result<Snapshot, String> {
        self.read_config()
            .map(|(snapshot, _)| snapshot)
            .map_err(String::from)
    }

    fn battery(&mut self) -> Result<Option<u8>, String> {
        if !self.caps.battery.read {
            return Ok(None);
        }
        self.battery_level().map_err(String::from)
    }

    fn apply(&mut self, cmd: Cmd, snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
        self.apply_batch(&[cmd], snap)
    }

    /// 一轮输入里把同一 4 字节块的读-改-写合并，最后统一提交一次。
    ///
    /// 这里只到“提交”为止：回读要等 150 ms 通信保护间隔，由采集线程在
    /// 等待期间继续接收命令，然后调用 [`Self::confirm`]。DPI 的 X/Y 仍
    /// 成对写入；任何一条命令非法都不会留下半批写入。
    fn apply_batch(
        &mut self,
        cmds: &[Cmd],
        snap: &mut Snapshot,
    ) -> Result<WriteOutcome, WriteError> {
        if self.read_only {
            return Err(WriteError::Rejected("只读诊断会话不能写入设备".into()));
        }
        if !self.writable {
            return Err(WriteError::Rejected(
                "该型号尚未完成真机验证，当前只允许读取".into(),
            ));
        }
        let mut blocks: BTreeMap<u32, ([u8; 4], bool)> = BTreeMap::new();
        let mut dpi_loaded = false;

        for cmd in cmds {
            if !self.caps.supports(*cmd) {
                return Err(WriteError::Rejected("该设备不支持这个设置".into()));
            }
            match *cmd {
                Cmd::Refresh => {}
                Cmd::Polling(hz) => {
                    if !self.limits.polling_hz.contains(&hz) {
                        return Err(WriteError::Rejected(format!("不支持的回报率：{hz} Hz")));
                    }
                    // 寄存器存的是整数毫秒间隔；2000 Hz 以上没有整数毫秒
                    // 编码，明确拒绝而不是截断。
                    let ms = interval_ms_from_hz(hz).ok_or_else(|| {
                        WriteError::Rejected(format!("{hz} Hz 无法编码成毫秒间隔"))
                    })?;
                    let e = self
                        .load_block(&mut blocks, self.layout.poll_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[0] != ms {
                        e.0[0] = ms;
                        e.1 = true;
                    }
                }
                Cmd::Motion(on) => {
                    let v = on as u8;
                    let e = self
                        .load_block(&mut blocks, self.layout.lod_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[1] != v {
                        e.0[1] = v;
                        e.1 = true;
                    }
                }
                Cmd::Lod(v) => {
                    let v = v.clamp(self.limits.lod.0, self.limits.lod.1);
                    let e = self
                        .load_block(&mut blocks, self.layout.lod_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[0] != v {
                        e.0[0] = v;
                        e.1 = true;
                    }
                }
                Cmd::Line(on) => {
                    let idx = self.layout.flags_offset;
                    let bit = self.layout.line_flag;
                    let e = self
                        .load_block(&mut blocks, self.layout.debounce_addr)
                        .map_err(WriteError::Rejected)?;
                    let v = if on { e.0[idx] & !bit } else { e.0[idx] | bit };
                    if e.0[idx] != v {
                        e.0[idx] = v;
                        e.1 = true;
                    }
                }
                Cmd::Wave(on) => {
                    let idx = self.layout.flags_offset;
                    let bit = self.layout.wave_flag;
                    let e = self
                        .load_block(&mut blocks, self.layout.debounce_addr)
                        .map_err(WriteError::Rejected)?;
                    let v = if on { e.0[idx] & !bit } else { e.0[idx] | bit };
                    if e.0[idx] != v {
                        e.0[idx] = v;
                        e.1 = true;
                    }
                }
                Cmd::Debounce(v, press) => {
                    let v = v.clamp(self.limits.debounce.0, self.limits.debounce.1);
                    let idx = if press {
                        self.layout.debounce_press_at
                    } else {
                        self.layout.debounce_release_at
                    };
                    let e = self
                        .load_block(&mut blocks, self.layout.debounce_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[idx] != v {
                        e.0[idx] = v;
                        e.1 = true;
                    }
                }
                Cmd::Sleep(m) => {
                    let m = m.clamp(self.limits.sleep.0, self.limits.sleep.1);
                    let idx = self.layout.sleep_at;
                    let e = self
                        .load_block(&mut blocks, self.layout.debounce_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[idx] != m {
                        e.0[idx] = m;
                        e.1 = true;
                    }
                }
                Cmd::Activate(i) => {
                    // 静默 clamp 会把“切到第 5 档”写成别的档，用户却看到
                    // 成功；越界必须在写设备前拒绝。
                    let count = snap.stage_count.clamp(1, self.layout.max_stages) as u32;
                    if i as u32 >= count {
                        return Err(WriteError::Rejected(format!(
                            "dpi stage {i} out of range (0..{count})"
                        )));
                    }
                    let e = self
                        .load_block(&mut blocks, self.layout.active_stage_addr)
                        .map_err(WriteError::Rejected)?;
                    if e.0[0] != i {
                        e.0[0] = i;
                        e.1 = true;
                    }
                }
                Cmd::Dpi(stage, value) => {
                    // `stage` selects a fixed 2-byte EEPROM slot; an out-of-range
                    // index would read-modify-write unrelated cells. Reject it
                    // here at the protocol boundary rather than trusting the
                    // caller to pass a stage the device actually has.
                    let count = snap.stage_count.clamp(1, self.layout.max_stages) as u32;
                    if stage as u32 >= count {
                        return Err(WriteError::Rejected(format!(
                            "dpi stage {stage} out of range (0..{count})"
                        )));
                    }
                    let value = value.clamp(self.limits.dpi.0, self.limits.dpi.1);
                    let bytes = value.to_le_bytes();
                    // DPI 表按整表读：相邻 4 字节块可能装着相同的 DPI，
                    // 逐块读会被“与上一条应答不同”的判据误杀。
                    if !dpi_loaded {
                        dpi_loaded = true;
                        for base in [self.layout.dpi_x_addr, self.layout.dpi_y_addr] {
                            let len = self.layout.dpi_read_len;
                            for (addr, arr) in
                                self.read_blocks(base, len).map_err(WriteError::Rejected)?
                            {
                                blocks.entry(addr).or_insert((arr, false));
                            }
                        }
                    }
                    // X/Y 两个块都要写，避免拆轴型号只改了一半。
                    for base in [self.layout.dpi_x_addr, self.layout.dpi_y_addr] {
                        let addr = base + stage as u32 * 2;
                        let mut done = 0usize;
                        for (block, off, n) in aligned_blocks(addr, 2) {
                            let e = self
                                .load_block(&mut blocks, block)
                                .map_err(WriteError::Rejected)?;
                            if e.0[off..off + n] != bytes[done..done + n] {
                                e.0[off..off + n].copy_from_slice(&bytes[done..done + n]);
                                e.1 = true;
                            }
                            done += n;
                        }
                    }
                }
            }
        }

        // 上一批失败可能把修改留在了设备暂存区。协议没有撤销命令，唯一的
        // 清除方式是往同一块再写一次：读设备当前实际值（`load_block` 走读
        // 命令，看不到暂存区），标脏重写，让这次提交把它顶掉。用户这批也要
        // 改同一块时，直接用新值覆盖，所以放在合批之后。
        if !self.staged_left.is_empty() {
            let leftover: Vec<u32> = self.staged_left.iter().copied().collect();
            for &addr in &leftover {
                let e = self.load_block(&mut blocks, addr).map_err(|e| {
                    // 读不到实际值就没法安全清除残留；这批整体不写，下次再试。
                    WriteError::Unconfirmed(format!(
                        "上一批写入可能仍留在设备暂存区，重读 0x{addr:04X} 失败：{e}"
                    ))
                })?;
                // 无条件标脏：值相同也要再写一遍才能顶掉暂存槽里的字节。
                e.1 = true;
            }
            crate::log::line(
                "INFO",
                &format!(
                    "{} 准备用实际值覆盖上一批未确认写入留下的暂存块（{} 块）",
                    self.layout.name,
                    leftover.len()
                ),
            );
        }

        let dirty_blocks: Vec<(u32, [u8; 4])> = blocks
            .iter()
            .filter(|(_, (_, dirty))| *dirty)
            .map(|(&addr, (bytes, _))| (addr, *bytes))
            .collect();
        if dirty_blocks.is_empty() {
            return Ok(WriteOutcome::Unchanged);
        }

        let started = self.clock.now();
        // 发了就算“可能进了暂存区”：写命令超时或回错时，驱动分不清设备
        // 到底收下了没有，保守地全部记下来。
        let mut sent: Vec<u32> = Vec::with_capacity(dirty_blocks.len());
        for (addr, bytes) in &dirty_blocks {
            sent.push(*addr);
            if let Err(e) = self.write_raw(*addr, bytes) {
                // 已经写了一部分：结果不可假定，交给采集线程标记未确认并
                // 重读实际配置，而不是自动重放整个事务。
                self.guard_until = Some(self.clock.now() + COMMIT_GUARD);
                self.pending.clear();
                self.staged_left.extend(sent.iter().copied());
                crate::log::line(
                    "WARN",
                    &format!(
                        "{} 写入 0x{addr:04X} 失败（{e}），提交结果未确认",
                        self.layout.name
                    ),
                );
                return Err(WriteError::Unconfirmed(e));
            }
        }
        if let Err(e) = self.commit() {
            self.guard_until = Some(self.clock.now() + COMMIT_GUARD);
            self.pending.clear();
            // 提交可能已经落盘、只是应答丢了。两种结果都只需“按实际值重写
            // 一次这些块”就能收敛，所以不区分。
            self.staged_left.extend(sent.iter().copied());
            crate::log::line(
                "WARN",
                &format!(
                    "{} 提交应答超时（{e}），已等待 {} ms，结果未确认",
                    self.layout.name,
                    self.clock
                        .now()
                        .saturating_duration_since(started)
                        .as_millis()
                ),
            );
            return Err(WriteError::Unconfirmed(e));
        }

        // 清理批也可能中途失败，只有提交成功后才能忘掉尚未覆盖的旧残留。
        self.staged_left.clear();
        self.pending = dirty_blocks;
        self.guard_until = Some(self.clock.now() + COMMIT_GUARD);
        Ok(WriteOutcome::Committed)
    }

    /// 提交后的只读校验。读回完整配置，和本次提交的每个目标块逐一比对。
    ///
    /// 读取失败时保留目标块，采集线程可以只重试读取；一旦读成功，即使值
    /// 不一致也不再保留目标——设备实际值已经知道，不能靠重放写入去“修复”。
    fn confirm(&mut self, snap: &mut Snapshot) -> Result<ConfirmResult, String> {
        let (fresh, blocks) = self.read_config()?;
        let pending = std::mem::take(&mut self.pending);

        let mut mismatch = None;
        for (addr, expected) in &pending {
            match blocks.get(addr) {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    mismatch = Some(format!(
                        "0x{addr:04X} 回读 {} != 写入 {}",
                        hex(actual),
                        hex(expected)
                    ));
                }
                None => mismatch = Some(format!("0x{addr:04X} 不在本次读取范围")),
            }
        }

        *snap = fresh;
        match mismatch {
            Some(m) => {
                crate::log::line("WARN", &format!("{} 写入确认失败：{m}", self.layout.name));
                Ok(ConfirmResult::Mismatch(m))
            }
            None if pending.is_empty() => Ok(ConfirmResult::ReadOnly),
            None => Ok(ConfirmResult::Verified),
        }
    }

    fn next_io_at(&self) -> Option<Instant> {
        self.guard_until
    }

    fn link_alive(&self) -> bool {
        self.io.alive()
    }
}

/// 4 字节块的可读十六进制形式，只用于确认失败的日志/错误信息。
fn hex(b: &[u8; 4]) -> String {
    b.iter().map(|v| format!("{v:02x}")).collect()
}

#[cfg(test)]
mod tests;
