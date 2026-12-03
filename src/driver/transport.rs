//! 驱动与 Windows HID 之间的窄接口。
//!
//! 只保留三个动作：发一帧、收一帧、句柄是否存活。overlapped 读取的取消、
//! 事件和缓冲生命周期都封在 Windows 实现里，协议层不再直接碰 HANDLE；
//! 测试因此可以用假实现模拟超时、写入失败和断连，不必接真机。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_GetAttributes, HidD_GetInputReport, HidD_SetOutputReport, HIDD_ATTRIBUTES,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

#[link(name = "kernel32", kind = "raw-dylib")]
extern "system" {
    fn ReadFile(h: HANDLE, buf: *mut c_void, n: u32, read: *mut u32, ov: *mut Overlapped) -> i32;
    fn WriteFile(
        h: HANDLE,
        buf: *const c_void,
        n: u32,
        written: *mut u32,
        ov: *mut Overlapped,
    ) -> i32;
    fn CreateEventW(attr: *mut c_void, manual: i32, initial: i32, name: *const u16) -> HANDLE;
    fn WaitForSingleObject(h: HANDLE, ms: u32) -> u32;
    fn GetOverlappedResult(h: HANDLE, ov: *mut Overlapped, transferred: *mut u32, wait: i32)
        -> i32;
    fn CancelIo(h: HANDLE) -> i32;
    fn GetLastError() -> u32;
}

const ERROR_IO_PENDING: u32 = 997;
const ERROR_IO_INCOMPLETE: u32 = 996;
const ERROR_OPERATION_ABORTED: u32 = 995;
/// 部分 HID 集合只有控制端点，不支持 overlapped 读写；遇到这些错误码
/// 时回退到旧的同步 API，避免重构直接让设备不可用。
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_INVALID_PARAMETER: u32 = 87;

/// 只有“这个集合没有对应端点”才回退。`ERROR_INVALID_PARAMETER` 对写来说
/// 更可能是报文长度/格式错误，不能据此永久关闭发送超时。
fn unsupported_read(code: u32) -> bool {
    code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED || code == ERROR_INVALID_PARAMETER
}

fn unsupported_write(code: u32) -> bool {
    code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED
}
/// 取消一次挂起的读取后，最多再等这么久让它真正完成。等不到就放弃这次
/// 读取并泄漏那一小块堆内存，避免内核稍后写回已释放的栈变量。
const CANCEL_WAIT_MS: u32 = 250;
/// 发送一帧的上限。`HidD_SetOutputReport` 是同步 IOCTL，没有超时；
/// 改为 overlapped `WriteFile` 后由这里统一封顶。
const SEND_TIMEOUT: Duration = Duration::from_millis(500);

/// 驱动只需要这三件事。
///
/// `timeout` 是上限而不是保证：没有数据时实现可以提前返回 `Ok(None)`，
/// 轮询节奏由调用方掌握。
pub(crate) trait HidTransport: Send {
    fn send(&mut self, report: &[u8]) -> Result<(), String>;
    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String>;
    fn alive(&self) -> bool;
}

fn wide_path(path: &[u16]) -> Vec<u16> {
    let mut p = path.to_vec();
    if p.last() != Some(&0) {
        p.push(0);
    }
    p
}

fn handle_alive(handle: HANDLE) -> bool {
    unsafe {
        let mut attr: HIDD_ATTRIBUTES = std::mem::zeroed();
        attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
        HidD_GetAttributes(handle, &mut attr) != 0
    }
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: HANDLE,
}

/// 一次 overlapped 读取需要的缓冲区和事件。放在堆上，超时取消后即使内核
/// 稍后才完成，也不会写到已经退栈的内存；最坏情况下故意泄漏这一块。
///
/// 事件必须每次读取独占：共用一个事件时，上一次被放弃的读取稍后完成会把
/// 事件置位，新读取的等待被提前唤醒，`GetOverlappedResult` 却报
/// `ERROR_IO_INCOMPLETE`，此时释放缓冲就是释放后使用。
struct PendingRead {
    ov: Overlapped,
    buf: Vec<u8>,
    event: HANDLE,
}

impl Drop for PendingRead {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.event) };
    }
}

/// 一次 overlapped 写入。缓冲区和 OVERLAPPED 必须活到内核完成这次写，
/// 超时后取消也能安全放弃。
struct PendingWrite {
    ov: Overlapped,
    buf: Vec<u8>,
    event: HANDLE,
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.event) };
    }
}

/// HID++ 使用的 overlapped 通道。
pub(crate) struct OverlappedHid {
    handle: HANDLE,
    /// 每次读取的缓冲长度，由协议层的报告长度决定。
    report_len: usize,
    /// 内核持有 `ov` 的地址，Vec 扩容搬移元素会让指针失效，所以每项单独
    /// 装箱；缓冲本身已经在堆上，但这里要固定的是 OVERLAPPED 的地址。
    #[allow(clippy::vec_box)]
    abandoned: Vec<Box<PendingRead>>,
    /// 超时后仍未确认完成的写入。和读取一样，缓冲不能提前释放。
    #[allow(clippy::vec_box)]
    abandoned_writes: Vec<Box<PendingWrite>>,
    /// 该集合不支持 overlapped 读取（只有控制端点）。
    read_unsupported: bool,
    /// 该集合不支持 overlapped 写入，已回退到同步 `HidD_SetOutputReport`。
    fallback_send: bool,
    /// 只读诊断会话：不支持 overlapped 写入时直接失败，不回退到没有超时
    /// 的同步发送。
    strict: bool,
}

impl OverlappedHid {
    pub(crate) fn open(path: &[u16], report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_len, false)
    }

    /// 只读诊断会话：写入失败时不切换到同步 `HidD_SetOutputReport`，
    /// 否则设备异常时查询请求的发送会绕过所有超时。
    pub(crate) fn open_strict(path: &[u16], report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_len, true)
    }

    fn with_mode(path: &[u16], report_len: usize, strict: bool) -> Result<Self, String> {
        let p = wide_path(path);
        let handle = unsafe {
            CreateFileW(
                p.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "打开设备失败（错误码 {}）",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            handle,
            report_len,
            abandoned: Vec::new(),
            abandoned_writes: Vec::new(),
            read_unsupported: false,
            fallback_send: false,
            strict,
        })
    }

    /// 该集合是否已确认不支持 overlapped 读取。
    fn read_unsupported(&self) -> bool {
        self.read_unsupported
    }

    /// 旧的同步发送路径，只在 overlapped 写入不被支持时使用。
    fn blocking_send(&self, report: &[u8]) -> Result<(), String> {
        let ok = unsafe {
            HidD_SetOutputReport(
                self.handle,
                report.as_ptr() as *const c_void,
                report.len() as u32,
            )
        };
        if ok == 0 {
            return Err("发送命令失败".into());
        }
        Ok(())
    }

    /// 打开时校验 VID/PID 用。句柄是 overlapped 的，属性查询仍然同步。
    pub(crate) fn ids(&self) -> Option<(u16, u16)> {
        unsafe {
            let mut attr: HIDD_ATTRIBUTES = std::mem::zeroed();
            attr.Size = std::mem::size_of::<HIDD_ATTRIBUTES>() as u32;
            if HidD_GetAttributes(self.handle, &mut attr) == 0 {
                return None;
            }
            Some((attr.VendorID, attr.ProductID))
        }
    }

    /// 回收已经真正完成的挂起读取/写入。
    ///
    /// 没有这一步，设备长时间不响应时列表会随每次超时增长，直到 Drop。
    fn reap_abandoned(&mut self) {
        if self.abandoned.is_empty() {
            return;
        }
        let mut alive = Vec::with_capacity(self.abandoned.len());
        for mut p in self.abandoned.drain(..) {
            // 事件已置位 = 这次 IO 已结束（成功、取消或出错），缓冲区可以
            // 安全释放；未置位说明内核仍持有 OVERLAPPED，必须继续保留。
            let done = unsafe { WaitForSingleObject(p.event, 0) == 0 };
            if done {
                let mut n = 0u32;
                unsafe {
                    GetOverlappedResult(self.handle, &mut p.ov, &mut n, 0);
                }
                continue;
            }
            alive.push(p);
        }
        self.abandoned = alive;
    }

    fn reap_abandoned_writes(&mut self) {
        if self.abandoned_writes.is_empty() {
            return;
        }
        let mut alive = Vec::with_capacity(self.abandoned_writes.len());
        for mut p in self.abandoned_writes.drain(..) {
            let done = unsafe { WaitForSingleObject(p.event, 0) == 0 };
            if done {
                let mut n = 0u32;
                unsafe {
                    GetOverlappedResult(self.handle, &mut p.ov, &mut n, 0);
                }
                continue;
            }
            alive.push(p);
        }
        self.abandoned_writes = alive;
    }

    /// One overlapped read, bounded by `timeout`（包含取消等待）。
    ///
    /// 超时这一路不能“取消完就返回”：`CancelIo` 只是请求取消，内核仍可能
    /// 稍后才完成这次读。读取缓冲在堆上，取消后用有界等待确认结束；等不到
    /// 就把这块缓冲挂到 `abandoned`，由 `Drop`/后续读取再确认一次——既不会
    /// use-after-free，也不会让采集线程永久卡住。
    fn read_frame(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        self.reap_abandoned();
        self.reap_abandoned_writes();
        let (wait_ms, grace_ms) = split_timeout(timeout);
        unsafe {
            let event = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err("创建读取事件失败".into());
            }
            let mut pending = Box::new(PendingRead {
                ov: Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: event,
                },
                buf: vec![0u8; self.report_len],
                event,
            });
            let mut read = 0u32;
            let len = pending.buf.len() as u32;
            let ok = ReadFile(
                self.handle,
                pending.buf.as_mut_ptr() as *mut c_void,
                len,
                &mut read,
                &mut pending.ov,
            );
            let taken = |read: u32, buf: &[u8]| buf[..(read as usize).min(buf.len())].to_vec();
            if ok != 0 {
                return Ok(Some(taken(read, &pending.buf)));
            }
            let code = GetLastError();
            if code != ERROR_IO_PENDING {
                if unsupported_read(code) {
                    self.read_unsupported = true;
                    return Err("读取方式不支持".into());
                }
                return Err("读取应答失败".into());
            }
            if WaitForSingleObject(event, wait_ms) == 0 {
                if GetOverlappedResult(self.handle, &mut pending.ov, &mut read, 0) == 0 {
                    return Err("读取应答失败".into());
                }
                return Ok(Some(taken(read, &pending.buf)));
            }
            // 超时：取消、用预留的 grace 确认结束；确认不了就安全放弃。
            CancelIo(self.handle);
            if WaitForSingleObject(event, grace_ms) != 0 {
                self.abandoned.push(pending);
                return Ok(None);
            }
            if GetOverlappedResult(self.handle, &mut pending.ov, &mut read, 0) != 0 {
                return Ok(Some(taken(read, &pending.buf)));
            }
            if GetLastError() != ERROR_OPERATION_ABORTED {
                return Err("读取应答失败".into());
            }
            Ok(None)
        }
    }

    /// One overlapped write, bounded by `timeout`（包含取消等待）。
    fn write_frame(&mut self, report: &[u8], timeout: Duration) -> Result<(), String> {
        self.reap_abandoned();
        self.reap_abandoned_writes();
        let (wait_ms, grace_ms) = split_timeout(timeout);
        unsafe {
            let event = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err("创建写入事件失败".into());
            }
            let mut pending = Box::new(PendingWrite {
                ov: Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: event,
                },
                buf: report.to_vec(),
                event,
            });
            let mut written = 0u32;
            let ok = WriteFile(
                self.handle,
                pending.buf.as_ptr() as *const c_void,
                pending.buf.len() as u32,
                &mut written,
                &mut pending.ov,
            );
            if ok != 0 {
                return Ok(());
            }
            let code = GetLastError();
            if code != ERROR_IO_PENDING {
                if unsupported_write(code) {
                    // 只读诊断不切换同步发送：HidD_SetOutputReport 没有超时，
                    // 设备异常时会把整个查询挂住。
                    if self.strict {
                        return Err("发送方式不支持（只读诊断不回退到同步发送）".into());
                    }
                    self.fallback_send = true;
                    return Err("发送方式不支持".into());
                }
                return Err("发送命令失败".into());
            }
            if WaitForSingleObject(event, wait_ms) == 0 {
                if GetOverlappedResult(self.handle, &mut pending.ov, &mut written, 0) == 0 {
                    return Err("发送命令失败".into());
                }
                return Ok(());
            }
            CancelIo(self.handle);
            if WaitForSingleObject(event, grace_ms) != 0 {
                self.abandoned_writes.push(pending);
                return Err("发送命令超时".into());
            }
            if GetOverlappedResult(self.handle, &mut pending.ov, &mut written, 0) == 0 {
                return Err(if GetLastError() == ERROR_OPERATION_ABORTED {
                    "发送命令超时".into()
                } else {
                    "发送命令失败".into()
                });
            }
            Ok(())
        }
    }

    /// 关句柄前最后确认一次所有被放弃的读写。内核可能仍持有 OVERLAPPED，
    /// 等不到就故意漏掉那块堆内存，绝不能让它写到已释放的地址。
    fn cancel_pending_for_drop(&mut self) {
        if self.abandoned.is_empty() && self.abandoned_writes.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(CANCEL_WAIT_MS as u64);
        unsafe {
            CancelIo(self.handle);
            let mut stalled_reads = Vec::new();
            for mut p in self.abandoned.drain(..) {
                let left = deadline.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    WaitForSingleObject(p.event, left.as_millis().max(1) as u32);
                }
                let mut n = 0u32;
                if GetOverlappedResult(self.handle, &mut p.ov, &mut n, 0) == 0
                    && GetLastError() == ERROR_IO_INCOMPLETE
                {
                    stalled_reads.push(p);
                }
            }
            let mut stalled_writes = Vec::new();
            for mut p in self.abandoned_writes.drain(..) {
                let left = deadline.saturating_duration_since(Instant::now());
                if !left.is_zero() {
                    WaitForSingleObject(p.event, left.as_millis().max(1) as u32);
                }
                let mut n = 0u32;
                if GetOverlappedResult(self.handle, &mut p.ov, &mut n, 0) == 0
                    && GetLastError() == ERROR_IO_INCOMPLETE
                {
                    stalled_writes.push(p);
                }
            }
            if !stalled_reads.is_empty() {
                std::mem::forget(stalled_reads);
            }
            if !stalled_writes.is_empty() {
                std::mem::forget(stalled_writes);
            }
        }
    }
}

/// 取消确认的固定宽限。按比例预留会把 Rapoo 的 400ms 数据窗口明显压缩；
/// 固定 50ms 通常足够完成一次 HID 取消，等不到就安全放弃缓冲。
const CANCEL_GRACE_MS: u32 = 50;

/// 把总超时拆成“等待数据”和“取消确认”两段，保证总时长不超出调用方上限。
fn split_timeout(timeout: Duration) -> (u32, u32) {
    let total = timeout.as_millis().min(u32::MAX as u128) as u32;
    let grace = total.min(CANCEL_GRACE_MS);
    (total.saturating_sub(grace), grace)
}

/// 把 `ReadFile` 的原始帧归一到协议层的应答格式。
///
/// Rapoo 的应答是 32 字节、状态在首字节；带报告 ID 的集合会让 `ReadFile`
/// 多返回一个 ID 前缀字节。两种长度都接受，其余长度不是本通道的应答。
fn normalize_reply(frame: Vec<u8>, report_id: u8, report_len: usize) -> Option<Vec<u8>> {
    let frame = if frame.len() == report_len + 1 {
        // 只有报告 ID 匹配才是本通道的应答；同集合其它输入报告不能剥掉
        // 首字节后当成协议应答。
        if frame[0] != report_id {
            return None;
        }
        frame[1..].to_vec()
    } else {
        frame
    };
    (frame.len() == report_len).then_some(frame)
}

impl HidTransport for OverlappedHid {
    fn send(&mut self, report: &[u8]) -> Result<(), String> {
        if self.fallback_send {
            return self.blocking_send(report);
        }
        match self.write_frame(report, SEND_TIMEOUT) {
            Ok(()) => Ok(()),
            Err(_) if self.fallback_send => {
                crate::log::line(
                    "WARN",
                    "该设备不支持 overlapped 写入，已回退到 HidD_SetOutputReport",
                );
                self.blocking_send(report)
            }
            Err(e) => Err(e),
        }
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        self.read_frame(timeout)
    }

    fn alive(&self) -> bool {
        handle_alive(self.handle)
    }
}

impl Drop for OverlappedHid {
    fn drop(&mut self) {
        self.cancel_pending_for_drop();
        unsafe { CloseHandle(self.handle) };
    }
}

// 句柄只在拥有驱动的采集线程里使用；trait 的 Send 是把它移进线程所必需的。
unsafe impl Send for OverlappedHid {}

/// Rapoo 使用的查询通道。
///
/// 以前这里直接调 `HidD_GetInputReport`：它是同步 IOCTL，没有超时，
/// 设备卡死时采集线程会永久停在这次调用上，上层所有写入期限、退出预算
/// 和 `link_alive` 都失效。现在复用 `OverlappedHid` 的 `ReadFile` 路径，
/// 把超时真正交给内核；长度不符的输入帧继续等待剩余预算。
///
/// 协议层的应答以状态字节开头（见 `docs/protocol.md` §2），而带报告 ID 的
/// 集合会让 `ReadFile` 在输入报告前多放一个 ID 字节。这里统一剥掉前缀，
/// 让两条读取路径交给协议层的都是同一个 32 字节格式。
pub(crate) struct BlockingHid {
    inner: OverlappedHid,
    report_id: u8,
    report_len: usize,
    path: Vec<u16>,
    /// 该集合不支持 overlapped 读取时，回退到旧的同步查询。
    fallback: bool,
    /// 回退路径专用句柄。`HidD_GetInputReport` 不支持 overlapped I/O，
    /// 不能在 overlapped 句柄上复用。
    legacy: Option<HANDLE>,
    /// 连续无数据次数，用于提示“可能只支持控制端点”。
    timeouts: u32,
    hinted: bool,
    /// 只读诊断会话：不允许回退到没有超时的同步查询或同步发送，也不接受
    /// legacy 开关。
    strict: bool,
}

impl BlockingHid {
    pub(crate) fn open(path: &[u16], report_id: u8, report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_id, report_len, false)
    }

    /// 只读诊断会话：集合不支持 overlapped 读取时直接失败，而不是切到
    /// 无超时的 `HidD_GetInputReport`。`PERIPHHUB_RAPOO_LEGACY_READ` 是
    /// 真机排查用的运行期开关，诊断路径忽略它。
    pub(crate) fn open_strict(
        path: &[u16],
        report_id: u8,
        report_len: usize,
    ) -> Result<Self, String> {
        Self::with_mode(path, report_id, report_len, true)
    }

    fn with_mode(
        path: &[u16],
        report_id: u8,
        report_len: usize,
        strict: bool,
    ) -> Result<Self, String> {
        // 部分只暴露控制端点的设备会让 ReadFile 永远超时；留一个显式开关，
        // 便于真机排查时强制走旧的同步查询。
        let fallback = !strict
            && std::env::var("PERIPHHUB_RAPOO_LEGACY_READ")
                .map(|v| v == "1")
                .unwrap_or(false);
        Ok(Self {
            // 多留一个字节：集合带报告 ID 时，ReadFile 会把 ID 放在首字节。
            // strict 要同时传给发送路径，否则查询请求仍可能回退到同步发送。
            inner: if strict {
                OverlappedHid::open_strict(path, report_len + 1)?
            } else {
                OverlappedHid::open(path, report_len + 1)?
            },
            report_id,
            report_len,
            path: path.to_vec(),
            fallback,
            legacy: None,
            timeouts: 0,
            hinted: false,
            strict,
        })
    }

    fn note_timeout(&mut self) {
        self.timeouts = self.timeouts.saturating_add(1);
        if self.timeouts >= 5 && !self.hinted {
            self.hinted = true;
            if self.strict {
                crate::log::line("WARN", "只读诊断连续读取超时，已停止；不会回退到同步查询");
            } else {
                crate::log::line(
                    "WARN",
                    "连续读取超时；若该设备只支持控制端点，可设置 PERIPHHUB_RAPOO_LEGACY_READ=1 后重启",
                );
            }
        }
    }

    /// 打开时校验 VID/PID 用；之后驱动不再需要设备属性。
    pub(crate) fn ids(&self) -> Option<(u16, u16)> {
        self.inner.ids()
    }

    fn legacy_handle(&mut self) -> Result<HANDLE, String> {
        if let Some(handle) = self.legacy {
            return Ok(handle);
        }
        let p = wide_path(&self.path);
        let handle = unsafe {
            CreateFileW(
                p.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err("打开设备失败（同步读取回退）".into());
        }
        self.legacy = Some(handle);
        Ok(handle)
    }

    /// 旧的同步查询。只有 overlapped 读取不被支持时才用；这条路径没有
    /// 超时，但至少能让只暴露控制端点的设备继续工作。
    fn legacy_recv(&mut self) -> Result<Option<Vec<u8>>, String> {
        let handle = self.legacy_handle()?;
        let mut resp = vec![0u8; self.report_len];
        resp[0] = self.report_id;
        let ok = unsafe {
            HidD_GetInputReport(handle, resp.as_mut_ptr() as *mut c_void, resp.len() as u32)
        };
        Ok((ok != 0).then_some(resp))
    }
}

impl Drop for BlockingHid {
    fn drop(&mut self) {
        if let Some(handle) = self.legacy.take() {
            unsafe { CloseHandle(handle) };
        }
    }
}

// 同 OverlappedHid：句柄只随驱动在单个采集线程内移动。
unsafe impl Send for BlockingHid {}

impl HidTransport for BlockingHid {
    fn send(&mut self, report: &[u8]) -> Result<(), String> {
        self.inner.send(report)
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        if self.fallback {
            return self.legacy_recv();
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            match self.inner.recv(left) {
                Ok(Some(frame)) => {
                    self.timeouts = 0;
                    // 其他输入报告（长度不符）不是协议应答，丢掉后继续等。
                    if let Some(reply) = normalize_reply(frame, self.report_id, self.report_len) {
                        return Ok(Some(reply));
                    }
                }
                Ok(None) => {
                    self.note_timeout();
                    return Ok(None);
                }
                Err(e) => {
                    if self.inner.read_unsupported() {
                        if self.strict {
                            return Err("该集合不支持带超时的读取，只读诊断不回退到同步查询".into());
                        }
                        self.fallback = true;
                        crate::log::line(
                            "WARN",
                            "该设备不支持 overlapped 读取，已回退到 HidD_GetInputReport",
                        );
                        return self.legacy_recv();
                    }
                    return Err(e);
                }
            }
        }
    }

    fn alive(&self) -> bool {
        self.inner.alive()
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_reply;

    const REPORT_LEN: usize = 32;
    const REPORT_ID: u8 = 0xBA;

    /// 真机应答（状态在首字节）原样交给协议层。
    #[test]
    fn status_first_reply_passes_through() {
        let mut frame = vec![0u8; REPORT_LEN];
        frame[0] = 1;
        frame[1] = 0x7D;
        assert_eq!(
            normalize_reply(frame.clone(), REPORT_ID, REPORT_LEN),
            Some(frame)
        );
    }

    /// 带报告 ID 的集合：`ReadFile` 多返回一个前缀字节，必须剥掉后才能
    /// 按协议解析状态。原始报文 `BA 01 7D 00…` 应变成 `01 7D 00…`。
    #[test]
    fn report_id_prefix_is_stripped() {
        let mut raw = vec![0u8; REPORT_LEN + 1];
        raw[0] = REPORT_ID;
        raw[1] = 1;
        raw[2] = 0x7D;
        let reply = normalize_reply(raw, REPORT_ID, REPORT_LEN).expect("应剥掉报告 ID 前缀");
        assert_eq!(reply.len(), REPORT_LEN);
        assert_eq!(&reply[..2], &[1, 0x7D]);
    }

    /// 长度不符的帧（其他输入报告）不能当成应答。
    #[test]
    fn frames_of_other_lengths_are_rejected() {
        assert_eq!(
            normalize_reply(vec![0u8; REPORT_LEN - 1], REPORT_ID, REPORT_LEN),
            None
        );
        assert_eq!(
            normalize_reply(vec![0u8; REPORT_LEN + 2], REPORT_ID, REPORT_LEN),
            None
        );
    }

    /// 同集合的其它输入报告可能恰好也是 33 字节；报告 ID 不匹配时必须丢弃，
    /// 不能剥掉首字节后当成协议应答。
    #[test]
    fn frames_with_other_report_ids_are_rejected() {
        let mut raw = vec![0u8; REPORT_LEN + 1];
        raw[0] = 0xBB;
        raw[1] = 1;
        raw[2] = 0x7D;
        assert_eq!(normalize_reply(raw, REPORT_ID, REPORT_LEN), None);
    }

    /// 总超时按“等待数据 + 取消确认”拆分，绝不超出调用方的预算。
    #[test]
    fn timeout_budget_includes_cancel_grace() {
        let split = |ms| super::split_timeout(std::time::Duration::from_millis(ms));
        assert_eq!(split(400), (350, 50));
        assert_eq!(split(30), (0, 30), "短超时必须全部留给取消确认");
        assert_eq!(split(0), (0, 0));
    }
}
