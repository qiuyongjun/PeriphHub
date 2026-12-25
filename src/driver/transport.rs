//! 驱动与 Windows HID 之间的窄接口。
//!
//! 只保留三个动作：发一帧、收一帧、句柄是否存活。overlapped 读取的取消、
//! 事件和缓冲生命周期都封在 Windows 实现里，协议层不再直接碰 HANDLE；
//! 测试因此可以用假实现模拟超时、写入失败和断连，不必接真机。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::HumanInterfaceDevice::{HidD_GetAttributes, HIDD_ATTRIBUTES};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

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
    fn CancelIoEx(h: HANDLE, ov: *mut Overlapped) -> i32;
    fn GetLastError() -> u32;
}

const ERROR_IO_PENDING: u32 = 997;
const ERROR_IO_INCOMPLETE: u32 = 996;
const ERROR_OPERATION_ABORTED: u32 = 995;
/// 部分 HID 集合只有控制端点，不支持 overlapped 读写；遇到这些错误码
/// 时改走控制端点，保留兼容性与通信超时。
const ERROR_INVALID_FUNCTION: u32 = 1;
const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_INVALID_PARAMETER: u32 = 87;

/// `CTL_CODE(FILE_DEVICE_KEYBOARD, 104, METHOD_OUT_DIRECT, FILE_ANY_ACCESS)`。
/// `HidD_GetInputReport` 内部就是这条 IOCTL；这里显式调用是为了把它挂到
/// overlapped 句柄上，超时后可以取消。
const IOCTL_HID_GET_INPUT_REPORT: u32 = 0x000B_01A2;
/// `HID_IN_CTL_CODE(101)`；报告（含 ID）放在 DeviceIoControl 的输入缓冲。
const IOCTL_HID_SET_OUTPUT_REPORT: u32 = 0x000B_0195;
/// 连续超时几次后试一次控制端点读取：只在设备确实不回中断 IN 报告时命中，
/// 正常设备不会走到这里。
const CONTROL_PROBE_AFTER: u32 = 3;
/// 探测用的短预算；探测失败不能把一次正常读取拖过驱动的 450ms 预算。
const CONTROL_PROBE_MS: u64 = 150;
/// 探测总预算下限。控制读取的固定 50ms 取消宽限会从预算里先扣掉，
/// 剩余不足同等宽限时真实等待几乎归零，探测只会立即取消并点燃冷却。
const CONTROL_PROBE_MIN_MS: u64 = CANCEL_GRACE_MS as u64 * 2;
/// 探测失败后的冷却：设备可能只是休眠，醒来后还要有机会自动切换。
const CONTROL_PROBE_COOLDOWN: Duration = Duration::from_secs(10);

/// 只有“这个集合没有对应端点”才回退。`ERROR_INVALID_PARAMETER` 对写来说
/// 更可能是报文长度/格式错误，不能据此改走另一个发送通道。
fn unsupported_read(code: u32) -> bool {
    code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED || code == ERROR_INVALID_PARAMETER
}

fn unsupported_write(code: u32) -> bool {
    code == ERROR_INVALID_FUNCTION || code == ERROR_NOT_SUPPORTED
}
/// 取消一次挂起的读取后，最多再等这么久让它真正完成。等不到就放弃这次
/// 读取并泄漏那一小块堆内存，避免内核稍后写回已释放的栈变量。
const CANCEL_WAIT_MS: u32 = 250;
/// 一帧的总发送上限，包含通道切换和取消确认。
const SEND_TIMEOUT: Duration = Duration::from_millis(500);
/// 取消后迟迟未确认完成、被放弃的读写总数上限。
///
/// 正常情况下每次新读写前都会回收已完成的项，只有内核长期不完成取消时列表
/// 才会增长。到上限说明这个句柄已无法可靠收尾：停用它并让 `alive()` 返回假，
/// 由上层重新打开设备，事件句柄与缓冲区不会随每次超时无限累积。
const MAX_ABANDONED_IO: usize = 32;
/// 句柄停用后交给上层/日志的统一原因，明确提示需要重新插拔或重扫。
const HANDLE_EXHAUSTED: &str = "挂起的 HID 读写过多，设备句柄已停用，请重新插拔设备或重新扫描";

/// 放弃列表是否达到停用上限。单独成函数便于在不触碰真实句柄的情况下验证边界。
fn abandoned_limit_reached(pending: usize) -> bool {
    pending >= MAX_ABANDONED_IO
}

/// 发送阶段的结构化错误。
///
/// 超时和其余失败的可恢复性不同：超时说明命令可能根本没送到设备，而普通
/// 失败要么是设备不支持要么是明确的写入错误。调用方据此决定写入结果该按
/// “未确认”还是“已拒绝”上报，不必再去猜错误文案。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SendError {
    Timeout(String),
    Failed(String),
}

impl SendError {
    /// 原始错误文案，保持与旧版本逐字一致。
    pub(crate) fn message(&self) -> &str {
        match self {
            SendError::Timeout(m) | SendError::Failed(m) => m,
        }
    }

    pub(crate) fn timed_out(&self) -> bool {
        matches!(self, SendError::Timeout(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendMethod {
    Interrupt,
    Control,
}

/// 只有提交请求时立即明确“不支持”，才允许换通道重新发送。
#[derive(Debug, PartialEq, Eq)]
enum SendAttemptError {
    Unsupported,
    Failed(SendError),
}

/// 两个发送通道共用一个期限；已挂起或结果未定的请求绝不重发。
fn send_with_fallback<F>(
    fallback: &mut bool,
    strict: bool,
    timeout: Duration,
    mut attempt: F,
) -> Result<(), SendError>
where
    F: FnMut(SendMethod, Instant) -> Result<(), SendAttemptError>,
{
    let deadline = Instant::now() + timeout;
    if Instant::now() >= deadline {
        return Err(SendError::Timeout("发送命令超时".into()));
    }
    let method = if *fallback {
        SendMethod::Control
    } else {
        SendMethod::Interrupt
    };
    match attempt(method, deadline) {
        Ok(()) => Ok(()),
        Err(SendAttemptError::Failed(e)) => Err(e),
        Err(SendAttemptError::Unsupported) if strict || method == SendMethod::Control => {
            Err(SendError::Failed(if strict {
                "发送方式不支持（只读诊断不回退到控制端点发送）".into()
            } else {
                "发送方式不支持".into()
            }))
        }
        Err(SendAttemptError::Unsupported) => {
            *fallback = true;
            crate::log::line(
                "WARN",
                "该设备不支持 WriteFile 写入，已切换到带超时的控制端点发送",
            );
            if Instant::now() >= deadline {
                return Err(SendError::Timeout("发送命令超时".into()));
            }
            match attempt(SendMethod::Control, deadline) {
                Ok(()) => Ok(()),
                Err(SendAttemptError::Failed(e)) => Err(e),
                Err(SendAttemptError::Unsupported) => {
                    Err(SendError::Failed("发送方式不支持".into()))
                }
            }
        }
    }
}

/// 驱动只需要这三件事。
///
/// `timeout` 是上限而不是保证：没有数据时实现可以提前返回 `Ok(None)`，
/// 轮询节奏由调用方掌握。
pub(crate) trait HidTransport: Send {
    fn send(&mut self, report: &[u8]) -> Result<(), SendError>;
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
    // SAFETY: `handle` 由 `OverlappedHid` 持有且在存活期内有效；`HIDD_ATTRIBUTES`
    // 在栈上、先清零并填好 `Size`，`HidD_GetAttributes` 只写入该结构。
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
        // SAFETY: `event` 由 `CreateEventW` 创建并只归本结构所有（不复制），
        // 析构时关闭一次；调用方只在事件已置位或整块被故意泄漏时才会走到这里。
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
        // SAFETY: 同 `PendingRead`：`event` 由本结构独占，析构时关闭一次。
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
    /// 该集合不支持 WriteFile，后续发送走带超时的控制端点。
    fallback_send: bool,
    /// 只读诊断会话：不支持 WriteFile 时直接失败，不切换发送通道。
    strict: bool,
    /// 放弃的挂起 I/O 达到上限后永久停用本句柄，所有新读写直接失败，
    /// 由上层重新打开设备。
    exhausted: bool,
}

impl OverlappedHid {
    pub(crate) fn open(path: &[u16], report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_len, false)
    }

    /// 只读诊断会话沿用严格边界，不自动切换发送通道。
    pub(crate) fn open_strict(path: &[u16], report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_len, true)
    }

    fn with_mode(path: &[u16], report_len: usize, strict: bool) -> Result<Self, String> {
        let p = wide_path(path);
        // 只读诊断会话也需要写请求帧（HID++ 走 WriteFile、雷柏走控制端点），
        // 因此句柄必须保留 GENERIC_WRITE；真机上改成只读打开会让 inspect
        // 直接报“发送命令失败”。只读边界仍由协议层白名单和 strict 通道限制保证。
        // SAFETY: `p` 是带 NUL 结尾的宽路径且在调用期间存活；不传安全属性、
        // 模板或覆盖句柄，返回的有效句柄由 `OverlappedHid` 的 Drop 关闭。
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
            exhausted: false,
        })
    }

    /// 该集合是否已确认不支持 overlapped 读取。
    fn read_unsupported(&self) -> bool {
        self.read_unsupported
    }

    /// 句柄是否已因放弃的 I/O 过多而停用。停用后不再发起任何新读写，
    /// 由上层重建句柄；这些挂起项随 `Drop` 里的最终确认收尾。
    fn exhausted_error(&self) -> Result<(), String> {
        if self.exhausted {
            Err(HANDLE_EXHAUSTED.to_string())
        } else {
            Ok(())
        }
    }

    /// 记录本次放弃后检查总上限；到达上限即停用句柄并留一条日志。
    fn note_abandoned(&mut self) {
        let pending = self.abandoned.len() + self.abandoned_writes.len();
        if !self.exhausted && abandoned_limit_reached(pending) {
            self.exhausted = true;
            crate::log::line(
                "WARN",
                &format!(
                    "放弃的 HID 读写达到上限 {MAX_ABANDONED_IO}，停用当前设备句柄，等待重新打开"
                ),
            );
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
            // SAFETY: `p.event` 是本结构创建并持有的事件句柄，这里只做零等待查询。
            let done = unsafe { WaitForSingleObject(p.event, 0) == 0 };
            if done {
                let mut n = 0u32;
                // SAFETY: 事件已置位说明内核不再访问该 OVERLAPPED；`p.ov` 与 `n`
                // 在调用期间有效，`self.handle` 仍存活。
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
            // SAFETY: `p.event` 是本结构创建并持有的事件句柄，这里只做零等待查询。
            let done = unsafe { WaitForSingleObject(p.event, 0) == 0 };
            if done {
                let mut n = 0u32;
                // SAFETY: 事件已置位说明内核不再访问该 OVERLAPPED；`p.ov` 与 `n`
                // 在调用期间有效，`self.handle` 仍存活。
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
        self.exhausted_error()?;
        let (wait_ms, grace_ms) = split_timeout(timeout);
        // SAFETY: 事件、OVERLAPPED 与读取缓冲都放在堆上的 `PendingRead` 里，发起
        // ReadFile 后直到确认完成或整块移入 `abandoned` 前不会释放；句柄在
        // `OverlappedHid` 存活期间有效。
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
                self.note_abandoned();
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

    /// 从控制端点要一份输入报告，带取消超时。
    ///
    /// 只给“命令通道不回中断 IN 报告、只认 GET_INPUT_REPORT”的设备用。
    /// 单独开句柄调用，避免和主 `ReadFile` 抢同一个输入队列。
    fn control_read(
        &mut self,
        report_id: u8,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, String> {
        self.reap_abandoned();
        let (wait_ms, grace_ms) = split_timeout(timeout);
        self.exhausted_error()?;
        // SAFETY: 与 `read_frame` 相同：事件、OVERLAPPED 和缓冲区都固定在堆上的
        // `PendingRead` 中，确认完成或安全放弃之前不会释放；缓冲区长度与 IOCTL
        // 声明的输入/输出长度一致。
        unsafe {
            let event = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err("创建控制读取事件失败".into());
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
            pending.buf[0] = report_id;
            let mut bytes = 0u32;
            // 输入缓冲必须带报告 ID，长度用实际报告长度（`report_len` 预留了
            // ReadFile 的 ID 前缀字节，控制端点的输出不含该前缀）。传 null
            // 或 33 字节时读命令仍能拿到短应答，但写/提交命令只会收到 30 字节
            // busy 帧，拿不到 0xBA 报告里的写应答，写入会超时误报未确认。
            let buf = pending.buf.as_mut_ptr();
            let len = (self.report_len - 1) as u32;
            let ok = DeviceIoControl(
                self.handle,
                IOCTL_HID_GET_INPUT_REPORT,
                buf as *const c_void,
                len,
                buf as *mut c_void,
                len,
                &mut bytes,
                &mut pending.ov as *mut Overlapped as *mut _,
            );
            if ok != 0 {
                return Ok(Some(control_payload(
                    &pending.buf,
                    report_id,
                    bytes as usize,
                )));
            }
            let code = GetLastError();
            if code != ERROR_IO_PENDING {
                return Err(format!("控制端点读取失败（错误码 {code}）"));
            }
            if WaitForSingleObject(event, wait_ms) == 0 {
                if GetOverlappedResult(self.handle, &mut pending.ov, &mut bytes, 0) == 0 {
                    return Err("控制端点读取完成失败".into());
                }
                return Ok(Some(control_payload(
                    &pending.buf,
                    report_id,
                    bytes as usize,
                )));
            }
            // 和 ReadFile 一样：取消后必须确认 IO 真正结束，缓冲才能释放。
            CancelIo(self.handle);
            if WaitForSingleObject(event, grace_ms) != 0 {
                self.abandoned.push(pending);
                self.note_abandoned();
                return Ok(None);
            }
            if GetOverlappedResult(self.handle, &mut pending.ov, &mut bytes, 0) != 0 {
                return Ok(Some(control_payload(
                    &pending.buf,
                    report_id,
                    bytes as usize,
                )));
            }
            if GetLastError() != ERROR_OPERATION_ABORTED {
                return Err("控制端点读取取消失败".into());
            }
            Ok(None)
        }
    }

    /// 两种发送都固定缓冲与 OVERLAPPED 地址，并沿用同一个总期限。
    fn send_frame(
        &mut self,
        report: &[u8],
        method: SendMethod,
        deadline: Instant,
    ) -> Result<(), SendAttemptError> {
        self.reap_abandoned();
        self.reap_abandoned_writes();
        if self.exhausted {
            return Err(SendAttemptError::Failed(SendError::Failed(
                HANDLE_EXHAUSTED.to_string(),
            )));
        }
        if Instant::now() >= deadline {
            return Err(SendAttemptError::Failed(SendError::Timeout(
                "发送命令超时".into(),
            )));
        }
        // SAFETY: 写入缓冲与 OVERLAPPED 固定在堆上的 `PendingWrite` 中，内核完成
        // 或取消确认之前不会移动或释放；事件句柄归该结构所有并在 Drop 时关闭。
        unsafe {
            let event = CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err(SendAttemptError::Failed(SendError::Failed(
                    "创建写入事件失败".into(),
                )));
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
            // 异步调用不把完成字节数写到栈上；它只在 GetOverlappedResult 时读取。
            let ok = match method {
                SendMethod::Interrupt => WriteFile(
                    self.handle,
                    pending.buf.as_ptr() as *const c_void,
                    pending.buf.len() as u32,
                    std::ptr::null_mut(),
                    &mut pending.ov,
                ),
                SendMethod::Control => DeviceIoControl(
                    self.handle,
                    IOCTL_HID_SET_OUTPUT_REPORT,
                    pending.buf.as_ptr() as *const c_void,
                    pending.buf.len() as u32,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut pending.ov as *mut Overlapped as *mut _,
                ),
            };
            if ok != 0 {
                return Ok(());
            }
            let code = GetLastError();
            if code != ERROR_IO_PENDING {
                if method == SendMethod::Interrupt && unsupported_write(code) {
                    return Err(SendAttemptError::Unsupported);
                }
                return Err(SendAttemptError::Failed(SendError::Failed(
                    "发送命令失败".into(),
                )));
            }
            self.finish_pending_write(pending, deadline)
                .map_err(SendAttemptError::Failed)
        }
    }

    /// 等待已提交的发送；取消后仍未完成时保留缓冲，不能换通道重发。
    fn finish_pending_write(
        &mut self,
        mut pending: Box<PendingWrite>,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let (wait_ms, _) = split_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut written = 0u32;
        // SAFETY: `pending` 的 OVERLAPPED、缓冲和事件在函数返回前一直有效；取消后
        // 若内核仍未完成，会把整个 `pending` 移入 `abandoned_writes` 继续保留。
        unsafe {
            let event = pending.event;
            if WaitForSingleObject(event, wait_ms) == 0 {
                if GetOverlappedResult(self.handle, &mut pending.ov, &mut written, 0) != 0 {
                    return Ok(());
                }
                if GetLastError() != ERROR_IO_INCOMPLETE {
                    return Err(SendError::Failed("发送命令失败".into()));
                }
            }
            // 只取消这一帧；迟到的旧 IO 仍由各自的事件和缓冲独立收尾。
            CancelIoEx(self.handle, &mut pending.ov);
            let grace_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(CANCEL_GRACE_MS as u128) as u32;
            WaitForSingleObject(event, grace_ms);
            if GetOverlappedResult(self.handle, &mut pending.ov, &mut written, 0) == 0 {
                return Err(match GetLastError() {
                    ERROR_IO_INCOMPLETE => {
                        self.abandoned_writes.push(pending);
                        self.note_abandoned();
                        SendError::Timeout("发送命令超时".into())
                    }
                    ERROR_OPERATION_ABORTED => SendError::Timeout("发送命令超时".into()),
                    _ => SendError::Failed("发送命令失败".into()),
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
        // SAFETY: 句柄要到本方法返回后才会在 `Drop` 里关闭；被放弃的 OVERLAPPED
        // 与缓冲区仍由 `self.abandoned*` 持有，直到确认完成或故意 forget。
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

/// 控制探测能用的预算；剩余时间连取消宽限的两倍都不够时返回 `None`。
///
/// 预算不够还硬探，`control_read` 会把全部时间留给取消确认，异步请求
/// 立即被取消，探测必然失败还会点燃 10 秒冷却。留给下一次完整读取。
fn probe_budget(left: Duration) -> Option<Duration> {
    (left >= Duration::from_millis(CONTROL_PROBE_MIN_MS))
        .then(|| left.min(Duration::from_millis(CONTROL_PROBE_MS)))
}

/// 控制端点返回的缓冲区：首字节可能是原样保留的报告 ID，也可能已经被
/// HID 栈剥掉；两种都兼容。
///
/// 只取 `returned` 个字节——缓冲区是预先分配的全长零填充，`IOCTL` 实际
/// 只写了前 `returned` 字节。按缓冲区长裁会把设备返回的短帧补零成一条
/// 完整应答，协议层会把补出来的 0 当成真实配置（例如休眠 = 0），随后
/// 的读-改-写就把没编辑过的字段写坏。短帧保持实际长度交给协议层：由
/// 它按本次请求所需的数据长度判定是否完整，补齐也只能发生在协议层
/// 确认所需字节已经到齐之后。
fn control_payload(buf: &[u8], report_id: u8, returned: usize) -> Vec<u8> {
    let raw = &buf[..returned.min(buf.len())];
    let start = usize::from(raw.first() == Some(&report_id));
    raw[start..].to_vec()
}

/// 把 `ReadFile` 的原始帧归一到协议层的应答格式。
///
/// Rapoo 的应答是 32 字节、状态在首字节；带报告 ID 的集合会让 `ReadFile`
/// 多返回一个 ID 前缀字节。这里只负责剥掉可选的报告 ID 并挡住超长帧；
/// 短帧保持实际长度交给协议层——控制端点只返回实际写出的字节，4 字节
/// 读的完整应答可能就是 8 字节，不能在这里按定长判死。
fn normalize_reply(frame: Vec<u8>, report_id: u8, report_len: usize) -> Option<Vec<u8>> {
    let frame = if frame.len() == report_len + 1 {
        // 只有报告 ID 匹配才是本通道的应答；同集合其它输入报告不能剥掉
        // 首字节后当成协议应答。
        if frame[0] != report_id {
            crate::driver::trace::push_in(&frame, "other-device");
            return None;
        }
        frame[1..].to_vec()
    } else if frame.len() > report_len {
        // 超长帧不可能是本通道的定长应答；保留证据后丢弃。
        crate::driver::trace::push_in(&frame, "malformed");
        return None;
    } else {
        frame
    };
    Some(frame)
}

impl HidTransport for OverlappedHid {
    fn send(&mut self, report: &[u8]) -> Result<(), SendError> {
        let mut fallback = self.fallback_send;
        let result =
            send_with_fallback(&mut fallback, self.strict, SEND_TIMEOUT, |method, until| {
                self.send_frame(report, method, until)
            });
        self.fallback_send = fallback;
        result
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        self.read_frame(timeout)
    }

    fn alive(&self) -> bool {
        !self.exhausted && handle_alive(self.handle)
    }
}

impl Drop for OverlappedHid {
    fn drop(&mut self) {
        self.cancel_pending_for_drop();
        // SAFETY: `handle` 来自 `CreateFileW` 且不是 INVALID_HANDLE_VALUE，由本结构
        // 独占；析构只关闭一次，此后不再使用。
        unsafe { CloseHandle(self.handle) };
    }
}

// SAFETY: 句柄只随驱动在单个采集线程里使用；实现 Send 只是把所有权移进该
// 线程，并不共享并发访问。
unsafe impl Send for OverlappedHid {}

/// Rapoo 使用的查询通道。
///
/// 以前这里直接调 `HidD_GetInputReport`：它是同步 IOCTL，没有超时，
/// 设备卡死时采集线程会永久停在这次调用上，上层所有写入期限、退出预算
/// 和 `link_alive` 都失效。现在优先复用 `OverlappedHid` 的 `ReadFile`
/// 路径；设备只认控制端点时，自动切到带超时的
/// `IOCTL_HID_GET_INPUT_REPORT`，两条路径都不会无限等待。
///
/// 协议层的应答以状态字节开头（见 `docs/protocol.md` §2），而带报告 ID 的
/// 集合会让 `ReadFile` 在输入报告前多放一个 ID 字节。这里统一剥掉前缀，
/// 让两条读取路径交给协议层的都是同一个 32 字节格式。
pub(crate) struct BlockingHid {
    inner: OverlappedHid,
    report_id: u8,
    report_len: usize,
    path: Vec<u16>,
    /// 回退通道单独开一个 overlapped 句柄：不能和主 `ReadFile` 抢同一个
    /// 输入队列，也只在确实需要时才打开。
    control: Option<OverlappedHid>,
    probe: ProbeState,
}

/// 连续超时后的控制端点探测状态。
///
/// 探测必须在中断读取**之前**预留预算：中断读取会吃满传入的时限，
/// 等它超时再探测只剩取消宽限，达不到控制读取需要的最小窗口。
///
/// 只读诊断也走这套：控制端点读取挂在与中断读取同一根截止时间上
/// （`IOCTL_HID_GET_INPUT_REPORT` + overlapped 事件），回退它不会绕过超时。
/// strict 保留诊断边界：读取可切控制端点，发送不自动切换通道。
struct ProbeState {
    /// 已永久切到控制端点，不再读中断端点。
    fallback: bool,
    /// 连续无数据次数，用于提示“可能只支持控制端点”。
    timeouts: u32,
    /// 上一次控制端点探测的时刻；失败后冷却一段时间再试。
    last_probe: Option<Instant>,
    hinted: bool,
}

impl ProbeState {
    fn new(fallback: bool) -> Self {
        Self {
            fallback,
            timeouts: 0,
            last_probe: None,
            hinted: false,
        }
    }

    fn note_timeout(&mut self) {
        self.timeouts = self.timeouts.saturating_add(1);
        if self.timeouts >= 5 && !self.hinted {
            self.hinted = true;
            if self.fallback {
                crate::log::line("WARN", "控制端点连续读取超时；设备可能休眠，保持在线重试");
            } else {
                crate::log::line(
                    "WARN",
                    "连续读取超时；已尝试控制端点探测，设备可能休眠或不支持中断读取",
                );
            }
        }
    }

    /// 达到探测条件时返回本次应预留的探测预算。
    fn due_budget(&self, left: Duration) -> Option<Duration> {
        if self.fallback || self.timeouts < CONTROL_PROBE_AFTER {
            return None;
        }
        if self
            .last_probe
            .is_some_and(|t| t.elapsed() < CONTROL_PROBE_COOLDOWN)
        {
            return None;
        }
        probe_budget(left)
    }
}

/// 中断读取失败：`unsupported` 表示集合本身不支持带超时的读取。
struct ReadError {
    message: String,
    unsupported: bool,
}

/// 一次带自动回退的读取。
///
/// 连续超时后先探测控制端点：成功就永久切换，失败进入冷却。探测与
/// 中断读取共用同一个截止时间，总时长不突破调用方的预算。
fn read_with_fallback<I, C>(
    state: &mut ProbeState,
    report_id: u8,
    report_len: usize,
    timeout: Duration,
    mut interrupt: I,
    mut control: C,
) -> Result<Option<Vec<u8>>, String>
where
    I: FnMut(Duration) -> Result<Option<Vec<u8>>, ReadError>,
    C: FnMut(Duration) -> Result<Option<Vec<u8>>, String>,
{
    let normalize = |frame| normalize_reply(frame, report_id, report_len);
    if state.fallback {
        return match control(timeout) {
            Ok(Some(frame)) => {
                state.timeouts = 0;
                Ok(normalize(frame))
            }
            Ok(None) => {
                state.note_timeout();
                Ok(None)
            }
            Err(e) => Err(e),
        };
    }
    let deadline = Instant::now() + timeout;
    // 先探测：中断读取会把剩余预算全部用掉，等它超时再探就只剩取消宽限。
    if let Some(budget) = state.due_budget(timeout) {
        state.last_probe = Some(Instant::now());
        if let Ok(Some(frame)) = control(budget) {
            if let Some(reply) = normalize(frame) {
                state.fallback = true;
                state.timeouts = 0;
                crate::log::line("WARN", "设备只认控制端点读取，已切换到带超时的回退通道");
                return Ok(Some(reply));
            }
        }
    }
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        match interrupt(left) {
            Ok(Some(frame)) => {
                state.timeouts = 0;
                // 其他输入报告（长度不符）不是协议应答，丢掉后继续等。
                if let Some(reply) = normalize(frame) {
                    return Ok(Some(reply));
                }
            }
            Ok(None) => {
                state.note_timeout();
                return Ok(None);
            }
            Err(e) => {
                if e.unsupported {
                    state.fallback = true;
                    crate::log::line(
                        "WARN",
                        "该设备不支持 overlapped 读取，已切换到带超时的控制端点",
                    );
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    return match control(left) {
                        Ok(Some(frame)) => {
                            state.timeouts = 0;
                            Ok(normalize(frame))
                        }
                        Ok(None) => {
                            state.note_timeout();
                            Ok(None)
                        }
                        Err(e) => Err(e),
                    };
                }
                return Err(e.message);
            }
        }
    }
}

impl BlockingHid {
    pub(crate) fn open(path: &[u16], report_id: u8, report_len: usize) -> Result<Self, String> {
        Self::with_mode(path, report_id, report_len, false)
    }

    /// 只读诊断会话：发送不自动切换到控制端点；
    /// 读取仍允许切到带超时的控制端点回退，两者共用同一个截止时间。
    /// `PERIPHHUB_RAPOO_LEGACY_READ` 是真机排查用的运行期开关，诊断路径
    /// 忽略它。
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
        // 便于真机排查时强制走控制端点，而不是等连续超时后再探测。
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
            control: None,
            probe: ProbeState::new(fallback),
        })
    }
}

// SAFETY: 同 `OverlappedHid`：内部句柄只随驱动在单个采集线程内移动，没有共享访问。
unsafe impl Send for BlockingHid {}

impl HidTransport for BlockingHid {
    fn send(&mut self, report: &[u8]) -> Result<(), SendError> {
        self.inner.send(report)
    }

    fn recv(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        let Self {
            inner,
            report_id,
            report_len,
            path,
            control,
            probe,
        } = self;
        read_with_fallback(
            probe,
            *report_id,
            *report_len,
            timeout,
            |t| {
                inner.recv(t).map_err(|message| ReadError {
                    unsupported: inner.read_unsupported(),
                    message,
                })
            },
            |t| {
                // 第一次需要时才开第二个句柄，避免正常设备多占一个文件对象。
                if control.is_none() {
                    *control = Some(OverlappedHid::open(path, *report_len + 1)?);
                }
                control
                    .as_mut()
                    .expect("control handle just created")
                    .control_read(*report_id, t)
            },
        )
    }

    fn alive(&self) -> bool {
        self.inner.alive() && self.control.as_ref().is_none_or(|c| c.alive())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        abandoned_limit_reached, control_payload, normalize_reply, read_with_fallback,
        send_with_fallback, HidTransport, Overlapped, OverlappedHid, PendingRead, ProbeState,
        ReadError, SendAttemptError, SendError, SendMethod, CONTROL_PROBE_AFTER,
        CONTROL_PROBE_COOLDOWN, CONTROL_PROBE_MS, HANDLE_EXHAUSTED, MAX_ABANDONED_IO,
    };
    use std::time::{Duration, Instant};

    const REPORT_LEN: usize = 32;
    const REPORT_ID: u8 = 0xBA;

    /// 明确不支持才换通道；两次尝试必须共享期限，后续请求直接走控制端点。
    #[test]
    fn unsupported_write_switches_once_with_the_same_deadline() {
        let mut fallback = false;
        let mut calls = Vec::new();
        send_with_fallback(
            &mut fallback,
            false,
            Duration::from_secs(1),
            |method, until| {
                calls.push((method, until));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls.len(), 1, "已成功发送不能重复提交控制请求");
        assert_eq!(calls[0].0, SendMethod::Interrupt);
        assert!(!fallback);

        calls.clear();
        send_with_fallback(
            &mut fallback,
            false,
            Duration::from_secs(1),
            |method, until| {
                calls.push((method, until));
                match method {
                    SendMethod::Interrupt => Err(SendAttemptError::Unsupported),
                    SendMethod::Control => Ok(()),
                }
            },
        )
        .unwrap();
        assert!(fallback);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, calls[1].1, "换通道不能重置发送预算");

        calls.clear();
        send_with_fallback(
            &mut fallback,
            false,
            Duration::from_secs(1),
            |method, until| {
                calls.push((method, until));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, SendMethod::Control);
    }

    /// 超时或普通失败可能已送达，不能再发控制请求造成重复写入。
    #[test]
    fn uncertain_or_failed_write_is_never_replayed() {
        for error in [
            SendError::Timeout("取消未完成".into()),
            SendError::Failed("完成失败".into()),
        ] {
            let mut fallback = false;
            let mut calls = 0;
            let result =
                send_with_fallback(&mut fallback, false, Duration::from_secs(1), |method, _| {
                    calls += 1;
                    assert_eq!(method, SendMethod::Interrupt);
                    Err(SendAttemptError::Failed(error.clone()))
                });
            assert_eq!(result, Err(error));
            assert_eq!(calls, 1);
            assert!(!fallback);
        }
        assert!(!super::unsupported_write(super::ERROR_INVALID_PARAMETER));
        assert!(!super::unsupported_write(super::ERROR_IO_PENDING));
        assert!(super::unsupported_write(super::ERROR_INVALID_FUNCTION));
        assert!(super::unsupported_write(super::ERROR_NOT_SUPPORTED));
    }

    /// 诊断发送仍坚持原通道，不因增加有界回退而扩大诊断访问范围。
    #[test]
    fn strict_send_rejects_the_control_fallback() {
        let mut fallback = false;
        let mut calls = 0;
        let error = send_with_fallback(&mut fallback, true, Duration::from_secs(1), |method, _| {
            calls += 1;
            assert_eq!(method, SendMethod::Interrupt);
            Err(SendAttemptError::Unsupported)
        })
        .unwrap_err();
        assert!(!error.timed_out());
        assert_eq!(calls, 1);
        assert!(!fallback);
    }

    /// 预算耗尽不发包；控制端点失败也只尝试一次，不切回中断端点。
    #[test]
    fn exhausted_budget_and_control_failure_do_not_send_again() {
        let mut fallback = false;
        let result = send_with_fallback(&mut fallback, false, Duration::ZERO, |_, _| {
            panic!("预算耗尽不能提交请求")
        });
        assert!(result.unwrap_err().timed_out());

        fallback = true;
        let mut calls = 0;
        let result =
            send_with_fallback(&mut fallback, false, Duration::from_secs(1), |method, _| {
                calls += 1;
                assert_eq!(method, SendMethod::Control);
                Err(SendAttemptError::Unsupported)
            });
        assert!(result.is_err());
        assert_eq!(calls, 1);
        assert!(fallback);
    }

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

    /// 超长帧不能当成应答；短帧保持原长交给协议层判定完整性。
    #[test]
    fn oversized_frames_are_rejected_and_short_frames_pass() {
        let short = vec![1u8, 0, 0, 0, 2, 0, 1, 0xFF];
        assert_eq!(
            normalize_reply(short.clone(), REPORT_ID, REPORT_LEN),
            Some(short),
            "短帧由协议层按请求长度判定，传输层不补零也不丢弃"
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

    /// 被过滤的超长帧和异报告 ID 帧也要进诊断轨迹，标明处理结果。
    #[test]
    fn rejected_frames_are_traced() {
        crate::driver::trace::begin();
        assert_eq!(
            normalize_reply(vec![0u8; REPORT_LEN + 2], REPORT_ID, REPORT_LEN),
            None
        );
        let mut other = vec![0u8; REPORT_LEN + 1];
        other[0] = 0xBB;
        assert_eq!(normalize_reply(other, REPORT_ID, REPORT_LEN), None);

        let (frames, _) = crate::driver::trace::take();
        let outcomes: Vec<_> = frames.iter().map(|f| f.outcome).collect();
        assert_eq!(outcomes, [Some("malformed"), Some("other-device")]);
    }

    /// 控制端点返回时报告 ID 有时还在首字节、有时已被 HID 栈剥掉；
    /// 两种都要还原成协议层的定长帧。
    #[test]
    fn control_payload_accepts_optional_report_id() {
        let mut raw = vec![0u8; REPORT_LEN + 1];
        raw[0] = REPORT_ID;
        raw[1] = 1;
        raw[2] = 0x7D;
        let reply = control_payload(&raw, REPORT_ID, REPORT_LEN + 1);
        assert_eq!(reply.len(), REPORT_LEN);
        assert_eq!(&reply[..2], &[1, 0x7D]);

        let mut raw = vec![0u8; REPORT_LEN];
        raw[0] = 1;
        raw[1] = 0x7D;
        let reply = control_payload(&raw, REPORT_ID, REPORT_LEN);
        assert_eq!(reply.len(), REPORT_LEN);
        assert_eq!(&reply[..2], &[1, 0x7D]);
    }

    /// 缓冲区的尾部是预先分配的零；设备只写了前几个字节时必须按实际长度
    /// 截取。补齐只能发生在协议层确认本次请求所需字节到齐之后，传输层
    /// 不能把补出来的 0 当成真实配置。
    #[test]
    fn short_control_reply_keeps_its_actual_length() {
        let mut raw = vec![0u8; REPORT_LEN + 1];
        raw[..6].copy_from_slice(&[REPORT_ID, 1, 0x7D, 0xAA, 0xBB, 0xCC]);
        let reply = control_payload(&raw, REPORT_ID, 6);
        assert_eq!(reply, [1, 0x7D, 0xAA, 0xBB, 0xCC], "短帧必须保持实际长度");
        assert_eq!(
            normalize_reply(reply.clone(), REPORT_ID, REPORT_LEN),
            Some(reply),
            "传输层不做协议长度判定，交给 Rapoo 按本次请求长度校验"
        );
    }

    /// 不带报告 ID 又填满整条缓冲区的帧：首字节不是本通道的报告 ID，
    /// 说明是同集合的其它输入报告。以前这里会被截断成一条完整帧交给协议层，
    /// 现在按原长交给 `normalize_reply` 判掉。
    #[test]
    fn oversized_control_reply_without_report_id_is_dropped() {
        crate::driver::trace::begin();
        let mut raw = vec![0u8; REPORT_LEN + 1];
        raw[..3].copy_from_slice(&[1, 0x7D, 0xAA]);
        let reply = control_payload(&raw, REPORT_ID, REPORT_LEN + 1);
        assert_eq!(reply.len(), REPORT_LEN + 1, "超长帧不能截断");
        assert_eq!(normalize_reply(reply, REPORT_ID, REPORT_LEN), None);
        let (frames, _) = crate::driver::trace::take();
        assert_eq!(frames[0].outcome, Some("other-device"));
    }

    /// 总超时按“等待数据 + 取消确认”拆分，绝不超出调用方的预算。
    #[test]
    fn timeout_budget_includes_cancel_grace() {
        let split = |ms| super::split_timeout(std::time::Duration::from_millis(ms));
        assert_eq!(split(400), (350, 50));
        assert_eq!(split(30), (0, 30), "短超时必须全部留给取消确认");
        assert_eq!(split(0), (0, 0));
    }

    /// 探测必须给真实等待留出空间：预算只够取消宽限时跳过探测，
    /// 不能发出一个必然被立即取消的请求并点燃冷却。
    #[test]
    fn probe_skipped_when_budget_covers_only_cancel_grace() {
        let budget = |ms| super::probe_budget(std::time::Duration::from_millis(ms));
        assert_eq!(budget(99), None);
        assert_eq!(budget(100), Some(std::time::Duration::from_millis(100)));
        assert_eq!(budget(450), Some(std::time::Duration::from_millis(150)));
    }

    fn probe_state(timeouts: u32) -> ProbeState {
        ProbeState {
            fallback: false,
            timeouts,
            last_probe: None,
            hinted: true,
        }
    }

    /// 连续超时后必须在中断读取**之前**探测：中断读取会吃满预算，等它
    /// 超时再探只剩取消宽限，自动回退永远不会触发。探测成功后永久切换。
    #[test]
    fn consecutive_timeouts_probe_before_interrupt_and_switch() {
        let mut state = probe_state(0);
        for _ in 0..CONTROL_PROBE_AFTER {
            let reply = read_with_fallback(
                &mut state,
                REPORT_ID,
                REPORT_LEN,
                Duration::from_millis(450),
                |_| Ok(None),
                |_| panic!("未达连续超时阈值不应探测"),
            )
            .unwrap();
            assert_eq!(reply, None);
        }
        assert_eq!(state.timeouts, CONTROL_PROBE_AFTER);

        let frame = vec![0u8; REPORT_LEN];
        let mut probe_budget = None;
        let mut interrupt_budget = None;
        let reply = read_with_fallback(
            &mut state,
            REPORT_ID,
            REPORT_LEN,
            Duration::from_millis(450),
            |t| {
                interrupt_budget = Some(t);
                Ok(None)
            },
            |t| {
                probe_budget = Some(t);
                Ok(Some(frame.clone()))
            },
        )
        .unwrap();
        assert_eq!(reply, Some(frame));
        assert_eq!(probe_budget, Some(Duration::from_millis(CONTROL_PROBE_MS)));
        assert!(interrupt_budget.is_none(), "探测成功后不应再读中断端点");
        assert!(state.fallback, "探测成功后应永久切换");
        assert_eq!(state.timeouts, 0);

        let reply = read_with_fallback(
            &mut state,
            REPORT_ID,
            REPORT_LEN,
            Duration::from_millis(450),
            |_| panic!("切换后不应再读中断端点"),
            |_| Ok(None),
        )
        .unwrap();
        assert_eq!(reply, None);
    }

    /// 探测失败进入冷却：冷却期内不能反复探测，结束后才重试；中断读取
    /// 拿到的是扣除探测时间后的剩余预算。
    #[test]
    fn failed_probe_cools_down_before_retry() {
        let mut state = probe_state(CONTROL_PROBE_AFTER);
        let mut probes = 0;
        let interrupt_budget = std::cell::Cell::new(None);
        let run = |state: &mut ProbeState, probes: &mut u32| {
            read_with_fallback(
                state,
                REPORT_ID,
                REPORT_LEN,
                Duration::from_millis(450),
                |t| {
                    interrupt_budget.set(Some(t));
                    Ok(None)
                },
                |_| {
                    *probes += 1;
                    Ok(None)
                },
            )
            .unwrap()
        };
        assert_eq!(run(&mut state, &mut probes), None);
        assert_eq!(probes, 1, "达到阈值后应探测一次");
        assert!(
            interrupt_budget.get().unwrap() <= Duration::from_millis(450),
            "探测与中断读取必须共享同一个截止时间"
        );
        assert_eq!(run(&mut state, &mut probes), None);
        assert_eq!(probes, 1, "冷却期内不能反复探测");

        state.last_probe = Some(Instant::now() - CONTROL_PROBE_COOLDOWN - Duration::from_millis(1));
        assert_eq!(run(&mut state, &mut probes), None);
        assert_eq!(probes, 2, "冷却结束后应再次探测");
    }

    /// 集合明确不支持 overlapped 读取时立即切换，不需要等连续超时。
    #[test]
    fn unsupported_interrupt_read_switches_immediately() {
        let mut state = probe_state(0);
        let frame = vec![0u8; REPORT_LEN];
        let reply = read_with_fallback(
            &mut state,
            REPORT_ID,
            REPORT_LEN,
            Duration::from_millis(450),
            |_| {
                Err(ReadError {
                    message: "不支持".into(),
                    unsupported: true,
                })
            },
            |_| Ok(Some(frame.clone())),
        )
        .unwrap();
        assert_eq!(reply, Some(frame));
        assert!(state.fallback);
    }

    fn fake_pending_read() -> Box<PendingRead> {
        // 只为验证计数与停用判定：空事件不会参与真实的等待/关闭。
        Box::new(PendingRead {
            ov: Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            },
            buf: vec![0u8; REPORT_LEN],
            event: std::ptr::null_mut(),
        })
    }

    /// 放弃的读写达到上限后停用句柄：`alive()` 变假交给上层重建，新读写不再
    /// 发起也不再累积，统一返回可读的停用原因。
    #[test]
    fn abandoned_io_limit_disables_the_handle() {
        assert!(!abandoned_limit_reached(0));
        assert!(!abandoned_limit_reached(MAX_ABANDONED_IO - 1));
        assert!(abandoned_limit_reached(MAX_ABANDONED_IO));

        let mut hid = OverlappedHid {
            handle: std::ptr::null_mut(),
            report_len: REPORT_LEN,
            abandoned: Vec::new(),
            abandoned_writes: Vec::new(),
            read_unsupported: false,
            fallback_send: false,
            strict: true,
            exhausted: false,
        };
        for _ in 0..MAX_ABANDONED_IO - 1 {
            hid.abandoned.push(fake_pending_read());
        }
        hid.note_abandoned();
        assert!(!hid.exhausted, "未到上限不能提前停用");
        hid.abandoned.push(fake_pending_read());
        hid.note_abandoned();
        assert!(hid.exhausted);
        assert!(!hid.alive(), "停用句柄必须报告失活，让上层重建");
        assert_eq!(
            hid.recv(Duration::from_millis(5)).unwrap_err(),
            HANDLE_EXHAUSTED
        );
        match hid.send(&[1u8; REPORT_LEN]) {
            Err(SendError::Failed(message)) => assert_eq!(message, HANDLE_EXHAUSTED),
            other => panic!("停用句柄不能发送：{other:?}"),
        }
        assert_eq!(
            hid.abandoned.len(),
            MAX_ABANDONED_IO,
            "停用后读写被拒绝，不应继续累积挂起项"
        );
    }

    /// 读与写共用同一份停用预算，任一列表累积都不能绕开上限。
    #[test]
    fn abandoned_writes_share_the_same_limit() {
        let mut hid = OverlappedHid {
            handle: std::ptr::null_mut(),
            report_len: REPORT_LEN,
            abandoned: Vec::new(),
            abandoned_writes: Vec::new(),
            read_unsupported: false,
            fallback_send: false,
            strict: false,
            exhausted: false,
        };
        for _ in 0..MAX_ABANDONED_IO - 1 {
            hid.abandoned.push(fake_pending_read());
        }
        // 写入列表里已有项说明之前就有挂起写；总数到上限即停用。
        hid.abandoned_writes.push(Box::new(super::PendingWrite {
            ov: Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: std::ptr::null_mut(),
            },
            buf: vec![0u8; REPORT_LEN],
            event: std::ptr::null_mut(),
        }));
        hid.note_abandoned();
        assert!(hid.exhausted);
        assert!(!HidTransport::alive(&hid));
    }
}
