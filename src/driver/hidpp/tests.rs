//! 从 `hidpp` 拆出的单元测试模块。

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
        known_identity_features: Vec::new(),
        unit_id: None,
        f_battery: None,
        f_dpi: Some(3),
        f_onboard: Some(7),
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

/// 别的槽位迟到的身份帧（设备索引不匹配）也必须脱敏 Unit UUID。
#[test]
fn late_identity_frame_from_another_slot_is_redacted() {
    let mut frame = vec![0u8; REPORT_LEN];
    frame[..4].copy_from_slice(&[0x11, 2, 2, 0x00]);
    frame[5..9].copy_from_slice(&[0x56, 0x78, 0xAB, 0xCD]);
    let (io, _sends) = ScriptIo::script(vec![Some(frame)]);
    let mut dev = hidpp_with(io);
    dev.f_fw = Some(2);
    dev.note_identity_feature(2);
    crate::driver::trace::begin();
    let reply = dev.call(2, 0, &[]).unwrap();
    assert!(reply.is_none(), "别的槽位帧不能当成本次请求的应答");
    let (frames, _) = crate::driver::trace::take();
    assert!(frames
        .iter()
        .any(|frame| frame.outcome == Some("other-device")));
    assert!(frames
        .iter()
        .all(|frame| !frame.hex.contains("56 78 AB CD")));
    assert!(frames.iter().any(|frame| frame.hex.contains("XX XX XX XX")));
}

/// 切到扇区里的中间 0 档或越界值不能把无效 DPI 写进传感器：校验阶段就拒绝。
#[test]
fn activate_rejects_unconfigured_or_out_of_range_stage_value() {
    for (dpi, stage) in [
        (vec![400, 0, 1600], 1),
        (vec![400, 100, 1600], 1),
        (vec![400, 13000, 1600], 1),
    ] {
        let (io, state) = FakeIo::new(fake_sector(), 800);
        let mut dev = test_hidpp(io);
        let mut snap = Snapshot {
            dpi,
            stage_count: 3,
            stage_active: 0,
            ..Snapshot::default()
        };
        let before = state.lock().unwrap().sent.len();
        let err = dev.apply(Cmd::Activate(stage), &mut snap).unwrap_err();
        assert!(matches!(err, WriteError::Rejected(_)), "{err:?}");
        assert_eq!(
            state.lock().unwrap().sent.len(),
            before,
            "拒绝必须发生在任何写帧之前"
        );
    }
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
    let expected = caps_for(
        dev.caps,
        dev.f_dpi.is_some(),
        dev.f_battery.is_some(),
        dev.layout.is_some() && dev.f_onboard.is_some() && dev.profile_sector.is_some(),
    );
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
