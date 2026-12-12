//! HID++ 运行态设置，不使用任何板载扇区布局。
//!
//! 通信规则参考 libratbag f77322f9c8fa3d6ef27685628a5bed8080954ac9 的
//! src/hidpp20.c（MIT，2015 Benjamin Tissoires / Red Hat, Inc.；许可见
//! docs/third-party-notices.md）。仅复用父模块的
//! 传输、请求匹配与身份复核，退出和周期读取均不补写设备。

use super::{Access, Caps, Cmd, ConfirmResult, Driver, Hidpp, Limits, ReadFailure, Snapshot};
use super::{WriteError, WriteOutcome, TIMEOUT_MS};

const F_REPORT_RATE: u16 = 0x8060;

/// 运行态型号约束；不含板载地址或持久化参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeLayout {
    pub name: &'static str,
    pub name_contains: &'static str,
}

impl RuntimeLayout {
    /// 使用设备自报名称复核注册项，避免仅凭通道身份开放写入。
    pub fn supports_name(&self, name: &str) -> bool {
        !self.name_contains.trim().is_empty()
            && name
                .to_ascii_lowercase()
                .contains(&self.name_contains.to_ascii_lowercase())
    }
}

/// 设备声明的 DPI 取值，步进范围和离散列表分别校验。
struct DpiRange {
    min: u16,
    max: u16,
    step: u16,
    values: Vec<u16>,
}

impl DpiRange {
    /// 解析 sensor 0 的长应答；不完整列表不能作为写入范围。
    fn parse(reply: &[u8]) -> Result<Self, ReadFailure> {
        if reply.len() < 20 || reply[4] != 0 {
            return Err(ReadFailure::Failed(
                "DPI 范围应答不完整或传感器不匹配".into(),
            ));
        }
        let mut values = Vec::new();
        let mut step = 0;
        for bytes in reply[5..20].as_chunks::<2>().0 {
            let value = u16::from_be_bytes([bytes[0], bytes[1]]);
            if value == 0 {
                break;
            }
            if value > 0xE000 {
                if step != 0 {
                    return Err(ReadFailure::Failed("DPI 范围包含重复步进".into()));
                }
                step = value - 0xE000;
            } else {
                values.push(value);
            }
        }
        values.sort_unstable();
        values.dedup();
        let (Some(&min), Some(&max)) = (values.first(), values.last()) else {
            return Err(ReadFailure::Failed("设备没有返回有效 DPI 范围".into()));
        };
        if step != 0 && !(max - min).is_multiple_of(step) {
            return Err(ReadFailure::Failed("DPI 范围与步进不一致".into()));
        }
        Ok(Self {
            min,
            max,
            step,
            values,
        })
    }

    /// 只接受设备声明的值，避免静默夹取或舍入用户的输入。
    fn contains(&self, value: u16) -> bool {
        if self.step == 0 {
            self.values.contains(&value)
        } else {
            value >= self.min && value <= self.max && (value - self.min).is_multiple_of(self.step)
        }
    }
}

/// GPW 等明确登记型号的运行态适配器。
pub struct HidppRuntime {
    inner: Hidpp,
    declared: Caps,
    dpi_range: Option<DpiRange>,
    report_feature: Option<u8>,
    polling_rates: Vec<u16>,
}

impl HidppRuntime {
    /// 打开可写运行态会话；是否开放每个字段仍由特性发现决定。
    pub fn open(
        path: &[u16],
        layout: &'static RuntimeLayout,
        limits: Limits,
        caps: Caps,
    ) -> Result<Self, String> {
        Self::with_policy(path, layout, limits, caps, true)
    }

    /// 按注册项权限打开会话，未验证的通用回退不会进入此入口。
    pub fn with_policy(
        path: &[u16],
        layout: &'static RuntimeLayout,
        limits: Limits,
        caps: Caps,
        writable: bool,
    ) -> Result<Self, String> {
        let inner = Hidpp::with_policy(path, None, limits, caps, writable)?;
        Self::from_inner(inner, layout, caps).map_err(String::from)
    }

    /// 严格只读诊断，保留相同的能力发现和名称校验。
    pub fn open_read_only(
        path: &[u16],
        layout: &'static RuntimeLayout,
        limits: Limits,
        caps: Caps,
    ) -> Result<Self, ReadFailure> {
        let inner = Hidpp::open_read_only(path, None, limits, caps)?;
        Self::from_inner(inner, layout, caps)
    }

    /// 发现运行态能力后再复核身份，避免把另一台设备的范围带进当前会话。
    fn from_inner(
        mut inner: Hidpp,
        layout: &'static RuntimeLayout,
        declared: Caps,
    ) -> Result<Self, ReadFailure> {
        if !layout.supports_name(&inner.name) {
            return Err(ReadFailure::Failed(format!(
                "设备名称与 {} 运行态适配不匹配：{}",
                layout.name, inner.name
            )));
        }
        let dpi_range = match inner.f_dpi {
            Some(feature) => {
                let count = Self::read_request(&mut inner, feature, 0, &[], 5, "传感器数量")?;
                if count[4] == 0 {
                    None
                } else {
                    let list = Self::read_request(&mut inner, feature, 1, &[0], 20, "DPI 范围")?;
                    Some(DpiRange::parse(&list)?)
                }
            }
            None => None,
        };
        let report_feature = inner.feature(F_REPORT_RATE)?;
        let polling_rates = match report_feature {
            Some(feature) => {
                let list = Self::read_request(&mut inner, feature, 0, &[], 5, "回报率列表")?;
                [(0x80, 125), (0x08, 250), (0x02, 500), (0x01, 1000)]
                    .into_iter()
                    .filter_map(|(flag, hz)| (list[4] & flag != 0).then_some(hz))
                    .collect()
            }
            None => Vec::new(),
        };
        inner.check_identity(true);
        if inner.identity_mismatch {
            return Err(ReadFailure::Failed("能力发现期间设备身份发生变化".into()));
        }
        if !inner.identity_ok {
            return Err(ReadFailure::NoResponse("能力发现后无法确认设备身份".into()));
        }
        Ok(Self {
            inner,
            declared,
            dpi_range,
            report_feature,
            polling_rates,
        })
    }

    /// 对读取声明最小长度，超时和截断都不能伪装成有效数据。
    fn read_request(
        inner: &mut Hidpp,
        feature: u8,
        function: u8,
        params: &[u8],
        need: usize,
        description: &str,
    ) -> Result<Vec<u8>, ReadFailure> {
        inner
            .call_within_need(feature, function, params, need, TIMEOUT_MS)?
            .ok_or_else(|| ReadFailure::NoResponse(format!("读取{description}超时")))
    }

    /// 取注册能力和设备特性的交集，不开放档位或传感器寄存器设置。
    fn current_caps(&self) -> Caps {
        let pick = |access: Access, present: bool| {
            if present {
                access
            } else {
                Access::NONE
            }
        };
        let mut caps = Caps {
            dpi: pick(self.declared.dpi, self.dpi_range.is_some()),
            polling: pick(self.declared.polling, self.report_feature.is_some()),
            battery: pick(self.declared.battery, self.inner.f_battery.is_some()),
            ..Caps::default()
        };
        if self.polling_rates.is_empty() {
            caps.polling.write = false;
        }
        caps.battery.write = false;
        if !self.inner.writable || self.inner.read_only {
            caps = caps.read_only();
        }
        caps
    }

    /// 只读当前运行态值，不调用父驱动的补写和板载读取。
    pub fn read_only_snapshot(&mut self) -> Result<Snapshot, ReadFailure> {
        self.inner.check_identity(false);
        if self.inner.identity_mismatch {
            return Err(ReadFailure::Failed("设备身份已变化，请重新连接".into()));
        }
        let live = if self.dpi_range.is_some() {
            let feature = self
                .inner
                .f_dpi
                .ok_or_else(|| ReadFailure::Failed("DPI 功能已失效".into()))?;
            let reply = Self::read_request(&mut self.inner, feature, 2, &[0], 7, "当前 DPI")?;
            if reply[4] != 0 {
                return Err(ReadFailure::Failed("当前 DPI 传感器不匹配".into()));
            }
            let value = u16::from_be_bytes([reply[5], reply[6]]);
            if value == 0 {
                return Err(ReadFailure::Failed("设备没有返回有效的当前 DPI".into()));
            }
            Some(value)
        } else {
            None
        };
        let polling_hz = match self.report_feature {
            Some(feature) => {
                let reply = Self::read_request(&mut self.inner, feature, 1, &[], 5, "当前回报率")?;
                match reply[4] {
                    1 => 1000,
                    2 => 500,
                    4 => 250,
                    8 => 125,
                    interval => {
                        return Err(ReadFailure::Failed(format!("未知回报率间隔：{interval}")))
                    }
                }
            }
            None => 0,
        };
        let (dpi_min, dpi_max, dpi_step, dpi_values) = self
            .dpi_range
            .as_ref()
            .map_or((0, 0, 0, Vec::new()), |range| {
                (range.min, range.max, range.step, range.values.clone())
            });
        Ok(Snapshot {
            model: self.inner.name.clone(),
            unit_id: self.inner.unit_id.clone(),
            caps: self.current_caps(),
            dpi_current: live,
            dpi: live.into_iter().collect(),
            stage_count: u8::from(live.is_some()),
            dpi_min,
            dpi_max,
            dpi_step,
            dpi_values,
            polling_hz,
            polling_rates: self.polling_rates.clone(),
            ..Snapshot::default()
        })
    }

    /// 诊断可查询的电量特性；不代表本次读取一定成功。
    pub fn has_battery_feature(&self) -> bool {
        self.inner.has_battery_feature()
    }

    /// 使用父模块的纯读取入口，不触发待保存状态。
    pub fn read_only_battery(&mut self) -> Result<Option<u8>, String> {
        self.inner.read_only_battery()
    }

    /// 在第一条写入前校验整批输入与身份；拒绝时设备未发生修改。
    fn validate_batch(&mut self, cmds: &[Cmd]) -> Result<(), WriteError> {
        if self.inner.read_only || !self.inner.writable {
            return Err(WriteError::Rejected("当前运行态会话只允许读取".into()));
        }
        self.inner.check_identity(true);
        if self.inner.identity_mismatch || !self.inner.identity_ok {
            return Err(WriteError::Rejected(
                "无法确认仍是同一台设备，已停止写入".into(),
            ));
        }
        let caps = self.current_caps();
        for cmd in cmds {
            if !caps.supports(*cmd) {
                return Err(WriteError::Rejected("设备未声明支持此运行态设置".into()));
            }
            match *cmd {
                Cmd::Refresh => {}
                Cmd::Dpi(0, value)
                    if self
                        .dpi_range
                        .as_ref()
                        .is_some_and(|range| range.contains(value)) => {}
                Cmd::Polling(hz) if self.polling_rates.contains(&hz) => {}
                _ => {
                    return Err(WriteError::Rejected(
                        "取值不在设备声明的范围、步进或列表内".into(),
                    ))
                }
            }
        }
        Ok(())
    }
}

impl Driver for HidppRuntime {
    /// 周期读取只刷新运行态，不保存任何板载数据。
    fn snapshot(&mut self) -> Result<Snapshot, String> {
        self.read_only_snapshot().map_err(String::from)
    }

    /// 电量轮询不调用父驱动的补写入口。
    fn battery(&mut self) -> Result<Option<u8>, String> {
        self.read_only_battery()
    }

    /// 单项写入复用合批预校验和只读确认。
    fn apply(&mut self, cmd: Cmd, snap: &mut Snapshot) -> Result<WriteOutcome, WriteError> {
        self.apply_batch(&[cmd], snap)
    }

    /// 仅发送用户指定的运行态修改，最后回读一次；失败后不重写或补偿。
    fn apply_batch(
        &mut self,
        cmds: &[Cmd],
        snap: &mut Snapshot,
    ) -> Result<WriteOutcome, WriteError> {
        if cmds.iter().all(|cmd| matches!(cmd, Cmd::Refresh)) {
            return Ok(WriteOutcome::Unchanged);
        }
        self.validate_batch(cmds)?;
        let mut current = self
            .read_only_snapshot()
            .map_err(|e| WriteError::Rejected(e.message().into()))?;
        let mut wanted_dpi = None;
        let mut wanted_polling = None;
        let mut changed = false;
        for cmd in cmds {
            match *cmd {
                Cmd::Dpi(0, value) => {
                    wanted_dpi = Some(value);
                    if current.dpi_current == Some(value) {
                        continue;
                    }
                    let bytes = value.to_be_bytes();
                    let feature = self
                        .inner
                        .f_dpi
                        .ok_or_else(|| WriteError::Rejected("DPI 功能已失效".into()))?;
                    let reply = Self::read_request(
                        &mut self.inner,
                        feature,
                        3,
                        &[0, bytes[0], bytes[1]],
                        7,
                        "DPI 写入应答",
                    )
                    .map_err(|e| WriteError::Unconfirmed(e.message().into()))?;
                    let echoed = u16::from_be_bytes([reply[5], reply[6]]);
                    // 协议版本 0 不回显参数；非零回显必须与目标一致。
                    if echoed != 0 && (reply[4] != 0 || echoed != value) {
                        return Err(WriteError::Unconfirmed("DPI 写入回显与目标不一致".into()));
                    }
                    current.dpi_current = Some(value);
                    changed = true;
                }
                Cmd::Polling(hz) => {
                    wanted_polling = Some(hz);
                    if current.polling_hz == hz {
                        continue;
                    }
                    let interval = super::interval_ms_from_hz(hz)
                        .ok_or_else(|| WriteError::Rejected("回报率不能编码成毫秒间隔".into()))?;
                    let feature = self
                        .report_feature
                        .ok_or_else(|| WriteError::Rejected("回报率功能已失效".into()))?;
                    Self::read_request(
                        &mut self.inner,
                        feature,
                        2,
                        &[interval],
                        5,
                        "回报率写入应答",
                    )
                    .map_err(|e| WriteError::Unconfirmed(e.message().into()))?;
                    current.polling_hz = hz;
                    changed = true;
                }
                Cmd::Refresh => {}
                _ => unreachable!("已在整批预校验中拒绝"),
            }
        }
        if !changed {
            *snap = current;
            return Ok(WriteOutcome::Unchanged);
        }
        let actual = self
            .read_only_snapshot()
            .map_err(|e| WriteError::Unconfirmed(e.message().into()))?;
        let matches = wanted_dpi.is_none_or(|value| actual.dpi_current == Some(value))
            && wanted_polling.is_none_or(|hz| actual.polling_hz == hz);
        *snap = actual;
        if !matches {
            return Err(WriteError::Unconfirmed(
                "运行态回读值与本次目标不一致".into(),
            ));
        }
        Ok(WriteOutcome::Confirmed)
    }

    /// 无持久化提交目标，只刷新实际值，不能声称确认了板载保存。
    fn confirm(&mut self, snap: &mut Snapshot) -> Result<ConfirmResult, String> {
        *snap = self.read_only_snapshot().map_err(String::from)?;
        Ok(ConfirmResult::ReadOnly)
    }

    /// 运行态驱动退出时没有待保存数据，保持零通信。
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// 只检查现有传输句柄，不发送设备查询。
    fn link_alive(&self) -> bool {
        self.inner.io.alive()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::driver::clock::VirtualClock;
    use crate::driver::transport::{HidTransport, SendError};

    const DPI_FEATURE: u8 = 4;
    const RATE_FEATURE: u8 = 5;
    static LAYOUT: RuntimeLayout = RuntimeLayout {
        name: "gpw-runtime",
        name_contains: "pro wireless",
    };

    struct ProbeState {
        requests: Vec<Vec<u8>>,
        dpi: u16,
        polling_ms: u8,
        unit_id: [u8; 4],
        dpi_present: bool,
        rate_present: bool,
        rate_mask: u8,
        dpi_list: Vec<u16>,
        short_at: Option<(u8, u8)>,
        drop_at: Option<(u8, u8)>,
        ignore_dpi_write: bool,
        identity_reads: usize,
        drop_identity_read: Option<usize>,
    }

    impl Default for ProbeState {
        /// 构造协议模型，所有应答均为 synthetic，不作为真机证据。
        fn default() -> Self {
            Self {
                requests: Vec::new(),
                dpi: 800,
                polling_ms: 1,
                unit_id: [0x34, 0x12, 0xA7, 0x0C],
                dpi_present: true,
                rate_present: true,
                rate_mask: 0x8B,
                dpi_list: vec![100, 0xE032, 25600, 0],
                short_at: None,
                drop_at: None,
                ignore_dpi_write: false,
                identity_reads: 0,
                drop_identity_read: None,
            }
        }
    }

    struct Probe {
        state: Arc<Mutex<ProbeState>>,
        replies: VecDeque<Vec<u8>>,
    }

    impl HidTransport for Probe {
        /// 模拟协议应答并记录真实请求，写参数错误会直接失败。
        fn send(&mut self, request: &[u8]) -> Result<(), SendError> {
            let mut state = self.state.lock().unwrap();
            state.requests.push(request.to_vec());
            let feature = request[2];
            let function = request[3] >> 4;
            let mut reply = vec![0; 20];
            reply[..4].copy_from_slice(&request[..4]);
            match (feature, function) {
                (0, 0) => {
                    reply[4] = match u16::from_be_bytes([request[4], request[5]]) {
                        0 => 2,
                        0x0005 => 1,
                        0x0003 => 2,
                        0x1000 => 3,
                        0x2201 => {
                            if state.dpi_present {
                                DPI_FEATURE
                            } else {
                                0
                            }
                        }
                        0x8060 => {
                            if state.rate_present {
                                RATE_FEATURE
                            } else {
                                0
                            }
                        }
                        0x8100 => 6,
                        _ => 0,
                    };
                }
                (1, 0) => reply[4] = b"PRO Wireless Gaming Mouse".len() as u8,
                (1, 1) => {
                    let name = b"PRO Wireless Gaming Mouse";
                    let start = request[4] as usize;
                    for (target, source) in reply[4..7].iter_mut().zip(name.iter().skip(start)) {
                        *target = *source;
                    }
                }
                (2, 0) => {
                    state.identity_reads += 1;
                    if state.drop_identity_read == Some(state.identity_reads) {
                        return Ok(());
                    }
                    reply[4] = 1;
                    reply[5..9].copy_from_slice(&state.unit_id);
                }
                (3, 0) => reply[4] = 42,
                (DPI_FEATURE, 0) => reply[4] = 1,
                (DPI_FEATURE, 1) => {
                    for (target, value) in reply[5..19]
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(&state.dpi_list)
                    {
                        target.copy_from_slice(&value.to_be_bytes());
                    }
                }
                (DPI_FEATURE, 2) => reply[5..7].copy_from_slice(&state.dpi.to_be_bytes()),
                (DPI_FEATURE, 3) => {
                    assert_eq!(request[4], 0, "首批只支持 sensor 0");
                    assert!(
                        request[7..].iter().all(|byte| *byte == 0),
                        "DPI 请求必须只有上游三字节参数"
                    );
                    let target = u16::from_be_bytes([request[5], request[6]]);
                    if !state.ignore_dpi_write {
                        state.dpi = target;
                    }
                    reply[5..7].copy_from_slice(&target.to_be_bytes());
                }
                (RATE_FEATURE, 0) => reply[4] = state.rate_mask,
                (RATE_FEATURE, 1) => reply[4] = state.polling_ms,
                (RATE_FEATURE, 2) => {
                    assert!(
                        request[5..].iter().all(|byte| *byte == 0),
                        "回报率只发送间隔字节"
                    );
                    state.polling_ms = request[4];
                }
                _ => panic!("运行态驱动发出了未允许的请求：{request:02X?}"),
            }
            if state.drop_at == Some((feature, function)) {
                return Ok(());
            }
            if state.short_at == Some((feature, function)) {
                reply.truncate(4);
            }
            self.replies.push_back(reply);
            Ok(())
        }

        /// 无应答立即返回，故障测试不消耗真实超时预算。
        fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
            Ok(self.replies.pop_front())
        }

        /// 句柄保持存活，以区分协议故障和物理拔出。
        fn alive(&self) -> bool {
            true
        }
    }

    /// 生产初始化流程使用同一个假传输，覆盖名称和实例身份复核。
    fn open_probe(
        state: ProbeState,
        read_only: bool,
    ) -> (Result<HidppRuntime, ReadFailure>, Arc<Mutex<ProbeState>>) {
        let shared = Arc::new(Mutex::new(state));
        let transport = Probe {
            state: shared.clone(),
            replies: VecDeque::new(),
        };
        let caps = Caps {
            dpi: Access::READ_WRITE,
            polling: Access::READ_WRITE,
            battery: Access::READ_ONLY,
            ..Caps::default()
        };
        let inner = Hidpp::with_transport(
            Box::new(transport),
            Arc::new(VirtualClock::new()),
            None,
            Limits::default(),
            caps,
            read_only,
            !read_only,
        )
        .unwrap();
        (HidppRuntime::from_inner(inner, &LAYOUT, caps), shared)
    }

    /// 打开预期成功的假设备，失败由具体用例的断言报告。
    fn device(state: ProbeState, read_only: bool) -> (HidppRuntime, Arc<Mutex<ProbeState>>) {
        let (driver, shared) = open_probe(state, read_only);
        (driver.unwrap(), shared)
    }

    /// 特性索引由本模型声明，不能用全局 func>=6 判定运行态写入。
    fn write_count(state: &ProbeState) -> usize {
        state
            .requests
            .iter()
            .filter(|frame| {
                matches!(
                    (frame[2], frame[3] >> 4),
                    (DPI_FEATURE, 3) | (RATE_FEATURE, 2)
                )
            })
            .count()
    }

    #[test]
    /// 范围、步进和支持回报率来自设备应答，默认状态没有虚构档位。
    fn discovers_runtime_limits_and_reads_current_values() {
        let (mut driver, _) = device(ProbeState::default(), false);
        let snap = driver.snapshot().unwrap();
        assert_eq!(
            (snap.dpi_min, snap.dpi_max, snap.dpi_step),
            (100, 25600, 50)
        );
        assert_eq!(snap.dpi_current, Some(800));
        assert_eq!(snap.polling_rates, [125, 250, 500, 1000]);
        assert!(snap.caps.dpi.write && snap.caps.polling.write);
        assert!(!snap.caps.dpi_stages.read && !snap.caps.dpi_stages.write);
    }

    #[test]
    /// DPI 与回报率请求逐字节比对，并用最后一次只读回读确认。
    fn writes_only_runtime_parameters_and_reads_them_back() {
        let (mut driver, state) = device(ProbeState::default(), false);
        let mut snap = driver.snapshot().unwrap();
        assert_eq!(
            driver
                .apply_batch(&[Cmd::Dpi(0, 1600), Cmd::Polling(500)], &mut snap)
                .unwrap(),
            WriteOutcome::Confirmed
        );
        assert_eq!(snap.dpi_current, Some(1600));
        assert_eq!(snap.polling_hz, 500);
        let state = state.lock().unwrap();
        assert_eq!(write_count(&state), 2);
        let dpi = state
            .requests
            .iter()
            .find(|frame| frame[2] == DPI_FEATURE && frame[3] >> 4 == 3)
            .unwrap();
        assert_eq!(&dpi[4..7], &[0, 0x06, 0x40]);
        assert!(dpi[7..].iter().all(|byte| *byte == 0));
        assert!(
            !state.requests.iter().any(|frame| frame[2] == 6),
            "不访问任何板载扇区功能"
        );
    }

    #[test]
    /// 整批先校验，第二条错误也不能让第一条提前生效。
    fn rejects_bad_step_and_unsupported_rate_before_any_write() {
        let (mut driver, state) = device(ProbeState::default(), false);
        let mut snap = driver.snapshot().unwrap();
        assert!(matches!(
            driver.apply_batch(&[Cmd::Dpi(0, 1600), Cmd::Polling(2000)], &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            driver.apply(Cmd::Dpi(0, 1625), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert!(matches!(
            driver.apply(Cmd::Dpi(1, 1600), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(write_count(&state.lock().unwrap()), 0);
    }

    #[test]
    /// 无步进标记的离散列表不允许编辑中间值。
    fn discrete_dpi_values_are_not_treated_as_a_continuous_range() {
        let state = ProbeState {
            dpi_list: vec![400, 800, 1600, 0],
            ..ProbeState::default()
        };
        let (mut driver, state) = device(state, false);
        let mut snap = driver.snapshot().unwrap();
        assert_eq!(snap.dpi_values, [400, 800, 1600]);
        assert_eq!(snap.dpi_step, 0);
        assert!(matches!(
            driver.apply(Cmd::Dpi(0, 1000), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(write_count(&state.lock().unwrap()), 0);
        driver.apply(Cmd::Dpi(0, 1600), &mut snap).unwrap();
    }

    #[test]
    /// 特性缺失和空支持列表都不能开放对应写入。
    fn missing_features_and_empty_lists_disable_writes() {
        let state = ProbeState {
            dpi_present: false,
            rate_mask: 0,
            ..ProbeState::default()
        };
        let (mut driver, state) = device(state, false);
        let mut snap = driver.snapshot().unwrap();
        assert!(!snap.caps.dpi.read && !snap.caps.polling.write);
        assert!(matches!(
            driver.apply(Cmd::Polling(500), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(write_count(&state.lock().unwrap()), 0);
        let (mut driver, _) = device(
            ProbeState {
                rate_present: false,
                ..ProbeState::default()
            },
            false,
        );
        assert!(!driver.snapshot().unwrap().caps.polling.read);
    }

    #[test]
    /// 只读诊断的读取、确认、退出都不能发送运行态写请求。
    fn read_only_sessions_and_flush_never_write() {
        let (mut driver, state) = device(ProbeState::default(), true);
        let mut snap = driver.read_only_snapshot().unwrap();
        assert!(!snap.caps.dpi.write && !snap.caps.polling.write);
        assert!(matches!(
            driver.apply(Cmd::Dpi(0, 1600), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(driver.read_only_battery().unwrap(), Some(42));
        assert_eq!(driver.confirm(&mut snap).unwrap(), ConfirmResult::ReadOnly);
        let requests = state.lock().unwrap().requests.len();
        driver.flush().unwrap();
        assert_eq!(state.lock().unwrap().requests.len(), requests);
        assert_eq!(write_count(&state.lock().unwrap()), 0);
    }

    #[test]
    /// 短帧和无应答不算成功，不触发补写或下一次自动重试。
    fn short_or_missing_write_replies_stay_unconfirmed() {
        for fault in [false, true] {
            let (mut driver, state) = device(ProbeState::default(), false);
            let mut snap = driver.snapshot().unwrap();
            if fault {
                state.lock().unwrap().short_at = Some((DPI_FEATURE, 3));
            } else {
                state.lock().unwrap().drop_at = Some((DPI_FEATURE, 3));
            }
            assert!(matches!(
                driver.apply(Cmd::Dpi(0, 1600), &mut snap),
                Err(WriteError::Unconfirmed(_))
            ));
            driver.flush().unwrap();
            driver.snapshot().unwrap();
            assert_eq!(write_count(&state.lock().unwrap()), 1);
        }
    }

    #[test]
    /// 应答不等于真正生效，回读不一致必须报告未确认。
    fn a_write_ack_without_matching_readback_is_not_success() {
        let (mut driver, state) = device(ProbeState::default(), false);
        let mut snap = driver.snapshot().unwrap();
        state.lock().unwrap().ignore_dpi_write = true;
        assert!(matches!(
            driver.apply(Cmd::Dpi(0, 1600), &mut snap),
            Err(WriteError::Unconfirmed(_))
        ));
        assert_eq!(snap.dpi_current, Some(800));
        assert_eq!(write_count(&state.lock().unwrap()), 1);
    }

    #[test]
    /// 设备身份变化后，不使用旧功能索引继续写入。
    fn changed_identity_blocks_writes_before_the_set_request() {
        let (mut driver, state) = device(ProbeState::default(), false);
        let mut snap = driver.snapshot().unwrap();
        state.lock().unwrap().unit_id = [0x56, 0x78, 0xAB, 0xCD];
        assert!(matches!(
            driver.apply(Cmd::Dpi(0, 1600), &mut snap),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(write_count(&state.lock().unwrap()), 0);
    }

    #[test]
    /// 模型名称不符时不能把同协议设备误识别成 GPW。
    fn mismatched_model_name_is_rejected() {
        assert!(LAYOUT.supports_name("PRO Wireless Gaming Mouse"));
        assert!(!LAYOUT.supports_name("G304 Gaming Mouse"));
        assert!(!RuntimeLayout {
            name: "invalid",
            name_contains: ""
        }
        .supports_name("anything"));
    }

    #[test]
    /// 能力发现后的身份复核超时不能留下一个来源不明的可写会话。
    fn identity_timeout_after_discovery_rejects_the_session() {
        let (driver, state) = open_probe(
            ProbeState {
                drop_identity_read: Some(3),
                ..ProbeState::default()
            },
            false,
        );
        assert!(matches!(driver, Err(ReadFailure::NoResponse(_))));
        assert_eq!(write_count(&state.lock().unwrap()), 0);
    }

    #[test]
    /// 截断、空范围与传感器不匹配都不能变成可写范围。
    fn malformed_dpi_lists_are_rejected() {
        assert!(DpiRange::parse(&[0; 19]).is_err());
        assert!(DpiRange::parse(&[0; 20]).is_err());
        let mut reply = [0; 20];
        reply[5..11].copy_from_slice(&[0, 100, 0xE0, 50, 0, 101]);
        assert!(
            DpiRange::parse(&reply).is_err(),
            "步进无法覆盖端点时拒绝范围"
        );
        reply[4] = 1;
        assert!(DpiRange::parse(&reply).is_err(), "传感器必须与请求一致");
    }

    #[test]
    /// 静态 synthetic 报文逐字节回放，并按具体特性证明只读会话没有写入。
    fn replays_a_complete_read_only_runtime_session() {
        let (transport, log) = crate::driver::replay::ReplayTransport::from_fixture(
            "hidpp/gpw/wired/read_runtime.json",
        );
        let expected = transport.expected_requests();
        let clock = transport.clock();
        let caps = Caps {
            dpi: Access::READ_WRITE,
            polling: Access::READ_WRITE,
            battery: Access::READ_ONLY,
            ..Caps::default()
        };
        let inner = Hidpp::with_transport(
            Box::new(transport),
            clock,
            None,
            Limits::default(),
            caps,
            true,
            false,
        )
        .unwrap();
        let mut driver = HidppRuntime::from_inner(inner, &LAYOUT, caps).unwrap();
        let snapshot = driver.read_only_snapshot().unwrap();
        assert_eq!(snapshot.dpi_current, Some(800));
        assert_eq!(snapshot.polling_hz, 1000);
        assert_eq!(driver.read_only_battery().unwrap(), Some(42));
        driver.flush().unwrap();
        let sent = log.sent();
        assert_eq!(sent.len(), expected, "必须恰好消费整段 fixture");
        assert!(
            sent.iter().all(|frame| {
                !matches!(
                    (frame[2], frame[3] >> 4),
                    (DPI_FEATURE, 3) | (RATE_FEATURE, 2)
                ) && frame[2] != 6
            }),
            "只读回放不得写入运行态或访问板载扇区"
        );
    }
}
