//! 协议层与采集调度共用的时间来源。
//!
//! 生产路径用 [`SystemClock`]。回放测试注入 [`VirtualClock`]：传输层按虚拟
//! 时间交付应答，协议层也必须用同一根时间轴算总预算，否则两边各走一套——
//! 回放推进虚拟时间、协议算真实时间，迟到的应答就会被当成“预算内到达”，
//! 本该超时的用例一条也测不出来。
//!
//! 采集线程（`devices::run_worker`）同样只从 [`Clock`] 取当前时刻：测试注入
//! 虚拟时钟后，写入超时结算、写后确认重试、退出排空这些调度分支不必真的
//! 等满生产超时就能验证。

#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 协议层与采集调度的唯一时间入口。生产只有一个实现，测试注入虚拟实现。
pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> Instant;
    /// 等待 `d`。生产是真实睡眠；虚拟时钟只把时间轴向前推 `d`。
    ///
    /// 驱动里的协议节奏（雷柏命令间隔、提交保护期等）都走这里，测试才不会
    /// 为了跑完一份回放真的睡上几百毫秒。
    fn sleep(&self, d: Duration);
}

/// 墙钟：生产路径。
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// 虚拟时钟：只在测试推进时前进，不用真的等待。
///
/// 只在测试构建里存在：回放和采集线程测试都在 `cfg(test)` 下使用它。
#[cfg(test)]
///
/// 时间轴从创建时刻起算，`now()` 返回“创建时刻 + 已流逝”，因此协议里的
/// `Instant` 运算（截止时间、剩余预算）不用改写法，只是走的是虚拟秒。
pub(crate) struct VirtualClock {
    base: Instant,
    /// 已虚拟流逝的毫秒数。回放的等待预算是毫秒量级，亚毫秒的推进不累计。
    elapsed_ms: AtomicU64,
}

#[cfg(test)]
impl VirtualClock {
    pub(crate) fn new() -> Self {
        Self {
            base: Instant::now(),
            elapsed_ms: AtomicU64::new(0),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        Duration::from_millis(self.elapsed_ms.load(Ordering::Relaxed))
    }

    /// 把虚拟时间推到 `at`（只前进，不回退）。回放用绝对时间推进，避免
    /// 一次多步累计后和应答排期表算出不同的“现在”。
    pub(crate) fn set_elapsed(&self, at: Duration) {
        let ms = at.as_millis() as u64;
        let mut current = self.elapsed_ms.load(Ordering::Relaxed);
        while ms > current {
            match self.elapsed_ms.compare_exchange_weak(
                current,
                ms,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

#[cfg(test)]
impl Clock for VirtualClock {
    fn now(&self) -> Instant {
        // `base + elapsed` 只是把时间平移，`Instant` 的减法语义不受影响；
        // 偏移量是测试里的毫秒量级，不会溢出。
        self.base + self.elapsed()
    }

    fn sleep(&self, d: Duration) {
        self.set_elapsed(self.elapsed() + d);
    }
}

#[cfg(test)]
mod tests {
    use super::{Clock, SystemClock, VirtualClock};
    use std::time::Duration;

    /// 虚拟时间只前进：排期表可能给出比当前更早的时刻，不能被拉回去。
    #[test]
    fn virtual_clock_never_rewinds() {
        let clock = VirtualClock::new();
        let start = clock.now();
        clock.set_elapsed(Duration::from_millis(120));
        assert_eq!(clock.now() - start, Duration::from_millis(120));
        clock.set_elapsed(Duration::from_millis(40));
        assert_eq!(
            clock.now() - start,
            Duration::from_millis(120),
            "回退会打乱截止时间比较"
        );
    }

    /// 系统时钟至少单调不减。
    #[test]
    fn system_clock_moves_forward() {
        let before = SystemClock.now();
        let after = SystemClock.now();
        assert!(after >= before);
    }

    /// 虚拟睡眠不真实等待，只推进时间轴；驱动里的协议节奏因此可以直接
    /// 用 `sleep`，测试仍然瞬间跑完。
    #[test]
    fn virtual_clock_sleep_only_advances_the_timeline() {
        let clock = VirtualClock::new();
        let start = clock.now();
        clock.sleep(Duration::from_millis(80));
        assert_eq!(clock.now() - start, Duration::from_millis(80));
        assert_eq!(clock.elapsed(), Duration::from_millis(80));
    }
}
