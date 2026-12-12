//! 诊断用的协议帧记录。
//!
//! 用户报“DPI 不对”“电量读不到”时，光有数值没法复现：需要设备实际发出的
//! 请求和应答。这里在线程上开一个固定容量的环形缓冲，驱动在每次协议交换时
//! 往里塞一帧；诊断会话结束时取出来，写进报告，维护者可以直接转成
//! `tests/fixtures/` 的回放用例。
//!
//! 边界：
//! * 只在线程显式 [`begin`] 之后收集，普通采集线程零开销（一次
//!   `thread_local` 判断）；
//! * 记的是协议层交换（请求帧 / 应答帧），不含 HID 路径、序列号或键鼠输入
//!   报文——厂商通道里本来也不会出现它们；
//! * 设备实例编号（Unit UUID）按 [`redact_id`] 登记的字节模式脱敏：报告会
//!   贴进公开 issue，这个编号能关联到具体硬件，不能原样带出去；
//! * 应答帧在过滤前记录，并标注 `accepted` / `stale` / `late` / `short` /
//!   `short-ok` / `busy` / `error` / `other-device` / `malformed`，异常帧
//!   不会被静默丢掉；`short-ok` 表示短于协议定长帧但已覆盖本次请求所需
//!   数据、已补零后继续按状态判定（后续仍可能是 `stale`/`busy`/`error`）；
//! * 容量固定，超出后丢最早的帧并计数，报告里会说明丢了多少。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Instant;

/// 环形缓冲容量。
///
/// 一次 G304 全量只读会话约 84 次交换（168 帧），留一倍余量给档位更多、
/// 名字更长的型号。按 20 字节帧算，满容量约 24 KB，仍然贴得进 issue。
pub(crate) const CAP: usize = 256;

/// 一帧协议报文。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    /// `out` = 发给设备，`in` = 设备应答。
    pub dir: &'static str,
    /// 距本次会话开始的毫秒数。用来还原 `delay_ms`：有它才能看出“设备
    /// 800 ms 后才回”这类超时边缘问题。
    pub at_ms: u64,
    /// 十六进制、空格分隔。合法应答的写法与 `tests/fixtures` 一致；
    /// 被传输层丢弃的异常帧按设备原样保留（可能含报告 ID 前缀）。
    /// 设备实例编号已按 [`MASK`] 替换。
    pub hex: String,
    /// 接收帧的处理结果：`accepted` / `stale` / `late` / `short` /
    /// `short-ok` / `busy` / `error` / `other-device` / `malformed`。
    /// 请求帧为 `None`。
    pub outcome: Option<&'static str>,
}

/// 设备实例编号（Unit UUID）的替换标记。
///
/// 会话内把编号的每一处出现都换成同一个标记：既不留真值，也保持“同一个
/// 编号 = 同一个占位”的对应关系，回放里各帧之间的关联不会被打乱。
/// `XX` 不是合法十六进制字节，转成 fixture 时必须显式换成测试用编号——
/// 这也是它比“看起来像真数据”的假编号更安全的地方。
const MASK: &str = "XX XX XX XX";

struct Capture {
    frames: VecDeque<Frame>,
    dropped: usize,
    started: Instant,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    /// 本线程已登记的脱敏模式。故意不随 `begin`/`take` 清空：同一线程后续
    /// 的诊断会话对着的还是同一台设备，重新登记前记下的帧不能漏掉。
    static MASK_PATTERN: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// 开始记录：重置缓冲区。重复调用等于从头开始。
pub(crate) fn begin() {
    CAPTURE.with(|c| {
        *c.borrow_mut() = Some(Capture {
            frames: VecDeque::with_capacity(CAP),
            dropped: 0,
            started: Instant::now(),
        });
    });
}

/// 结束记录并取走内容：返回（帧，被丢弃的最早帧数）。之后线程不再收集。
pub(crate) fn take() -> (Vec<Frame>, usize) {
    CAPTURE.with(|c| {
        c.borrow_mut()
            .take()
            .map(|cap| (cap.frames.into_iter().collect(), cap.dropped))
            .unwrap_or_default()
    })
}

/// 记一帧。没有 `begin` 时什么也不做。
pub(crate) fn push(dir: &'static str, data: &[u8]) {
    push_frame(dir, data, None);
}

/// 记一帧设备应答，并标注处理结果。
///
/// 异常帧也要留下：短帧、迟到帧、忙状态和错误帧是排查“读不到/值不对”
/// 的关键证据，只在最终接受的应答上记录会丢掉现场。
pub(crate) fn push_in(data: &[u8], outcome: &'static str) {
    push_frame("in", data, Some(outcome));
}

/// 登记本设备实例编号，后续记下的每一帧都会替换掉它的每一处出现。
///
/// 端口和它在帧里的偏移由协议决定，但模式本身跨帧稳定，所以按字节模式
/// 替换即可，不必知道帧结构。重复登记同一编号是空操作。
pub(crate) fn redact_id(id: [u8; 4]) {
    let pattern = hex(&id);
    if pattern == MASK {
        return;
    }
    MASK_PATTERN.with(|m| {
        let mut slot = m.borrow_mut();
        if slot.as_deref() == Some(pattern.as_str()) {
            return;
        }
        *slot = Some(pattern.clone());
        // 登记之前记下的帧也要替换：编号一般在会话开头就读到，但记录顺序
        // 不该由它保证（先读配置、后读身份同样会命中）。
        CAPTURE.with(|c| {
            if let Some(cap) = c.borrow_mut().as_mut() {
                for frame in cap.frames.iter_mut() {
                    mask_in(&mut frame.hex, &pattern);
                }
            }
        });
    });
}

fn push_frame(dir: &'static str, data: &[u8], outcome: Option<&'static str>) {
    CAPTURE.with(|c| {
        let mut slot = c.borrow_mut();
        let Some(cap) = slot.as_mut() else {
            return;
        };
        if cap.frames.len() == CAP {
            cap.frames.pop_front();
            cap.dropped += 1;
        }
        let mut text = hex(data);
        MASK_PATTERN.with(|m| {
            if let Some(pattern) = m.borrow().as_deref() {
                mask_in(&mut text, pattern);
            }
        });
        cap.frames.push_back(Frame {
            dir,
            at_ms: cap.started.elapsed().as_millis() as u64,
            hex: text,
            outcome,
        });
    });
}

/// 把十六进制文本里模式的所有出现换成 [`MASK`]，返回是否命中。
///
/// 模式自身带分隔空格，空格在文本里只出现在字节边界，所以匹配不会切到
/// 半个字节；替换后每帧的字节数、长度和其余内容都保持不变。
fn mask_in(text: &mut String, pattern: &str) -> bool {
    let mut hit = false;
    while let Some(at) = text.find(pattern) {
        text.replace_range(at..at + pattern.len(), MASK);
        hit = true;
    }
    hit
}

fn hex(data: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(data.len() * 3);
    for (i, byte) in data.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        // 写入 String 不会失败；忽略返回值以满足 `write!` 的约定。
        let _ = write!(out, "{byte:02X}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 时间戳是会话内相对值：刚开启就记录的帧应该接近 0，报告里才能直接
    /// 用差值还原时延。
    #[test]
    fn timestamps_start_near_zero() {
        begin();
        push("out", &[0x01]);
        let (frames, _) = take();
        assert!(frames[0].at_ms < 50, "刚开启就记录的帧不该有明显延迟");
    }

    /// 没开启时不留任何痕迹：普通采集线程不该因为诊断功能变慢或占内存。
    #[test]
    fn records_nothing_until_started() {
        push("out", &[1, 2, 3]);
        assert_eq!(take(), (Vec::new(), 0));
    }

    /// 容量固定：超出后丢最早的帧并计数，先丢和后丢的顺序不能颠倒。
    #[test]
    fn wraps_and_counts_dropped_frames() {
        begin();
        // 两字节帧：序号超过 255 也不会回绕，期望值可以直接写。
        for i in 0..CAP + 6 {
            push("out", &[(i >> 8) as u8, i as u8]);
        }
        let (frames, dropped) = take();
        assert_eq!(frames.len(), CAP);
        assert_eq!(dropped, 6);
        assert_eq!(frames[0].hex, format!("{:02X} {:02X}", 6 >> 8, 6));
        // 时间戳单调不减：报告里要能按顺序还原每个交换的时延。
        assert!(frames.windows(2).all(|w| w[0].at_ms <= w[1].at_ms));
        assert_eq!(
            frames[CAP - 1].hex,
            format!("{:02X} {:02X}", (CAP + 5) >> 8, (CAP + 5) as u8)
        );
    }

    /// 取走后必须停止收集，否则诊断会话之外的线程会继续积累无用数据。
    #[test]
    fn take_stops_capture() {
        begin();
        push("out", &[0xBA, 0x00]);
        assert_eq!(take().0.len(), 1);
        push("in", &[0x01]);
        assert!(take().0.is_empty());
    }

    /// 帧格式与 fixture 一致：大写十六进制、空格分隔、两位一字节。
    #[test]
    fn formats_frames_like_fixtures() {
        begin();
        push("in", &[0x01, 0x00, 0xFF]);
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "01 00 FF");
    }

    /// 接收帧必须带上处理结果，异常帧不能因为被过滤就消失。
    #[test]
    fn incoming_frames_carry_their_outcome() {
        begin();
        push_in(&[0x01], "short");
        let (frames, _) = take();
        assert_eq!(frames[0].dir, "in");
        assert_eq!(frames[0].outcome, Some("short"));
    }

    /// 设备实例编号属于用户硬件身份，报告会公开：登记之后记下的帧必须
    /// 替换掉它的每一处出现，其余字节原样保留。
    #[test]
    fn unit_id_is_masked_in_later_frames() {
        begin();
        redact_id([0x34, 0x12, 0xA7, 0x0C]);
        let frame = [0x11, 0xFF, 0x03, 0x00, 0x01, 0x34, 0x12, 0xA7, 0x0C, 0x02];
        push_in(&frame, "accepted");
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "11 FF 03 00 01 XX XX XX XX 02");
    }

    /// 编号通常在会话开头读到，但记录顺序不该由它保证：登记之前已经
    /// 进缓冲的帧也必须脱敏。
    #[test]
    fn frames_recorded_before_registration_are_masked_too() {
        begin();
        let frame = [0x10, 0xFF, 0x03, 0x00, 0x01, 0x34, 0x12, 0xA7, 0x0C];
        push_in(&frame, "accepted");
        redact_id([0x34, 0x12, 0xA7, 0x0C]);
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "10 FF 03 00 01 XX XX XX XX");
    }

    /// 同一个编号在整段会话里始终换成同一个占位（回放里的对应关系不变），
    /// 不含编号的帧一个字节都不动。
    #[test]
    fn masking_is_stable_and_leaves_other_frames_alone() {
        begin();
        redact_id([0x34, 0x12, 0xA7, 0x0C]);
        push("out", &[0x10, 0xFF, 0x03, 0x00]);
        push_in(
            &[0x11, 0xFF, 0x03, 0x00, 0x01, 0x34, 0x12, 0xA7, 0x0C],
            "accepted",
        );
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "10 FF 03 00", "不含编号的帧不能动");
        assert_eq!(frames[1].hex, "11 FF 03 00 01 XX XX XX XX");

        // 第二个会话仍然对着同一台设备：登记不随 begin/take 丢失。
        begin();
        push_in(
            &[0x11, 0xFF, 0x03, 0x00, 0x01, 0x34, 0x12, 0xA7, 0x0C],
            "accepted",
        );
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "11 FF 03 00 01 XX XX XX XX");
    }
}
