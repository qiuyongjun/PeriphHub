//! 从 `rapoo` 拆出的单元测试模块。

use super::*;
use crate::driver::clock::VirtualClock;

/// 从注册表取 VT1 Pro 的布局：布局是数据，测试不再引用 Rust 常量，
/// 否则数据文件改错时测试照样通过。
fn vt1_spec() -> crate::driver::DriverSpec {
    crate::driver::profile(0x24AE, 0x1214)
        .and_then(|p| p.driver)
        .expect("VT1 Pro 注册项")
}

fn vt1() -> &'static RapooLayout {
    let crate::driver::Layout::Rapoo(layout) = vt1_spec().protocol.layout() else {
        panic!("VT1 Pro 必须带 Rapoo 布局");
    };
    layout
}

/// 7 档是 VT1 Pro 的协议上限（DPI X/Y 各 14 字节）。再大就意味着
/// "档位数"那个字节其实是第 8 档的 DPI 低字节，读会读错、写会写坏
/// 别的寄存器；上限来自 layout，而不是驱动里的常量。
#[test]
fn stage_count_never_exceeds_the_dpi_table() {
    let max = vt1().max_stages;
    assert_eq!(stages_from_raw(0, max), 1);
    assert_eq!(stages_from_raw(6, max), 7);
    assert_eq!(stages_from_raw(7, max), 7);
    // 坏帧：debug 下也不能 panic。
    assert_eq!(stages_from_raw(0xFF, max), 7);
}

/// 写帧判定决定回放测试能不能守住"只读会话不写设备"：读和电量必须放过，
/// 写块与提交必须命中。字节布局错一位，断言就变成永远通过。
#[test]
fn write_frames_are_told_apart_from_reads() {
    assert!(!is_write_frame(&read_frame(0x0880, 4).unwrap()));
    assert!(!is_write_frame(&battery_frame()));
    assert!(is_write_frame(&write_frame(0x08C3, &[1, 2, 3]).unwrap()));
    assert!(is_write_frame(&commit_frame()));
    // 短帧不能 panic，也不能被当成写。
    assert!(!is_write_frame(&[0xBA, 0xA5]));
    assert!(!is_write_frame(&[]));
}

/// 布局里的地址/偏移必须自洽：索引越界会让采集线程 panic，地址错位会
/// 把无关的 EEPROM 单元当成 DPI/防抖写入。新增型号时先让这条测试通过。
#[test]
fn vt1_layout_is_internally_consistent() {
    let l = vt1();
    assert_eq!(l.name, "vt1-pro");
    assert!(l.stage_count_at < l.dpi_read_len);
    assert!(l.active_stage_at < l.dpi_read_len);
    assert!(l.max_stages >= 1);
    assert!((l.max_stages as usize) * 2 <= l.dpi_read_len);
    assert!(l.flags_offset < 4);
    assert!(l.debounce_press_at < 4);
    assert!(l.debounce_release_at < 4);
    assert!(l.sleep_at < 4);
    assert_eq!(l.debounce_addr + l.flags_offset as u32, 0x08C3);
}

/// 开机后第一帧 0xAA 应答的 `[2]` 是 0x7F，界面曾经显示成 127%。
#[test]
fn battery_byte_out_of_range_is_not_a_percentage() {
    assert_eq!(battery_percent(0), Some(0));
    assert_eq!(battery_percent(93), Some(93));
    assert_eq!(battery_percent(100), Some(100));
    assert_eq!(battery_percent(101), None);
    assert_eq!(battery_percent(0x7F), None);
    assert_eq!(battery_percent(0xFF), None);
}

/// 旧应答回放不只会给出 `> 100` 的值：提交应答 `01 7d 00…` 或读应答的
/// `[2]` 可能是 0，`[1]` 没有连接 flag，这种帧不能当成电量。
#[test]
fn battery_reply_needs_a_known_link_flag() {
    let mut r = [0u8; 32];
    r[0] = 1;
    r[1] = 2;
    r[2] = 71;
    assert_eq!(battery_reply(&r, vt1()), Some(71));
    r[1] = 1;
    r[2] = 0;
    assert_eq!(battery_reply(&r, vt1()), Some(0));
    // 提交应答 01 7d 00… 被回放。
    r[1] = 0x7d;
    r[2] = 0;
    assert_eq!(battery_reply(&r, vt1()), None);
    // flag 对但百分比超范围。
    r[1] = 2;
    r[2] = 0x7F;
    assert_eq!(battery_reply(&r, vt1()), None);
}

/// 帧头是协议契约：`BA A5 op`，地址小端写在 `[4..8]`，长度写在 `[3]`。
/// 这些字节以前散在 `read`/`write_raw`/`commit` 里，只有真机能验。
#[test]
fn frames_encode_the_wire_format() {
    let f = read_frame(0x0880, 4).expect("4 bytes fit");
    assert_eq!(&f[..4], &[RID, 0xA5, 0xA4, 4]);
    assert_eq!(&f[4..8], &0x0880u32.to_le_bytes());
    assert!(read_frame(0x0880, 29).is_err());

    let f = write_frame(0x08C3, &[1, 2, 3]).expect("3 bytes fit");
    assert_eq!(&f[..4], &[RID, 0xA5, 0xA5, 3]);
    assert_eq!(&f[4..8], &0x08C3u32.to_le_bytes());
    assert_eq!(&f[8..11], &[1, 2, 3]);
    assert!(f[11..].iter().all(|&b| b == 0));
    assert!(write_frame(0, &[0u8; 25]).is_err());

    assert_eq!(&commit_frame()[..3], &[RID, 0xA5, 0xA3]);
    assert_eq!(&battery_frame()[..3], &[RID, 0xA5, 0xAA]);
}

/// 连续两次读同一寄存器且值没变时，应答与上一条逐字节相同；这必须
/// 当成合法应答，否则第二次修改（或写后回读）会被判成"设备无响应"。
#[test]
fn identical_reply_is_only_stale_for_a_different_read() {
    let prev = [0x11u8; 32];
    let same = prev;
    assert!(is_fresh(false, &same, &prev, false));
    assert!(!is_fresh(true, &same, &prev, false));
    assert!(is_fresh(true, &same, &prev, true));

    let mut changed = prev;
    changed[4] = 0x22;
    assert!(is_fresh(true, &changed, &prev, false));
}

/// 4 字节对齐切分：起点不在块首时先补齐，末尾不足一块按实际长度切。
/// `write_field` 的每一次读-改-写都由它决定，偏移算错会写到相邻字段。
#[test]
fn aligned_blocks_covers_any_range_without_gaps() {
    assert_eq!(aligned_blocks(0x0888, 0).collect::<Vec<_>>(), vec![]);
    assert_eq!(
        aligned_blocks(0x0888, 2).collect::<Vec<_>>(),
        vec![(0x0888, 0, 2)]
    );
    assert_eq!(
        aligned_blocks(0x0881, 7).collect::<Vec<_>>(),
        vec![(0x0880, 1, 3), (0x0884, 0, 4)]
    );
    assert_eq!(
        aligned_blocks(0x0896, 1).collect::<Vec<_>>(),
        vec![(0x0894, 2, 1)]
    );

    // 任意起点/长度：每个块都从块首 + off 开始，拼起来正好覆盖整段。
    let (addr, len) = (0x087F, 11);
    let mut at = addr;
    for (block, off, n) in aligned_blocks(addr, len) {
        assert_eq!(block + off as u32, at);
        assert_eq!(block % 4, 0);
        assert!(off + n <= 4);
        at += n as u32;
    }
    assert_eq!(at, addr + len as u32);
}

/// 提交必须认实测的 `01 7d`；回放的读/写应答不能被当成提交成功。
#[test]
fn commit_reply_must_be_the_measured_confirmation() {
    let mut r = [0u8; 32];
    r[0] = 1;
    r[1] = 0x7D;
    assert!(Reply::Commit.accepts(&r, vt1()));
    r[1] = 0x00;
    assert!(!Reply::Commit.accepts(&r, vt1()), "写/读应答不能冒充提交");
    assert!(Reply::Write.accepts(&r, vt1()));
    r[1] = 0x02;
    assert!(!Reply::Write.accepts(&r, vt1()));
}

/// 应答完整性下限：读必须覆盖状态头与本次数据，写/提交/电量只要求
/// 协议真正会读的字段。控制端点的短但完整应答靠它放行。
#[test]
fn reply_need_covers_the_requested_data() {
    assert_eq!(Reply::Read.need(1), 5);
    assert_eq!(Reply::Read.need(4), 8);
    assert_eq!(Reply::Read.need(24), 28);
    // 控制端点写应答只回 `01 <ack>` 两字节，真机实测如此；ack 已足够判形状。
    assert_eq!(Reply::Write.need(4), 2);
    assert_eq!(Reply::Commit.need(0), 2);
    assert_eq!(Reply::Battery.need(0), 3);
}

// ---- 合批与写入校验的假设备 -------------------------------------------

use super::super::transport::SendError;
use std::sync::{Arc, Mutex};

struct FakeState {
    mem: BTreeMap<u32, [u8; 4]>,
    /// `0xA5` 写入先停在这里；只有 `0xA3` 提交才落到 `mem`，读命令看不到。
    staged: BTreeMap<u32, [u8; 4]>,
    /// 真机应答缓冲区会一直重复上一条应答，直到下一条命令覆盖它。
    reply: Vec<u8>,
    commits: usize,
    writes: usize,
    reads: usize,
    /// 写命令仍回 OK，但不进暂存区：模拟接收器吞命令。
    drop_writes: bool,
    /// 提交命令被吞：暂存写入不落盘，也不回提交应答。
    drop_commit: bool,
    /// 指定块写入返回错误状态，模拟部分块失败。
    fail_write_at: Option<u32>,
    /// 提交已经生效、只是应答丢了：缓冲区保持上一条应答。
    lose_commit_reply: bool,
    /// 只吞掉下一条读命令的应答，用来确认读仍在自动重试。
    drop_read_once: bool,
}

#[derive(Clone)]
struct FakeIo(Arc<Mutex<FakeState>>);

impl FakeIo {
    fn new() -> (Self, Arc<Mutex<FakeState>>) {
        let mut mem = BTreeMap::new();
        for (addr, bytes) in [
            (vt1().poll_addr, [1u8, 0, 1, 0xFF]),
            (vt1().lod_addr, [2, 1, 1, 0]),
            (vt1().debounce_addr, [8, 8, 10, 0]),
            (vt1().active_stage_addr, [0, 0, 0, 0]),
        ] {
            mem.insert(addr, bytes);
        }
        for addr in 0..4u32 {
            mem.insert(vt1().dpi_x_addr + addr * 4, [0x90, 0x01, 0x20, 0x03]);
            // Y 表尾部与 X 不同，模拟真机上那几字节是档位/档数而非 DPI，
            // 避免整表回读跟 X 逐字节相同被当成过期应答。
            let y = if addr == 3 {
                [0x90, 0x01, 0x00, 0x00]
            } else {
                [0x90, 0x01, 0x20, 0x03]
            };
            mem.insert(vt1().dpi_y_addr + addr * 4, y);
        }
        let state = Arc::new(Mutex::new(FakeState {
            mem,
            staged: BTreeMap::new(),
            reply: Vec::new(),
            commits: 0,
            writes: 0,
            reads: 0,
            drop_writes: false,
            drop_commit: false,
            fail_write_at: None,
            lose_commit_reply: false,
            drop_read_once: false,
        }));
        (Self(state.clone()), state)
    }
}

impl HidTransport for FakeIo {
    fn send(&mut self, report: &[u8]) -> Result<(), SendError> {
        let mut s = self.0.lock().unwrap();
        let addr = u32::from_le_bytes([report[4], report[5], report[6], report[7]]);
        let len = report[3] as usize;
        let mut reply = vec![0u8; REPORT_LEN];
        reply[0] = 1;
        // 应答丢失：缓冲区里仍是上一条应答，接收器什么都不回。
        let mut keep_stale = false;
        match report[2] {
            0xA4 => {
                s.reads += 1;
                if s.drop_read_once {
                    s.drop_read_once = false;
                    keep_stale = true;
                }
                for i in 0..len {
                    let a = addr + i as u32;
                    let block = a & !3;
                    let off = (a - block) as usize;
                    let bytes = s.mem.get(&block).copied().unwrap_or([0; 4]);
                    reply[4 + i] = bytes[off];
                }
            }
            0xA5 => {
                s.writes += 1;
                if s.fail_write_at.is_some_and(|block| block == addr & !3) {
                    // 设备拒绝这个块：后面的块不能再写，整批不能提交。
                    reply[0] = 0xE1;
                } else if !s.drop_writes {
                    let block = addr & !3;
                    let off = (addr - block) as usize;
                    let base = s
                        .staged
                        .get(&block)
                        .or_else(|| s.mem.get(&block))
                        .copied()
                        .unwrap_or([0; 4]);
                    let mut bytes = base;
                    bytes[off..off + len].copy_from_slice(&report[8..8 + len]);
                    s.staged.insert(block, bytes);
                }
            }
            0xA3 => {
                s.commits += 1;
                if s.drop_commit {
                    // 提交被吞：暂存写入不落盘，缓冲区保持上一条应答。
                    keep_stale = true;
                } else {
                    for (block, bytes) in std::mem::take(&mut s.staged) {
                        s.mem.insert(block, bytes);
                    }
                    if s.lose_commit_reply {
                        keep_stale = true;
                    } else {
                        reply[1] = 0x7D;
                    }
                }
            }
            0xAA => {
                reply[1] = 1;
                reply[2] = 50;
            }
            _ => {}
        }
        if !keep_stale {
            s.reply = reply;
        }
        Ok(())
    }

    fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let s = self.0.lock().unwrap();
        Ok((!s.reply.is_empty()).then(|| s.reply.clone()))
    }

    fn alive(&self) -> bool {
        true
    }
}

/// 按脚本逐帧返回应答的传输：用来验证短帧、忙状态和错误帧的轨迹标注。
struct ScriptIo(Vec<Option<Vec<u8>>>);

impl HidTransport for ScriptIo {
    fn send(&mut self, _report: &[u8]) -> Result<(), SendError> {
        Ok(())
    }

    fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        Ok(if self.0.is_empty() {
            None
        } else {
            self.0.remove(0)
        })
    }

    fn alive(&self) -> bool {
        true
    }
}

fn rapood_with_io(io: Box<dyn HidTransport>) -> Rapoo {
    rapood_with_clock(io, Arc::new(VirtualClock::new()))
}

/// 注入指定时钟的驱动：回放测试把传输层的时钟传进来，驱动的命令间隔、
/// 提交保护期与回放的应答排期共用同一条虚拟时间轴。
fn rapood_with_clock(io: Box<dyn HidTransport>, clock: Arc<dyn Clock>) -> Rapoo {
    Rapoo {
        io,
        clock,
        layout: vt1(),
        last: Cell::new([0u8; 32]),
        last_read: Cell::new(None),
        bad_battery: Cell::new(None),
        guard_until: None,
        pending: Vec::new(),
        staged_left: BTreeSet::new(),
        limits: crate::driver::profile(0x24AE, 0x1214)
            .and_then(|p| p.driver)
            .expect("VT1 Pro 注册项")
            .limits,
        caps: Caps::MOUSE_FULL,
        read_only: false,
        writable: true,
    }
}

fn test_rapoo(io: FakeIo) -> Rapoo {
    rapood_with_io(Box::new(io))
}

/// 回放真机笔记里的只读序列：busy、吞命令后的过期应答、短帧和丢应答
/// 重发都能被稳定消化，整个会话不出现任何写/提交帧。
#[test]
fn replay_read_only_session_matches_the_captured_sequence() {
    let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
        "rapoo/vt1-pro/wired/read_config.json",
    );
    let expected = transport.expected_requests();
    let clock = transport.clock();
    let mut dev = rapood_with_clock(Box::new(transport), clock);

    let snap = dev.read_only_snapshot().expect("回放只读快照");
    assert_eq!(snap.polling_hz, 1000);
    assert_eq!(snap.lod, 2);
    assert!(!snap.motion, "有线实测移动同步为 0");
    assert_eq!(snap.stage_count, 7);
    assert_eq!(snap.stage_active, 3);
    assert_eq!(snap.dpi, vec![400, 800, 1200, 1600, 3200, 6400, 26000]);
    assert_eq!((snap.debounce_press, snap.debounce_release), (8, 8));
    assert_eq!(snap.sleep_min, 10);
    assert!(!snap.line_corr && !snap.wave_corr);

    assert_eq!(dev.read_only_battery().expect("回放电量"), Some(71));
    assert_eq!(log.sent().len(), expected, "回放表必须恰好用完");
    log.assert_read_only(vt1_spec().protocol);
}

/// 控制端点只回 8 字节：4 字节读要接受短但完整的应答，24 字节 DPI
/// 读仍要求 32 字节；回放结果必须与整帧会话一致。
#[test]
fn replay_control_endpoint_short_replies_match_the_snapshot() {
    let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
        "rapoo/vt1-pro/wired/read_config_short.json",
    );
    let expected = transport.expected_requests();
    let clock = transport.clock();
    let mut dev = rapood_with_clock(Box::new(transport), clock);

    let snap = dev.read_only_snapshot().expect("短应答回放快照");
    assert_eq!(snap.polling_hz, 500, "8 字节应答里的 02 00 01 FF");
    assert_eq!(snap.lod, 2);
    assert_eq!(snap.stage_count, 7);
    assert_eq!(snap.stage_active, 3);
    assert_eq!(snap.dpi, vec![400, 800, 1200, 1600, 3200, 6400, 26000]);
    assert_eq!((snap.debounce_press, snap.debounce_release), (8, 8));
    assert_eq!(snap.sleep_min, 10);
    assert!(!snap.motion && !snap.line_corr && !snap.wave_corr);

    assert_eq!(log.sent().len(), expected, "回放表必须恰好用完");
    log.assert_read_only(vt1_spec().protocol);
}

fn seven_stages() -> Snapshot {
    Snapshot {
        stage_count: 7,
        dpi: vec![400, 800, 1600, 3200, 6400, 26000, 1000],
        ..Snapshot::default()
    }
}

/// 同一 4 字节块里的两个字段只读一次、写一次、提交一次。
#[test]
fn batch_merges_fields_in_the_same_block() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();
    let outcome = dev
        .apply_batch(&[Cmd::Motion(true), Cmd::Lod(3)], &mut snap)
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Committed, "提交后等只读确认");
    assert_eq!(
        dev.confirm(&mut snap).unwrap(),
        ConfirmResult::Verified,
        "回读一致才算确认"
    );

    let s = state.lock().unwrap();
    assert_eq!(s.writes, 1, "Motion/Lod 共用同一块");
    assert_eq!(s.commits, 1, "整批只提交一次");
    assert_eq!(s.mem[&vt1().lod_addr], [3, 1, 1, 0]);
    assert_eq!(snap.lod, 3);
    assert!(snap.motion);
}

/// 一次改两个档位：X/Y 仍成对写入，但只提交一次。
#[test]
fn batch_writes_all_dpi_blocks_with_one_commit() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();
    let outcome = dev
        .apply_batch(&[Cmd::Dpi(1, 1200), Cmd::Dpi(2, 2400)], &mut snap)
        .unwrap();
    assert_eq!(outcome, WriteOutcome::Committed);
    assert_eq!(
        dev.confirm(&mut snap).unwrap(),
        ConfirmResult::Verified,
        "X/Y 两个写入目标都要校验"
    );

    let s = state.lock().unwrap();
    assert_eq!(s.writes, 4, "两档 × X/Y 各一个块");
    assert_eq!(s.commits, 1);
    // 第 1 档的 2 字节从 0x088A 开始，落在 0x0888 块内偏移 2。
    let x1 = s.mem[&vt1().dpi_x_addr];
    assert_eq!(u16::from_le_bytes([x1[2], x1[3]]), 1200);
    let y2 = s.mem[&(vt1().dpi_y_addr + 4)];
    assert_eq!(u16::from_le_bytes([y2[0], y2[1]]), 2400);
    assert_eq!(snap.dpi[1], 1200);
    assert_eq!(snap.dpi[2], 2400);
}

/// 只读诊断入口：快照和电量都只发读命令，不写寄存器、不提交。
#[test]
fn read_only_session_never_writes() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    let snap = dev.read_only_snapshot().expect("只读快照");
    assert_eq!(snap.polling_hz, 1000);
    let _ = dev.read_only_battery().expect("只读电量");
    let s = state.lock().unwrap();
    assert_eq!(s.writes, 0, "只读会话不能写寄存器");
    assert_eq!(s.commits, 0, "只读会话不能提交");
}

/// 未验证型号：写入在驱动边界拒绝，一个寄存器都不改。
#[test]
fn unverified_session_rejects_writes() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    dev.writable = false;
    let mut snap = seven_stages();
    let before = {
        let s = state.lock().unwrap();
        (s.writes, s.commits)
    };

    assert!(matches!(
        dev.apply(Cmd::Lod(3), &mut snap),
        Err(WriteError::Rejected(_))
    ));
    let s = state.lock().unwrap();
    assert_eq!(
        (s.writes, s.commits),
        before,
        "未验证型号不能写寄存器或提交"
    );
}

/// 只读会话的变更路径必须在驱动边界拒绝，不能靠调用方自觉只调读取方法。
#[test]
fn read_only_session_rejects_writes() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    dev.read_only = true;
    let mut snap = seven_stages();
    let before = {
        let s = state.lock().unwrap();
        (s.writes, s.commits)
    };

    assert!(matches!(
        dev.apply(Cmd::Lod(3), &mut snap),
        Err(WriteError::Rejected(_))
    ));
    assert!(matches!(
        dev.apply_batch(&[Cmd::Lod(3)], &mut snap),
        Err(WriteError::Rejected(_))
    ));

    let s = state.lock().unwrap();
    assert_eq!((s.writes, s.commits), before, "只读会话不能写寄存器或提交");
}

/// 125/250/500/1000 Hz 的寄存器编码回归：领域单位是 Hz，写进 0x0880
/// 的必须仍是原固件的整数毫秒（8/4/2/1），换单位不能改发包。
#[test]
fn polling_rates_keep_the_original_ms_encoding() {
    for (hz, ms) in [(125u16, 8u8), (250, 4), (500, 2), (1000, 1)] {
        let (io, state) = FakeIo::new();
        let mut dev = test_rapoo(io);
        let mut snap = seven_stages();
        dev.apply(Cmd::Polling(hz), &mut snap).unwrap();
        let s = state.lock().unwrap();
        assert_eq!(s.mem[&vt1().poll_addr][0], ms, "{hz} Hz 应写成 {ms} ms");
    }
}

/// 现有固件只开放到 1000 Hz。2000+ 在领域里能表示（u16 Hz），但写入
/// 入口必须拒绝：寄存器只有整数毫秒编码，型号档位表里也没有这些值。
#[test]
fn rates_above_1000_hz_are_rejected_without_writing() {
    let (io, state) = FakeIo::new();
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();
    for hz in [2000u16, 4000, 8000] {
        let err = dev.apply(Cmd::Polling(hz), &mut snap).unwrap_err();
        assert!(matches!(err, WriteError::Rejected(_)), "{hz} Hz 应拒绝");
    }
    assert_eq!(state.lock().unwrap().writes, 0, "被拒绝的命令不能写设备");
    assert_eq!(snap.polling_hz, 0, "快照保持原值");
}

/// 写命令回 OK 但没落盘时，提交后的只读确认必须把这次写入判为失败；
/// 确认只读，不会自动重放写入。
#[test]
fn swallowed_write_is_caught_by_read_back() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_writes = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();
    let outcome = dev.apply(Cmd::Polling(500), &mut snap).unwrap();
    assert_eq!(outcome, WriteOutcome::Committed);
    let writes_after_apply = state.lock().unwrap().writes;

    match dev.confirm(&mut snap).unwrap() {
        ConfirmResult::Mismatch(m) => assert!(m.contains("回读"), "{m}"),
        other => panic!("未落盘必须判为 Mismatch，实际 {other:?}"),
    }
    assert_eq!(
        state.lock().unwrap().writes,
        writes_after_apply,
        "确认失败不能重放写入"
    );
}

/// 提交已经生效、应答却在半路丢了：结果未知，但**不能**再提交一次。
/// 重发会把一个"不知道有没有写进去"变成"EEPROM 被擦写两遍"。
#[test]
fn a_lost_commit_reply_is_not_resent() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().lose_commit_reply = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    match dev.apply(Cmd::Lod(3), &mut snap).unwrap_err() {
        WriteError::Unconfirmed(m) => assert!(m.contains("超时"), "{m}"),
        other => panic!("提交结果未知必须报未确认，实际 {other:?}"),
    }
    assert_eq!(
        state.lock().unwrap().commits,
        1,
        "提交结果未知时不能再提交一次"
    );
    assert!(dev.pending.is_empty(), "未确认时不保留待校验目标");
}

/// 写入在提交前只进暂存区：提交被吞时寄存器保持原值。
#[test]
fn staged_writes_need_a_commit_to_take_effect() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_commit = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    match dev.apply(Cmd::Lod(3), &mut snap).unwrap_err() {
        WriteError::Unconfirmed(m) => assert!(m.contains("超时"), "{m}"),
        other => panic!("提交被吞必须报未确认，实际 {other:?}"),
    }
    let s = state.lock().unwrap();
    assert_eq!(s.commits, 1);
    assert_eq!(
        s.mem[&vt1().lod_addr],
        [2, 1, 1, 0],
        "没有提交就不能改寄存器"
    );
    assert_eq!(s.staged[&vt1().lod_addr], [3, 1, 1, 0], "写入应停在暂存区");
}

/// 多个脏块里有一个被设备拒绝：整批在提交前停止，已暂存的块不能落盘。
#[test]
fn a_partial_block_failure_stops_the_batch_before_commit() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().fail_write_at = Some(vt1().dpi_x_addr);
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    match dev.apply_batch(&[Cmd::Lod(3), Cmd::Dpi(1, 1200)], &mut snap) {
        Err(WriteError::Unconfirmed(m)) => assert!(m.contains("0xe1"), "{m}"),
        other => panic!("部分块失败必须报未确认，实际 {other:?}"),
    }
    let s = state.lock().unwrap();
    assert_eq!(s.commits, 0, "失败后不能提交");
    assert_eq!(
        s.mem[&vt1().lod_addr],
        [2, 1, 1, 0],
        "未提交的暂存写入不能生效"
    );
    assert_eq!(
        s.mem[&vt1().dpi_x_addr],
        [0x90, 0x01, 0x20, 0x03],
        "被拒绝的块不能落盘"
    );
}

/// 提交被吞后，写进暂存区的字节还留在设备里。下一批无关的修改绝不能
/// 把它们一起落盘：用户收到的是"未确认"，设备里却真的改了。
#[test]
fn a_leftover_staged_write_is_cleared_before_the_next_commit() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_commit = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    assert!(matches!(
        dev.apply(Cmd::Lod(3), &mut snap),
        Err(WriteError::Unconfirmed(_))
    ));
    assert_eq!(
        state.lock().unwrap().staged[&vt1().lod_addr],
        [3, 1, 1, 0],
        "失败批次确实把修改留在了暂存区"
    );
    assert!(
        dev.staged_left.contains(&vt1().lod_addr),
        "驱动必须记住可能残留的块"
    );

    state.lock().unwrap().drop_commit = false;
    assert_eq!(
        dev.apply(Cmd::Polling(500), &mut snap).unwrap(),
        WriteOutcome::Committed
    );
    {
        let s = state.lock().unwrap();
        assert_eq!(
            s.mem[&vt1().lod_addr],
            [2, 1, 1, 0],
            "上一批的休眠不能被下一次提交带进 EEPROM"
        );
        assert!(s.staged.is_empty(), "提交后暂存区必须清空");
    }
    assert!(dev.staged_left.is_empty(), "残留清完后不该再记着");

    // 恢复只发生一次：之后再没有脏块时不能白白提交一遍 EEPROM。
    let writes = state.lock().unwrap().writes;
    assert_eq!(
        dev.apply(Cmd::Refresh, &mut snap).unwrap(),
        WriteOutcome::Unchanged
    );
    assert_eq!(state.lock().unwrap().writes, writes, "没有修改就不该再写");
}

/// 清理批先失败时必须保留旧残留，第三批提交不能意外使第一批修改生效。
#[test]
fn cleanup_failure_keeps_leftovers_for_the_next_batch() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_commit = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    assert!(matches!(
        dev.apply(Cmd::Lod(3), &mut snap),
        Err(WriteError::Unconfirmed(_))
    ));
    {
        let mut s = state.lock().unwrap();
        s.drop_commit = false;
        s.fail_write_at = Some(vt1().poll_addr);
    }

    assert!(matches!(
        dev.apply(Cmd::Polling(500), &mut snap),
        Err(WriteError::Unconfirmed(_))
    ));
    assert!(
        dev.staged_left.contains(&vt1().lod_addr),
        "清理批在回报率块失败，尚未覆盖的 LOD 残留不能丢失"
    );
    assert!(dev.staged_left.contains(&vt1().poll_addr));
    assert_eq!(state.lock().unwrap().staged[&vt1().lod_addr], [3, 1, 1, 0]);

    state.lock().unwrap().fail_write_at = None;
    assert_eq!(
        dev.apply(Cmd::Polling(250), &mut snap).unwrap(),
        WriteOutcome::Committed
    );
    let s = state.lock().unwrap();
    assert_eq!(s.mem[&vt1().poll_addr][0], 4, "只能保存第三批的新回报率");
    assert_eq!(
        s.mem[&vt1().lod_addr],
        [2, 1, 1, 0],
        "第一批的 LOD 修改必须清除"
    );
    assert!(s.staged.is_empty());
    assert!(dev.staged_left.is_empty());
}

/// 写入中途被拒：排在它前面的块已经进了暂存区，只是没提交。下一批
/// 即使改的是同一块，也只能落盘这次的值；被拒的那块按实际值写回。
#[test]
fn a_rejected_write_does_not_leak_into_the_next_batch() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().fail_write_at = Some(vt1().dpi_x_addr);
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    assert!(matches!(
        dev.apply_batch(&[Cmd::Lod(3), Cmd::Dpi(1, 1200)], &mut snap),
        Err(WriteError::Unconfirmed(_))
    ));
    assert!(
        dev.staged_left.contains(&vt1().lod_addr),
        "失败前已经写过的块可能仍停在暂存区"
    );

    state.lock().unwrap().fail_write_at = None;
    assert_eq!(
        dev.apply(Cmd::Lod(4), &mut snap).unwrap(),
        WriteOutcome::Committed
    );
    let s = state.lock().unwrap();
    assert_eq!(s.mem[&vt1().lod_addr], [4, 1, 1, 0], "这次的值必须赢过残留");
    assert_eq!(
        s.mem[&vt1().dpi_x_addr],
        [0x90, 0x01, 0x20, 0x03],
        "被拒的 DPI 修改不能搭下一次提交的车"
    );
    assert!(dev.staged_left.is_empty());
}

/// 协议不回显地址：X/Y 整表逐字节相同时，新应答与过期回放无法区分。
/// 驱动必须保守地重发后报无应答，不能把 X 的数据当成 Y。
#[test]
fn truly_identical_xy_replies_are_never_guessed() {
    let (io, state) = FakeIo::new();
    {
        let mut s = state.lock().unwrap();
        let x: Vec<[u8; 4]> = (0..4u32)
            .map(|i| s.mem[&(vt1().dpi_x_addr + i * 4)])
            .collect();
        for (i, bytes) in x.into_iter().enumerate() {
            s.mem.insert(vt1().dpi_y_addr + i as u32 * 4, bytes);
        }
    }
    let mut dev = test_rapoo(io);
    let reads_before = state.lock().unwrap().reads;

    match dev.read_only_snapshot() {
        Err(ReadFailure::NoResponse(m)) => assert!(m.contains("超时"), "{m}"),
        Err(other) => panic!("应为无响应，实际 {other:?}"),
        Ok(_) => panic!("相同 X/Y 应答不能被猜成合法数据"),
    }
    assert!(
        state.lock().unwrap().reads > reads_before + 1,
        "必须先重发一次再放弃"
    );
}

/// 读超时仍是自动重发一次：读取没有副作用，重发只是再读一遍。
#[test]
fn a_dropped_read_is_still_retried() {
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_read_once = true;
    let mut dev = test_rapoo(io);
    let mut snap = seven_stages();

    let outcome = dev.apply(Cmd::Lod(3), &mut snap).unwrap();
    assert_eq!(outcome, WriteOutcome::Committed);
    assert_eq!(state.lock().unwrap().reads, 2, "读超时后应重发一次");
}

/// 重发不能只留一条请求：维护者按 `at_ms` 还原时，会把两次尝试的等待
/// 合成一次慢应答，误判设备响应时间。
#[test]
fn trace_keeps_every_retry_attempt() {
    crate::driver::trace::begin();
    let (io, state) = FakeIo::new();
    state.lock().unwrap().drop_read_once = true;
    let mut dev = test_rapoo(io);

    dev.read_only_snapshot().expect("只读快照");
    let (frames, dropped) = crate::driver::trace::take();

    assert_eq!(dropped, 0);
    let dirs: Vec<&str> = frames.iter().take(3).map(|f| f.dir).collect();
    assert_eq!(dirs, ["out", "out", "in"], "超时重发应留下两条请求帧");
}

/// 短帧、忙状态和错误帧都要进轨迹并标注处理结果，不能只在接受时记录。
#[test]
fn trace_marks_short_busy_and_error_replies() {
    crate::driver::trace::begin();
    let mut busy = vec![0u8; REPORT_LEN];
    busy[0] = 2;
    let mut ok = vec![0u8; REPORT_LEN];
    ok[0] = 1;
    ok[4] = 0xAA;
    let mut dev = rapood_with_io(Box::new(ScriptIo(vec![
        Some(vec![1u8]),
        Some(busy),
        Some(ok),
    ])));

    assert_eq!(dev.read(vt1().poll_addr, 1).unwrap(), vec![0xAA]);
    let (frames, _) = crate::driver::trace::take();
    let outcomes: Vec<_> = frames
        .iter()
        .filter(|f| f.dir == "in")
        .map(|f| f.outcome.expect("接收帧必须有处理结果"))
        .collect();
    assert_eq!(outcomes, ["short", "busy", "accepted"]);

    // 设备返回非预期状态时同样要留证据，而不是只留超时。
    crate::driver::trace::begin();
    let mut error = vec![0u8; REPORT_LEN];
    error[0] = 0x7F;
    let mut dev = rapood_with_io(Box::new(ScriptIo(vec![Some(error)])));
    assert!(dev.read(vt1().poll_addr, 1).is_err());
    let (frames, _) = crate::driver::trace::take();
    let outcome = frames
        .iter()
        .find(|f| f.dir == "in")
        .and_then(|f| f.outcome);
    assert_eq!(outcome, Some("error"));
}

/// 控制端点只回实际写出的字节：4 字节读的完整应答可能只有 8 字节。
/// 协议层按本次请求的长度放行并补零，轨迹同时保留原始短帧与补零后的
/// 接受帧，维护者能看出设备实际返回了多长。
#[test]
fn short_complete_reply_is_accepted_and_padded() {
    crate::driver::trace::begin();
    let mut dev = rapood_with_io(Box::new(ScriptIo(vec![Some(vec![
        1, 0, 0, 0, 0xAA, 0, 0, 0,
    ])])));

    assert_eq!(dev.read(vt1().poll_addr, 1).unwrap(), vec![0xAA]);

    let (frames, _) = crate::driver::trace::take();
    let incoming: Vec<_> = frames.iter().filter(|f| f.dir == "in").collect();
    let outcomes: Vec<_> = incoming
        .iter()
        .map(|f| f.outcome.expect("接收帧必须有处理结果"))
        .collect();
    assert_eq!(outcomes, ["short-ok", "accepted"]);
    assert_eq!(
        incoming[0].hex.split_whitespace().count(),
        8,
        "原始短帧保留实际长度"
    );
    assert_eq!(
        incoming[1].hex.split_whitespace().count(),
        REPORT_LEN,
        "接受帧是补零后的定长帧"
    );
}

/// 长读必须等到覆盖请求长度的应答：8 字节短帧不能满足 24 字节 DPI
/// 读，不能被补零后当成完整配置（否则读-改-写会写坏没有编辑的档位）。
#[test]
fn short_reply_that_misses_a_long_read_is_not_used() {
    crate::driver::trace::begin();
    let mut full = vec![0u8; REPORT_LEN];
    full[0] = 1;
    for i in 0..24 {
        full[4 + i] = 0x40 + i as u8;
    }
    let mut dev = rapood_with_io(Box::new(ScriptIo(vec![
        Some(vec![1, 0, 0, 0, 0xFF, 0, 0, 0]),
        Some(full),
    ])));

    let dpi = dev.read(vt1().dpi_x_addr, 24).expect("长读应等到完整应答");
    assert_eq!(dpi, (0x40..=0x57).collect::<Vec<u8>>());

    let (frames, _) = crate::driver::trace::take();
    let outcomes: Vec<_> = frames
        .iter()
        .filter(|f| f.dir == "in")
        .map(|f| f.outcome.expect("接收帧必须有处理结果"))
        .collect();
    assert_eq!(outcomes, ["short", "accepted"], "8 字节短帧必须被拒绝");
}
