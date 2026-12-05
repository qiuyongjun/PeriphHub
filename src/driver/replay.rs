//! 报文回放：把 `tests/fixtures` 里录制的请求/应答交给驱动。
//!
//! 与测试里的 `FakeIo` 分工不同：
//! * `FakeIo` 理解协议语义，用来构造状态机场景（吞写入、丢提交等）；
//! * `ReplayTransport` 只按请求字节严格匹配，用来钉死线上报文、异常帧
//!   顺序和只读边界。任何不在 fixture 里的请求（包括写入/提交）都会让
//!   会话立刻失败。
//!
//! 时序字段只作为记录保留，不在单测里真实等待：异常通过应答序列复现，
//! 不靠睡眠时间。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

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
    responses: Vec<String>,
    /// 录制时的应答时延（毫秒）。回放不真实等待，只用于文档和校验。
    #[serde(default)]
    delay_ms: u32,
    #[serde(default)]
    note: String,
}

struct Scripted {
    request: Vec<u8>,
    responses: VecDeque<Vec<u8>>,
    note: String,
}

/// 回放期间发出的全部请求，供只读边界断言使用。
#[derive(Clone, Default)]
pub(crate) struct ReplayLog(Arc<Mutex<Vec<Vec<u8>>>>);

impl ReplayLog {
    fn push(&self, frame: &[u8]) {
        self.0.lock().unwrap().push(frame.to_vec());
    }

    pub(crate) fn sent(&self) -> Vec<Vec<u8>> {
        self.0.lock().unwrap().clone()
    }

    /// 雷柏只读会话：不允许出现 `A5 A5`（写）或 `A5 A3`（提交）。
    pub(crate) fn assert_rapoo_read_only(&self) {
        for frame in self.sent() {
            assert!(frame.len() >= 3, "回放了畸形请求帧：{frame:02X?}");
            assert!(
                frame[2] != 0xA5 && frame[2] != 0xA3,
                "只读会话出现写/提交帧：{}",
                hex(&frame)
            );
        }
    }

    /// HID++ 只读会话：功能号 ≥ 6 是扇区写入/提交。
    pub(crate) fn assert_hidpp_read_only(&self) {
        for frame in self.sent() {
            assert!(frame.len() >= 4, "回放了畸形请求帧：{frame:02X?}");
            assert!((frame[3] >> 4) < 6, "只读会话出现写入功能：{}", hex(&frame));
        }
    }
}

pub(crate) struct ReplayTransport {
    pending: VecDeque<Scripted>,
    current: VecDeque<Vec<u8>>,
    log: ReplayLog,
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
                Scripted {
                    request: parse_hex(&exchange.request),
                    responses: exchange.responses.iter().map(|r| parse_hex(r)).collect(),
                    note: exchange.note,
                }
            })
            .collect();

        let log = ReplayLog::default();
        (
            Self {
                pending,
                current: VecDeque::new(),
                log: log.clone(),
            },
            log,
        )
    }

    /// 本 fixture 记录的请求总数，用来确认回放表恰好用完。
    pub(crate) fn expected_requests(&self) -> usize {
        self.pending.len()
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
        self.current = next.responses;
        Ok(())
    }

    fn recv(&mut self, _timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        Ok(self.current.pop_front())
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
