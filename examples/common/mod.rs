//! 开发探针共用的 overlapped HID I/O。
//!
//! `CancelIo` 只是请求取消，内核仍可能稍后完成并写入缓冲区、OVERLAPPED
//! 和事件。这里每次请求单独分配并在取消后等待完成确认；等不到就故意
//! 泄漏这一小块堆内存，绝不释放内核可能还在写的地址。

#![allow(dead_code)]
// 一次性硬件探针：直接拼 Win32 HID 调用，不进入产品路径；不逐块补 SAFETY 注释。
#![allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

const ERROR_IO_PENDING: u32 = 997;
const ERROR_OPERATION_ABORTED: u32 = 995;
/// 取消后留给内核完成回调的宽限。等不到就放弃请求并泄漏缓冲。
const CANCEL_GRACE_MS: u32 = 50;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: HANDLE,
}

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

/// 一次读写请求独占的事件、缓冲与 OVERLAPPED。
struct Pending {
    ov: Overlapped,
    buf: Vec<u8>,
    ev: HANDLE,
}

impl Pending {
    fn new(len: usize) -> Result<Box<Self>, String> {
        let ev = unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return Err("创建 I/O 事件失败".into());
        }
        Ok(Box::new(Self {
            ov: Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                h_event: ev,
            },
            buf: vec![0u8; len],
            ev,
        }))
    }

    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.ev, ms) == 0 }
    }

    /// 事件已置位后取结果；取消返回 `None`，其它失败向上报。
    fn read_result(&mut self, handle: HANDLE) -> Result<Option<Vec<u8>>, String> {
        let mut n = 0u32;
        if unsafe { GetOverlappedResult(handle, &mut self.ov as *mut _, &mut n, 0) } != 0 {
            let n = (n as usize).min(self.buf.len());
            return Ok(Some(self.buf[..n].to_vec()));
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_OPERATION_ABORTED {
            Ok(None)
        } else {
            Err(format!("读取应答失败（错误码 {code}）"))
        }
    }

    fn write_result(&mut self, handle: HANDLE) -> Result<Write, String> {
        let mut n = 0u32;
        if unsafe { GetOverlappedResult(handle, &mut self.ov as *mut _, &mut n, 0) } != 0 {
            return Ok(Write::Done);
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_OPERATION_ABORTED {
            Ok(Write::Aborted)
        } else {
            Err(format!("写入应答失败（错误码 {code}）"))
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.ev) };
    }
}

/// 把总超时拆成“等待完成”和“取消确认”两段，总时长不超出调用方预算。
fn split_timeout(timeout: Duration) -> (u32, u32) {
    let total = timeout.as_millis().min(u32::MAX as u128) as u32;
    let grace = total.min(CANCEL_GRACE_MS);
    (total.saturating_sub(grace), grace)
}

/// 一次带超时的 overlapped 读取。`None` 表示超时或取消已确认。
pub fn read(handle: HANDLE, len: usize, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
    let (wait_ms, grace_ms) = split_timeout(timeout);
    let mut pending = Pending::new(len)?;
    let mut read = 0u32;
    let ok = unsafe {
        ReadFile(
            handle,
            pending.buf.as_mut_ptr() as *mut c_void,
            len as u32,
            &mut read,
            &mut pending.ov,
        )
    };
    if ok != 0 {
        let n = (read as usize).min(pending.buf.len());
        return Ok(Some(pending.buf[..n].to_vec()));
    }
    let code = unsafe { GetLastError() };
    if code != ERROR_IO_PENDING {
        return Err(format!("读取失败（错误码 {code}）"));
    }
    if pending.wait(wait_ms) {
        return pending.read_result(handle);
    }
    unsafe { CancelIo(handle) };
    if pending.wait(grace_ms) {
        return pending.read_result(handle);
    }
    // 内核仍持有 OVERLAPPED：泄漏缓冲和事件，避免稍后写回已释放内存。
    std::mem::forget(pending);
    Ok(None)
}

/// 一次 overlapped 写入的结果。
pub enum Write {
    /// 已完成。
    Done,
    /// 取消已确认，设备没有收到这次写入，可以安全回退。
    Aborted,
    /// 取消未确认：写入可能稍后生效，不能立即重试。
    Unknown,
}

/// 一次带超时的 overlapped 写入。
pub fn write(handle: HANDLE, data: &[u8], timeout: Duration) -> Result<Write, String> {
    let (wait_ms, grace_ms) = split_timeout(timeout);
    let mut pending = Pending::new(data.len())?;
    pending.buf.copy_from_slice(data);
    let mut written = 0u32;
    let ok = unsafe {
        WriteFile(
            handle,
            pending.buf.as_ptr() as *const c_void,
            pending.buf.len() as u32,
            &mut written,
            &mut pending.ov,
        )
    };
    if ok != 0 {
        return Ok(Write::Done);
    }
    let code = unsafe { GetLastError() };
    if code != ERROR_IO_PENDING {
        return Err(format!("写入失败（错误码 {code}）"));
    }
    if pending.wait(wait_ms) {
        return pending.write_result(handle);
    }
    unsafe { CancelIo(handle) };
    if pending.wait(grace_ms) {
        return pending.write_result(handle);
    }
    // 同读取：写入可能仍在途，保留缓冲直到内核完成。
    std::mem::forget(pending);
    Ok(Write::Unknown)
}
