//! 报文回放：把 `tests/fixtures` 里录制的请求/应答交给驱动。
//!
//! 与测试里的 `FakeIo` 分工不同：
//! * `FakeIo` 理解协议语义，用来构造状态机场景（吞写入、丢提交等）；
//! * `ReplayTransport` 只按请求字节严格匹配，用来钉死线上报文、异常帧
//!   顺序和只读边界。任何不在 fixture 里的请求（包括写入/提交）都会让
//!   会话立刻失败。
//!
//! 时序字段按虚拟时钟回放：`recv` 的等待预算推进时间，应答在
//! `delay_ms` 到点后才交付。没被消费的应答留在排期表里，可以跨请求
//! 作为迟到帧出现，而不是在下一帧请求时被悄悄丢掉——这正是真机上
//! “迟到的上一条应答被下一个请求误收”的现场，单测必须能复现。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use super::clock::{Clock, VirtualClock};
use super::transport::{HidTransport, SendError};

#[derive(Deserialize)]
struct Fixture {
    schema: u32,
    device: DeviceMeta,
    source: SourceMeta,
    session: String,
    exchanges: Vec<Exchange>,
}

#[derive(Deserialize)]
struct DeviceMeta {
    brand: String,
    model: String,
    vid: String,
    pid: String,
    connection: String,
    #[serde(default)]
    firmware: Option<String>,
}

#[derive(Deserialize)]
struct SourceMeta {
    /// `capture`（本项目真机抓包）、`derived`（真机数据按格式重构）、
    /// `synthetic`（为复现异常构造）。
    kind: String,
    #[serde(rename = "ref")]
    reference: String,
}

#[derive(Deserialize)]
struct Exchange {
    request: String,
    /// 本次请求之后依次交给驱动的原始帧。空数组表示设备没有应答。
    #[serde(default)]
    responses: Vec<ResponseSpec>,
    /// 录制时的应答时延（毫秒）。回放按虚拟时钟推进，不真实等待。
    #[serde(default)]
    delay_ms: u32,
    #[serde(default)]
    note: String,
}

/// 一条应答：裸帧沿用这次交换的 `delay_ms`；写成对象可以单独指定到达
/// 时延，用来复现“先来一条陈旧帧、真正的应答超出预算”的现场。
#[derive(Deserialize)]
#[serde(untagged)]
enum ResponseSpec {
    Frame(String),
    Timed {
        frame: String,
        #[serde(default)]
        delay_ms: Option<u32>,
    },
}

impl ResponseSpec {
    fn frame(&self) -> &str {
        match self {
            Self::Frame(f) => f,
            Self::Timed { frame, .. } => frame,
        }
    }

    fn delay(&self) -> Option<u32> {
        match self {
            Self::Frame(_) => None,
            Self::Timed { delay_ms, .. } => *delay_ms,
        }
    }
}

struct Scripted {
    request: Vec<u8>,
    responses: Vec<Vec<u8>>,
    /// 每条应答自己的到达时延；`None` 用交换级的 `delay`。
    delays: Vec<Option<Duration>>,
    delay: Duration,
    note: String,
}

/// 已排期、尚未交付的一帧应答。
struct Scheduled {
    due: Duration,
    seq: u64,
    frame: Vec<u8>,
}

/// 回放期间发出的全部请求，供只读边界断言使用。
#[derive(Clone, Default)]
pub(crate) struct ReplayLog(Arc<Mutex<ReplayLogInner>>);

#[derive(Default)]
struct ReplayLogInner {
    frames: Vec<Vec<u8>>,
    /// 发现到的 `(设备索引, 功能 ID) → 功能索引`；运行态写帧判定需要它。
    features: std::collections::BTreeMap<(u8, u16), u8>,
}

impl ReplayLogInner {
    fn feature_id(&self, dev: u8, index: u8) -> Option<u16> {
        self.features
            .iter()
            .find_map(|(&(d, id), &idx)| (d == dev && idx == index).then_some(id))
    }
}

/// `root.getFeature(feature_id)` 请求：返回 `(设备索引, 功能 ID)`。
fn feature_lookup_request(frame: &[u8]) -> Option<(u8, u16)> {
    if frame.len() < 6 || frame[0] != 0x11 || frame[2] != 0 || frame[3] >> 4 != 0 {
        return None;
    }
    let feature = u16::from_be_bytes([frame[4], frame[5]]);
    (feature != 0).then_some((frame[1], feature))
}

impl ReplayLog {
    fn push(&self, frame: &[u8]) {
        self.0.lock().unwrap().frames.push(frame.to_vec());
    }

    /// 从功能发现请求的脚本应答里记下功能索引，供运行态写帧断言解析。
    fn learn_features(&self, request: &[u8], responses: &[Vec<u8>]) {
        let Some((dev, feature_id)) = feature_lookup_request(request) else {
            return;
        };
        let Some(reply) = responses.first() else {
            return;
        };
        if reply.len() < 5 || reply[1] != dev || reply[2] != 0 || reply[3] >> 4 != 0 {
            return;
        }
        let index = reply[4];
        if index != 0 {
            self.0
                .lock()
                .unwrap()
                .features
                .insert((dev, feature_id), index);
        }
    }

    pub(crate) fn sent(&self) -> Vec<Vec<u8>> {
        self.0.lock().unwrap().frames.clone()
    }

    /// 只读会话的边界：一条写帧都不许出现。
    ///
    /// 板载写帧规则来自协议族本身（`Family::writes`）；HID++ 运行态写使用
    /// 动态功能索引（0x2201 功能 3、0x8060 功能 2），用回放中解析出的功能
    /// 索引一并判定。畸形帧仍然单独报，避免把"帧都没读对"当成"没写过设备"。
    pub(crate) fn assert_read_only(&self, protocol: crate::driver::Protocol) {
        let inner = self.0.lock().unwrap();
        for frame in &inner.frames {
            assert!(frame.len() >= 4, "回放了畸形请求帧：{frame:02X?}");
            let runtime_write = protocol.name() == "hidpp"
                && frame[0] == 0x11
                && inner
                    .feature_id(frame[1], frame[2])
                    .is_some_and(|id| super::hidpp::is_runtime_write(id, frame[3] >> 4));
            assert!(
                !protocol.writes_frame(frame) && !runtime_write,
                "只读会话出现写帧：{}",
                hex(frame)
            );
        }
    }
}

pub(crate) struct ReplayTransport {
    pending: VecDeque<Scripted>,
    /// 已排期但还没交出去的应答；包含旧请求的迟到帧，跨请求保留。
    scheduled: Vec<Scheduled>,
    seq: u64,
    log: ReplayLog,
    /// 与驱动共享的时钟，同时也是回放自己的“现在”。协议层的总预算和驱动的
    /// `sleep` 都推进这条时间轴，否则迟到的应答会被当成预算内到达。
    clock: Arc<VirtualClock>,
}

impl ReplayTransport {
    /// 读取 `tests/fixtures/<relative>` 并校验元数据。
    pub(crate) fn from_fixture(relative: &str) -> (Self, ReplayLog) {
        let path = format!("{}/tests/fixtures/{relative}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("读取报文 fixture 失败（{relative}）：{e}"));
        let (transport, log) = Self::from_json(&text);
        assert!(
            !transport.pending.is_empty(),
            "fixture {relative} 没有任何交换记录"
        );
        (transport, log)
    }

    pub(crate) fn from_json(text: &str) -> (Self, ReplayLog) {
        let fixture: Fixture = serde_json::from_str(text).expect("解析报文 fixture");
        assert_eq!(fixture.schema, 1, "未知的 fixture schema");
        assert!(!fixture.session.is_empty(), "fixture 缺少会话名");
        assert!(!fixture.device.brand.is_empty() && !fixture.device.model.is_empty());
        assert_eq!(fixture.device.vid.len(), 4, "VID 必须是 4 位十六进制");
        assert_eq!(fixture.device.pid.len(), 4, "PID 必须是 4 位十六进制");
        assert!(!fixture.device.connection.is_empty());
        if let Some(firmware) = &fixture.device.firmware {
            assert!(!firmware.is_empty(), "固件版本为空串时应写 null");
        }
        assert!(
            ["capture", "derived", "synthetic"].contains(&fixture.source.kind.as_str()),
            "未知的来源标注：{}",
            fixture.source.kind
        );
        assert!(!fixture.source.reference.is_empty(), "fixture 缺少来源说明");

        let pending: VecDeque<Scripted> = fixture
            .exchanges
            .into_iter()
            .map(|exchange| {
                assert!(
                    exchange.delay_ms < 10_000,
                    "{} 的时延异常：{} ms",
                    exchange.note,
                    exchange.delay_ms
                );
                let delays: Vec<Option<Duration>> = exchange
                    .responses
                    .iter()
                    .map(|r| {
                        let delay = r.delay().unwrap_or(exchange.delay_ms);
                        assert!(
                            delay < 10_000,
                            "{} 的应答时延异常：{delay} ms",
                            exchange.note
                        );
                        r.delay().map(|_| Duration::from_millis(delay as u64))
                    })
                    .collect();
                Scripted {
                    request: parse_hex(&exchange.request),
                    responses: exchange
                        .responses
                        .iter()
                        .map(|r| parse_hex(r.frame()))
                        .collect(),
                    delays,
                    delay: Duration::from_millis(exchange.delay_ms as u64),
                    note: exchange.note,
                }
            })
            .collect();

        let log = ReplayLog::default();
        (
            Self {
                pending,
                scheduled: Vec::new(),
                seq: 0,
                log: log.clone(),
                clock: Arc::new(VirtualClock::new()),
            },
            log,
        )
    }

    /// 本 fixture 记录的请求总数，用来确认回放表恰好用完。
    pub(crate) fn expected_requests(&self) -> usize {
        self.pending.len()
    }

    /// 交给驱动的共享时钟：驱动侧算预算、回放侧推进时间，必须是同一个。
    pub(crate) fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }

    /// 推进虚拟时间。时钟本身只前进不回退，驱动侧调用 `sleep` 推过的部分
    /// 也会保留在同一根时间轴上。
    fn advance_to(&mut self, at: Duration) {
        self.clock.set_elapsed(at);
    }
}

impl HidTransport for ReplayTransport {
    fn send(&mut self, report: &[u8]) -> Result<(), SendError> {
        self.log.push(report);
        let Some(next) = self.pending.front() else {
            return Err(SendError::Failed(format!(
                "回放表已用尽：收到未记录的请求 {}",
                hex(report)
            )));
        };
        if next.request != report {
            return Err(SendError::Failed(format!(
                "请求与 fixture 不符（{}）：期望 {}，收到 {}",
                next.note,
                hex(&next.request),
                hex(report)
            )));
        }
        let next = self.pending.pop_front().expect("已检查非空");
        self.log.learn_features(report, &next.responses);
        let now = self.clock.elapsed();
        for (frame, delay) in next.responses.into_iter().zip(next.delays) {
            // 逐帧时延让“陈旧帧在预算内、真正的应答超出预算”这种现场也能
            // 用虚拟时钟复现；没写时延的帧沿用交换级 delay。
            let due = now + delay.unwrap_or(next.delay);
            self.scheduled.push(Scheduled {
                due,
                seq: self.seq,
                frame,
            });
            self.seq += 1;
        }
        // 迟到帧按真实到达时间排序；同一时刻保持 fixture 里的先后顺序。
        self.scheduled.sort_by_key(|s| (s.due, s.seq));
        Ok(())
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let horizon = self.clock.elapsed() + timeout;
        if let Some(pos) = self.scheduled.iter().position(|s| s.due <= horizon) {
            let scheduled = self.scheduled.remove(pos);
            // 到期时间可能早于当前虚拟时间（上一轮等待已经越过它）。
            self.advance_to(scheduled.due);
            return Ok(Some(scheduled.frame));
        }
        self.advance_to(horizon);
        Ok(None)
    }

    fn alive(&self) -> bool {
        true
    }
}

fn parse_hex(text: &str) -> Vec<u8> {
    let bytes: Vec<u8> = text
        .split_whitespace()
        .map(|part| {
            u8::from_str_radix(part, 16)
                .unwrap_or_else(|_| panic!("fixture 里的十六进制无效：{part:?}"))
        })
        .collect();
    assert!(!bytes.is_empty(), "fixture 里的帧不能为空");
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::ReplayTransport;
    use crate::driver::transport::HidTransport;
    use std::time::Duration;

    fn fixture(exchanges: &str) -> String {
        format!(
            r#"{{
              "schema": 1,
              "device": {{"brand":"Test","model":"Replay","vid":"046D","pid":"C53F","connection":"wired"}},
              "source": {{"kind":"synthetic","ref":"时序测试"}},
              "session":"timing",
              "exchanges":[{exchanges}]
            }}"#
        )
    }

    fn exchange(request: &str, delay_ms: u32, responses: &[&str]) -> String {
        let responses = responses
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"request":"{request}","responses":[{responses}],"delay_ms":{delay_ms}}}"#)
    }

    /// 应答按虚拟时钟交付：预算没到 `delay_ms` 就不能提前读到。
    #[test]
    fn responses_are_delivered_only_after_their_delay() {
        let json = fixture(&exchange("AA BB", 100, &["01 02 03"]));
        let (mut replay, _log) = ReplayTransport::from_json(&json);
        replay.send(&[0xAA, 0xBB]).unwrap();
        assert_eq!(replay.recv(Duration::from_millis(99)).unwrap(), None);
        assert_eq!(
            replay.recv(Duration::from_millis(1)).unwrap(),
            Some(vec![1, 2, 3])
        );
    }

    /// 旧请求的迟到帧不能被下一请求覆盖；它按到达时间排在新应答之后。
    #[test]
    fn unconsumed_replies_survive_the_next_request() {
        let json = fixture(&format!(
            "{},{}",
            exchange("AA BB", 200, &["01"]),
            exchange("CC DD", 0, &["02"])
        ));
        let (mut replay, _log) = ReplayTransport::from_json(&json);
        replay.send(&[0xAA, 0xBB]).unwrap();
        assert_eq!(replay.recv(Duration::from_millis(100)).unwrap(), None);

        replay.send(&[0xCC, 0xDD]).unwrap();
        assert_eq!(replay.recv(Duration::ZERO).unwrap(), Some(vec![2]));
        assert_eq!(
            replay.recv(Duration::from_millis(100)).unwrap(),
            Some(vec![1])
        );
    }

    /// 同一请求里没消费完的应答同样保留，不能在下一次 send 时清空。
    #[test]
    fn partially_consumed_exchange_keeps_remaining_frames() {
        let json = fixture(&format!(
            "{},{}",
            exchange("AA BB", 0, &["01", "02"]),
            exchange("CC DD", 0, &["03"])
        ));
        let (mut replay, _log) = ReplayTransport::from_json(&json);
        replay.send(&[0xAA, 0xBB]).unwrap();
        assert_eq!(replay.recv(Duration::ZERO).unwrap(), Some(vec![1]));

        replay.send(&[0xCC, 0xDD]).unwrap();
        assert_eq!(replay.recv(Duration::ZERO).unwrap(), Some(vec![2]));
        assert_eq!(replay.recv(Duration::ZERO).unwrap(), Some(vec![3]));
    }

    /// 只读断言不能是空转：同一份 fixture 换成一条写帧，必须当场失败。
    /// 这条同时钉住"判定规则真的接进了断言"——协议族表里少填 `writes`，
    /// 正则断言会永远通过，只读边界就形同虚设。
    #[test]
    #[should_panic(expected = "只读会话出现写帧")]
    fn read_only_assertion_flags_a_write_frame() {
        // HID++ 20 字节请求：func<<4 | swid = 0x60，即扇区写入。
        let request: Vec<u8> = vec![0x11, 0x01, 0x07, 0x60]
            .into_iter()
            .chain(std::iter::repeat_n(0x00, 16))
            .collect();
        let json = fixture(&exchange(&hex_bytes(&request), 0, &[]));
        let (mut replay, log) = ReplayTransport::from_json(&json);
        replay.send(&request).unwrap();

        let protocol = crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项")
            .protocol;
        log.assert_read_only(protocol);
    }

    fn g304_protocol() -> crate::driver::Protocol {
        crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项")
            .protocol
    }

    fn hidpp_frame(dev: u8, feature: u8, func: u8, swid: u8, params: &[u8]) -> Vec<u8> {
        let mut frame = vec![0u8; 20];
        frame[0] = 0x11;
        frame[1] = dev;
        frame[2] = feature;
        frame[3] = (func << 4) | swid;
        for (i, byte) in params.iter().enumerate() {
            frame[4 + i] = *byte;
        }
        frame
    }

    /// 功能发现之后，0x2201 功能 3（设当前 DPI）必须被通用只读断言拦下。
    #[test]
    #[should_panic(expected = "只读会话出现写帧")]
    fn read_only_assertion_flags_runtime_dpi_write() {
        let discovery = hidpp_frame(1, 0, 0, 0x0B, &[0x22, 0x01]);
        let reply = hidpp_frame(1, 0, 0, 0x0B, &[4]);
        let write = hidpp_frame(1, 4, 3, 0x0C, &[0, 0x03, 0x20]);
        let reply_hex = hex_bytes(&reply);
        let json = fixture(&format!(
            "{},{}",
            exchange(&hex_bytes(&discovery), 0, &[reply_hex.as_str()]),
            exchange(&hex_bytes(&write), 0, &[])
        ));
        let (mut replay, log) = ReplayTransport::from_json(&json);
        replay.send(&discovery).unwrap();
        replay.send(&write).unwrap();
        log.assert_read_only(g304_protocol());
    }

    /// 功能发现之后，0x8060 功能 2（设回报率）同样必须被拦下。
    #[test]
    #[should_panic(expected = "只读会话出现写帧")]
    fn read_only_assertion_flags_runtime_rate_write() {
        let discovery = hidpp_frame(1, 0, 0, 0x0B, &[0x80, 0x60]);
        let reply = hidpp_frame(1, 0, 0, 0x0B, &[5]);
        let write = hidpp_frame(1, 5, 2, 0x0C, &[1]);
        let reply_hex = hex_bytes(&reply);
        let json = fixture(&format!(
            "{},{}",
            exchange(&hex_bytes(&discovery), 0, &[reply_hex.as_str()]),
            exchange(&hex_bytes(&write), 0, &[])
        ));
        let (mut replay, log) = ReplayTransport::from_json(&json);
        replay.send(&discovery).unwrap();
        replay.send(&write).unwrap();
        log.assert_read_only(g304_protocol());
    }

    /// 同一功能索引上的读（0x2201 功能 2 读当前 DPI）不能被误判成写。
    #[test]
    fn read_only_assertion_accepts_runtime_dpi_read() {
        let discovery = hidpp_frame(1, 0, 0, 0x0B, &[0x22, 0x01]);
        let reply = hidpp_frame(1, 0, 0, 0x0B, &[4]);
        let read = hidpp_frame(1, 4, 2, 0x0C, &[0]);
        let reply_hex = hex_bytes(&reply);
        let json = fixture(&format!(
            "{},{}",
            exchange(&hex_bytes(&discovery), 0, &[reply_hex.as_str()]),
            exchange(&hex_bytes(&read), 0, &[])
        ));
        let (mut replay, log) = ReplayTransport::from_json(&json);
        replay.send(&discovery).unwrap();
        replay.send(&read).unwrap();
        log.assert_read_only(g304_protocol());
    }

    /// 反过来：一条读帧不能把断言弄炸，否则只读会话根本跑不过。
    #[test]
    fn read_only_assertion_accepts_a_read_frame() {
        let request: Vec<u8> = vec![0x11, 0x01, 0x07, 0x00]
            .into_iter()
            .chain(std::iter::repeat_n(0x00, 16))
            .collect();
        let json = fixture(&exchange(&hex_bytes(&request), 0, &[]));
        let (mut replay, log) = ReplayTransport::from_json(&json);
        replay.send(&request).unwrap();

        let protocol = crate::driver::profile(0x046D, 0xC53F)
            .and_then(|p| p.driver)
            .expect("Lightspeed 注册项")
            .protocol;
        log.assert_read_only(protocol);
    }

    fn hex_bytes(bytes: &[u8]) -> String {
        bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}
