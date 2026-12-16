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
    /// 每个已知设备实例编号使用稳定、互不相同的占位。
    pub hex: String,
    /// 接收帧的处理结果：`accepted` / `stale` / `late` / `short` /
    /// `short-ok` / `busy` / `error` / `other-device` / `malformed`。
    /// 请求帧为 `None`。
    pub outcome: Option<&'static str>,
}

/// 设备实例编号（Unit UUID）的替换标记。
///
/// 第一个编号沿用旧格式；其余编号使用独立占位，保留接收器多设备关系。
/// `XX` 不是合法十六进制字节，转成 fixture 时必须显式换成测试用编号——
/// 这也是它比“看起来像真数据”的假编号更安全的地方。
const MASK: &str = "XX XX XX XX";

struct MaskPattern {
    pattern: String,
    replacement: String,
}

struct MaskPatterns {
    entries: VecDeque<MaskPattern>,
    next_label: u64,
}

impl MaskPatterns {
    /// 注册表跨会话保留，但最多记住一份报告容量内的近期设备。
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            next_label: 1,
        }
    }

    /// 重复登记只更新近期顺序，不改变已有设备的占位。
    fn register(&mut self, pattern: String) -> Option<String> {
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.pattern == pattern)
        {
            let known = self.entries.remove(index).expect("索引来自当前注册表");
            self.entries.push_back(known);
            return None;
        }
        if self.entries.len() == CAP {
            let _ = self.entries.pop_front();
        }
        let replacement = self.next_replacement();
        self.entries.push_back(MaskPattern {
            pattern,
            replacement: replacement.clone(),
        });
        Some(replacement)
    }

    /// 计数器回绕时也避开仍在使用的占位，避免把两台设备混为一台。
    fn next_replacement(&mut self) -> String {
        loop {
            let number = self.next_label;
            self.next_label = number.wrapping_add(1).max(1);
            let replacement = if number == 1 {
                MASK.to_string()
            } else {
                format!("X{number} X{number} X{number} X{number}")
            };
            if !self
                .entries
                .iter()
                .any(|entry| entry.replacement == replacement)
            {
                return replacement;
            }
        }
    }
}

struct Capture {
    frames: VecDeque<Frame>,
    dropped: usize,
    started: Instant,
}

thread_local! {
    static CAPTURE: RefCell<Option<Capture>> = const { RefCell::new(None) };
    /// 不随 begin/take 清空：下一会话仍可能收到已扫描设备的迟到应答。
    static MASK_PATTERNS: RefCell<MaskPatterns> = const { RefCell::new(MaskPatterns::new()) };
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
/// 替换即可，不必知道帧结构。重复登记保持原占位，零编号不属于设备身份。
pub(crate) fn redact_id(id: [u8; 4]) {
    if id.iter().all(|byte| *byte == 0) {
        return;
    }
    let pattern = hex(&id);
    let replacement = MASK_PATTERNS.with(|m| m.borrow_mut().register(pattern.clone()));
    let Some(replacement) = replacement else {
        return;
    };
    // 编号可能在帧被记录后才识别出来，已有帧同样需要回溯脱敏。
    CAPTURE.with(|c| {
        if let Some(cap) = c.borrow_mut().as_mut() {
            for frame in cap.frames.iter_mut() {
                mask_in(&mut frame.hex, &pattern, &replacement);
            }
        }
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
        MASK_PATTERNS.with(|m| {
            for entry in &m.borrow().entries {
                mask_in(&mut text, &entry.pattern, &entry.replacement);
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

/// 只替换完整字节 token，避免 X10 等占位的数字尾部被当成新编号。
///
/// 占位仍是四个 token，原始协议字节与收发缓冲不受影响。
fn mask_in(text: &mut String, pattern: &str, replacement: &str) -> bool {
    let mut hit = false;
    let mut start = 0;
    while let Some(offset) = text[start..].find(pattern) {
        let at = start + offset;
        let end = at + pattern.len();
        let before = at == 0 || text.as_bytes()[at - 1] == b' ';
        let after = end == text.len() || text.as_bytes()[end] == b' ';
        if before && after {
            text.replace_range(at..end, replacement);
            start = at + replacement.len();
            hit = true;
        } else {
            start = at + 1;
        }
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

    /// 明确隔离测试状态，同时保留被测 begin/take 的跨会话语义。
    fn reset_masks() {
        MASK_PATTERNS.with(|m| *m.borrow_mut() = MaskPatterns::new());
    }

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

    /// 先扫描第二台设备，再收到第一台的迟到应答，仍要隐藏第一台编号。
    #[test]
    fn several_devices_and_late_frames_keep_distinct_masks() {
        reset_masks();
        let first = [0x34, 0x12, 0xA7, 0x0C];
        let second = [0x56, 0x78, 0xAB, 0xCD];
        begin();
        redact_id(first);
        redact_id(second);
        push_in(&second, "accepted");
        push_in(&first, "late");
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "X2 X2 X2 X2");
        assert_eq!(frames[1].hex, MASK);
        assert_eq!(frames[1].outcome, Some("late"));
    }

    /// 重复登记不改占位，下一会话也保留两台设备的对应关系。
    #[test]
    fn repeated_ids_keep_their_masks_across_sessions() {
        reset_masks();
        let first = [1, 2, 3, 4];
        let second = [5, 6, 7, 8];
        begin();
        redact_id(first);
        redact_id(second);
        redact_id(first);
        assert_eq!(MASK_PATTERNS.with(|m| m.borrow().entries.len()), 2);
        let _ = take();
        begin();
        redact_id(second);
        push_in(&first, "accepted");
        push_in(&second, "accepted");
        let (frames, _) = take();
        assert_eq!(frames[0].hex, MASK);
        assert_eq!(frames[1].hex, "X2 X2 X2 X2");
    }

    /// 两个编号都可能在记录应答之后才识别，回溯仍须保留不同占位。
    #[test]
    fn registration_masks_all_devices_in_existing_frames() {
        reset_masks();
        begin();
        let original = [0x11, 1, 2, 3, 4, 0x22, 5, 6, 7, 8];
        push_in(&original, "accepted");
        redact_id([1, 2, 3, 4]);
        redact_id([5, 6, 7, 8]);
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "11 XX XX XX XX 22 X2 X2 X2 X2");
        assert_eq!(original, [0x11, 1, 2, 3, 4, 0x22, 5, 6, 7, 8]);
    }

    /// 近期设备列表有上限，重复登记的活跃设备不会被当作最旧记录移除。
    #[test]
    fn masks_are_bounded_and_recent_ids_stay_registered() {
        reset_masks();
        for value in 1..=CAP as u32 {
            redact_id(value.to_be_bytes());
        }
        redact_id(1u32.to_be_bytes());
        redact_id((CAP as u32 + 1).to_be_bytes());
        MASK_PATTERNS.with(|m| {
            let masks = m.borrow();
            assert_eq!(masks.entries.len(), CAP);
            assert!(masks
                .entries
                .iter()
                .any(|entry| entry.pattern == "00 00 00 01"));
            assert!(!masks
                .entries
                .iter()
                .any(|entry| entry.pattern == "00 00 00 02"));
        });
        begin();
        push_in(&1u32.to_be_bytes(), "late");
        push_in(&2u32.to_be_bytes(), "late");
        push_in(&(CAP as u32 + 1).to_be_bytes(), "accepted");
        let (frames, _) = take();
        assert_eq!(frames[0].hex, MASK);
        assert_eq!(frames[1].hex, "00 00 00 02");
        assert_eq!(frames[2].hex, "X257 X257 X257 X257");
    }

    /// 多位占位的数字尾部不是协议字节，不能连同其后的原始数据再次替换。
    #[test]
    fn numeric_mask_suffixes_are_not_treated_as_original_bytes() {
        reset_masks();
        for value in 1..=10 {
            redact_id([0x11, 0x22, 0x33, value]);
        }
        begin();
        push_in(&[0x11, 0x22, 0x33, 10, 0xAA, 0xBB, 0xCC], "accepted");
        redact_id([0x10, 0xAA, 0xBB, 0xCC]);
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "X10 X10 X10 X10 AA BB CC");
    }

    /// 全零不是唯一身份，不应占用首个占位或遮住普通配置中的零字节。
    #[test]
    fn zero_ids_do_not_consume_the_original_single_device_mask() {
        reset_masks();
        begin();
        redact_id([0; 4]);
        push_in(&[0; 4], "accepted");
        redact_id([1, 2, 3, 4]);
        push_in(&[1, 2, 3, 4], "accepted");
        let (frames, _) = take();
        assert_eq!(frames[0].hex, "00 00 00 00");
        assert_eq!(frames[1].hex, MASK);
    }
}
