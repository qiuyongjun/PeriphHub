//! 从 `devices` 拆出的单元测试模块。

use super::*;
use crate::driver::clock::VirtualClock;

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
        fn apply(&mut self, _cmd: Cmd, _snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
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
///
/// 预算按比例缩短（空闲 100ms / 写入 3s），假线程在空闲预算之后才进入
/// busy：若收尾没有按待写状态给足写入预算，线程会被提前丢下。
#[test]
fn shutdown_waits_for_pending_writes_before_the_worker_is_busy() {
    // 余量按倍数放开：并行跑测试时线程调度可能延迟几十到几百毫秒，
    // 不能让“延迟进入 busy”本身被误判成收尾预算不足。
    const TEST_IDLE_WAIT: Duration = Duration::from_millis(100);
    const TEST_WRITE_WAIT: Duration = Duration::from_secs(3);
    const DELAY_TO_BUSY: Duration = Duration::from_millis(250);
    let mut manager = test_manager();
    let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let busy = Arc::new(AtomicUsize::new(0));
    let worker_busy = busy.clone();
    let finished = Arc::new(AtomicBool::new(false));
    let worker_finished = finished.clone();
    let (taken_tx, taken_rx) = mpsc::channel();
    entry.tx = Some(cmd_tx);
    entry.busy = Some(busy);
    entry.join = Some(std::thread::spawn(move || {
        let queued = cmd_rx.recv().expect("应收到待写命令");
        assert!(matches!(queued.cmd, Cmd::Polling(500)));
        // 告诉主线程命令已经取到，确保 shutdown 开始前线程已在等通道关闭。
        taken_tx.send(()).expect("通知已取到命令");
        assert!(cmd_rx.recv().is_err(), "退出应关闭命令通道");
        std::thread::sleep(DELAY_TO_BUSY);
        let _busy = BusyGuard::new(&worker_busy);
        std::thread::sleep(Duration::from_millis(40));
        worker_finished.store(true, Ordering::SeqCst);
    }));
    manager.entries.push(entry);
    manager.send(&DeviceId(Arc::from("c:abc")), Cmd::Polling(500));
    taken_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker 应先取到排队命令");

    manager.shutdown_within(TEST_WRITE_WAIT, TEST_IDLE_WAIT);

    assert!(
        finished.load(Ordering::SeqCst),
        "worker 尚未进入 busy 不能把已排队写入的预算缩短为空闲档"
    );
    assert!(manager.entries.is_empty());
}

/// 写入已确认但驱动仍需延迟落盘时，UI 已清空在途状态也不能缩短收尾预算。
///
/// 假线程在空闲预算（30ms）之后、写入预算（300ms）之内才完成落盘：
/// 如果收尾只看 UI 状态而不看可写驱动，线程会被提前丢下、flush 不会发生。
#[test]
fn shutdown_waits_for_delayed_flush_after_a_confirmed_write() {
    // 与上一条用例同样的调度余量：延迟进入 busy/flush 的时长大于空闲预算，
    // 但远小于写入收尾预算，避免并行负载把正常收尾误判成超时。
    const TEST_IDLE_WAIT: Duration = Duration::from_millis(100);
    const TEST_WRITE_WAIT: Duration = Duration::from_secs(3);
    const DELAY_TO_FLUSH: Duration = Duration::from_millis(250);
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
        std::thread::sleep(DELAY_TO_FLUSH);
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

    manager.shutdown_within(TEST_WRITE_WAIT, TEST_IDLE_WAIT);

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
    tx.send(Ok(hid::Scan::complete(Vec::new())))
        .expect("send scan result");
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
            policy_writable: false,
            evidence: None,
            limits: Limits::default(),
            reason: None,
        },
        state: DeviceState::default(),
        sent: 0,
        unacked: BTreeSet::new(),
        path: None,
        physical: id.to_string(),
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
    manager.entries[0].spec = driver::profile(0x046D, 0xC53F).and_then(|profile| profile.driver);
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
        hid::Scan::complete(vec![found_device(
            "c:abc",
            "F87",
            ConnectionType::Wireless24G,
        )]),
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
    manager.reconcile(hid::Scan::complete(Vec::new()), false);
    assert!(manager.entries.is_empty());
}

/// 带存活 worker 通道的已登记可写条目：验证扫描不完整时不打断在途写入。
fn live_driver_entry(
    manager: &mut DeviceManager,
    id: &str,
    physical: &str,
) -> (mpsc::Receiver<QueuedCmd>, mpsc::Sender<DeviceMsg>) {
    let profile = crate::driver::profile(0x24AE, 0x1214).expect("VT1 接收器");
    let spec = profile.driver.expect("VT1 驱动");
    let mut entry = read_only_entry(id, "VT1 Pro", ConnectionType::Wireless24G);
    entry.info.brand = "Rapoo".into();
    entry.info.has_config = true;
    entry.info.writable = true;
    entry.info.policy_writable = true;
    entry.info.evidence = Some(driver::Verification::PersistVerified);
    entry.info.limits = spec.limits;
    entry.spec = Some(spec);
    entry.path = Some(vec![0x5c, 0x01, 0]);
    entry.physical = physical.into();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    entry.tx = Some(cmd_tx);
    entry.rx = Some(msg_rx);
    // 回收队列只看句柄是否完成；用已结束的假线程模拟旧采集线程。
    entry.join = Some(std::thread::spawn(|| {}));
    entry.state.snap = Some(Arc::new(Snapshot::default()));
    manager.entries.push(entry);
    (cmd_rx, msg_tx)
}

/// 本轮扫描里同一台设备的配置接口打开失败（found 里变成 driver=None）：
/// 必须保留旧条目与旧采集线程，不能在途写入被 abort 掉。
#[test]
fn partial_scan_keeps_live_driver_entry_and_inflight_writes() {
    let mut manager = test_manager();
    let id = DeviceId(Arc::from("c:abc"));
    let (cmd_rx, _msg_tx) = live_driver_entry(&mut manager, "c:abc", "phys-1");
    manager.send(&id, Cmd::Polling(500));
    assert!(matches!(cmd_rx.try_recv(), Ok(QueuedCmd { seq: 1, .. })));
    assert_eq!(manager.entries[0].unacked.len(), 1);

    let mut found = found_device("c:abc", "降级占位", ConnectionType::Wireless24G);
    found.physical = "phys-1".into();
    let scan = hid::Scan {
        devices: vec![found],
        unreadable: vec![hid::UnreadableInterface {
            group: "c:abc".into(),
            physical: "phys-1".into(),
        }],
    };
    manager.reconcile(scan, false);

    assert_eq!(manager.entries.len(), 1, "降级数据不能额外建出第二张卡片");
    assert!(
        manager.retired.is_empty(),
        "旧采集线程不能被送去回收并 abort"
    );
    let entry = &manager.entries[0];
    assert!(entry.tx.is_some(), "旧采集线程和命令通道必须保留");
    assert!(entry.spec.is_some());
    assert_eq!(entry.info.model, "VT1 Pro", "降级数据不能覆盖现有身份");
    assert_eq!(entry.unacked.len(), 1, "在途命令必须保持未结算");
    assert!(entry.state.writing, "写入中状态不能被清掉");

    manager.send(&id, Cmd::Refresh);
    assert!(matches!(
        cmd_rx.try_recv(),
        Ok(QueuedCmd {
            seq: 2,
            cmd: Cmd::Refresh
        })
    ));
}

/// 容器按接口分家时，配置接口失败会让旧分组整个从结果里消失；同一物理
/// 设备仍有别的接口枚举成功时也不能当成设备被拔掉。
#[test]
fn partial_scan_matches_preserved_entry_by_physical_identity() {
    let mut manager = test_manager();
    let (_cmd_rx, _msg_tx) = live_driver_entry(&mut manager, "c:config", "phys-shared");
    let mut other = found_device("c:mouse", "通用鼠标", ConnectionType::Wireless24G);
    other.physical = "phys-shared".into();
    let scan = hid::Scan {
        devices: vec![other],
        unreadable: vec![hid::UnreadableInterface {
            group: "c:config".into(),
            physical: "phys-shared".into(),
        }],
    };
    manager.reconcile(scan, false);

    assert_eq!(
        manager.entries.len(),
        1,
        "同一物理设备的残余分组不能另建卡片"
    );
    assert_eq!(manager.entries[0].info.id.0.as_ref(), "c:config");
    assert_eq!(manager.entries[0].info.model, "VT1 Pro");
    assert!(manager.entries[0].tx.is_some());
    assert!(manager.retired.is_empty());
}

/// 完整扫描里配置通道确实消失时，仍要正常降级为只读并安全回收旧线程。
#[test]
fn complete_scan_can_still_downgrade_a_driver_entry() {
    let mut manager = test_manager();
    let (cmd_rx, _msg_tx) = live_driver_entry(&mut manager, "c:abc", "phys-1");
    let mut found = found_device("c:abc", "只读键盘", ConnectionType::Wired);
    found.physical = "phys-1".into();
    manager.reconcile(hid::Scan::complete(vec![found]), false);

    assert_eq!(manager.entries.len(), 1);
    assert!(
        manager.entries[0].spec.is_none(),
        "完整扫描里配置通道消失应按只读处理"
    );
    assert_eq!(manager.entries[0].info.model, "只读键盘");
    assert_eq!(manager.retired.len(), 1, "旧驱动线程必须走安全回收");
    assert!(matches!(
        cmd_rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

/// 卡死的旧线程不能永久堵住换路径重插：超时前按 id 等它退出，超时后
/// 不同路径允许接管；同路径与未知路径仍必须等。
#[test]
fn stuck_retired_worker_stops_blocking_a_different_path_after_timeout() {
    let id = DeviceId(Arc::from("c:abc"));
    let old: Vec<u16> = vec![0x5c, b'o' as u16, 0];
    let new: Vec<u16> = vec![0x5c, b'n' as u16, 0];
    let now = Instant::now();

    let fresh = vec![(id.clone(), Some(old.clone()), now)];
    assert!(
        retired_blocks(&fresh, &id, Some(&new), now),
        "等待期限内换路径也要等旧线程退出"
    );

    let stuck = vec![(id.clone(), Some(old.clone()), now)];
    let later = now + RETIRED_WAIT_LIMIT;
    assert!(
        !retired_blocks(&stuck, &id, Some(&new), later),
        "超时后不同路径应允许新 worker 接管"
    );
    assert!(
        retired_blocks(&stuck, &id, Some(&old), later),
        "同一 HID 路径永远要等旧线程退出"
    );

    let unknown = vec![(id.clone(), None, now)];
    assert!(
        retired_blocks(&unknown, &id, Some(&new), later),
        "旧线程路径未知时不能冒险并行打开"
    );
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
    manager.reconcile(hid::Scan::complete(vec![dev]), true);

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
    manager.reconcile(hid::Scan::complete(vec![dev]), true);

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
        hid::Scan::complete(vec![found_device(
            "c:abc",
            "接收器",
            ConnectionType::Wireless24G,
        )]),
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

/// 通道已断或线程不在时命令根本没送到设备：不能先改乐观快照显示新值，
/// 也不能静默丢弃；刷新失败不冒充用户操作错误。
#[test]
fn failed_send_keeps_the_snapshot_and_reports_the_error() {
    for with_dead_sender in [false, true] {
        let mut manager = test_manager();
        let mut entry = read_only_entry("c:abc", "G304", ConnectionType::Wireless24G);
        entry.info.has_config = true;
        entry.info.writable = true;
        entry.state.snap = Some(Arc::new(Snapshot {
            dpi: vec![400, 800, 1600],
            stage_count: 3,
            stage_active: 0,
            dpi_current: Some(400),
            ..Snapshot::default()
        }));
        if with_dead_sender {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            drop(cmd_rx);
            entry.tx = Some(cmd_tx);
        }
        manager.entries.push(entry);
        let id = DeviceId(Arc::from("c:abc"));

        manager.send(&id, Cmd::Dpi(0, 1800));
        {
            let entry = &manager.entries[0];
            assert_eq!(entry.sent, 0, "没有送出的命令不能占用序号");
            assert!(entry.unacked.is_empty());
            assert!(!entry.state.writing);
            assert_eq!(
                entry.state.snap.as_ref().unwrap().current_dpi(),
                Some(400),
                "通道不可用时不能先改乐观快照，dead_sender={with_dead_sender}"
            );
            assert!(
                entry.state.last_error.is_some(),
                "未发送的修改必须明确报错，dead_sender={with_dead_sender}"
            );
        }

        // 刷新失败不是用户操作失败：不覆盖已有错误，也不占序号。
        let before = manager.entries[0].state.last_error.clone();
        manager.send(&id, Cmd::Refresh);
        assert_eq!(manager.entries[0].state.last_error, before);
        assert_eq!(manager.entries[0].sent, 0);
    }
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
        if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(500)) {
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
        if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100)) {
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
        if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100)) {
            unconfirmed = results
                .iter()
                .any(|(seq, outcome)| *seq == 1 && matches!(outcome, CmdOutcome::Unconfirmed(_)));
        }
    }
    assert!(unconfirmed, "首条写入应结算为未确认");

    // 未确认之后必须先有一次回读/确认，才允许下一条写入。
    let mut reread = false;
    while Instant::now() < deadline && !reread {
        if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100)) {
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
        if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100)) {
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
        if let Ok(DeviceMsg::Snapshot { .. }) = msg_rx.recv_timeout(Duration::from_millis(100)) {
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
        if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100)) {
            unconfirmed = results
                .iter()
                .any(|(seq, outcome)| *seq == 1 && matches!(outcome, CmdOutcome::Unconfirmed(_)));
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
        if let Ok(DeviceMsg::Results(results)) = msg_rx.recv_timeout(Duration::from_millis(100)) {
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
///
/// 采集线程走虚拟时钟：测试把时间推过 `WRITE_STALL`，线程在很短的
/// 真实等待后醒来重新判断期限，不必真的等 6 秒。
#[test]
fn stalled_writes_are_settled_instead_of_hanging() {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    let clock = Arc::new(VirtualClock::new());
    let worker_clock: Arc<dyn Clock> = clock.clone();
    let handle = std::thread::spawn(move || {
        run_worker_with_clock(
            || Ok(Box::new(DeafProbe) as Box<dyn Driver>),
            cmd_rx,
            msg_tx,
            egui::Context::default(),
            Arc::new(AtomicU8::new(ReadMode::Full as u8)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
            worker_clock,
            Some(Duration::from_millis(2)),
        );
    });
    cmd_tx
        .send(QueuedCmd {
            seq: 1,
            cmd: Cmd::Polling(500),
        })
        .unwrap();
    // 不要用固定睡眠等线程取命令：并行测试时线程可能晚启动，若虚拟时钟
    // 在 `pending_since` 记录之前就跳走，期限会从更大的“现在”起算而永不到期。
    // 循环持续推进虚拟时钟，无论线程何时收下命令，最终都会越过写入期限。
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut settled: Option<CmdOutcome> = None;
    let mut virtual_ms = 0u64;
    while Instant::now() < deadline && settled.is_none() {
        virtual_ms += 500;
        clock.set_elapsed(Duration::from_millis(virtual_ms));
        match msg_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(DeviceMsg::Results(results)) => {
                settled = results
                    .into_iter()
                    .find(|(seq, _)| *seq == 1)
                    .map(|(_, outcome)| outcome);
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        matches!(&settled, Some(CmdOutcome::Unavailable(reason)) if reason.contains("未写入")),
        "读不回配置时写入必须超时结算并标明未写入，实际 {settled:?}"
    );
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
            clock: Arc::new(SystemClock),
            wait_cap: None,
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
