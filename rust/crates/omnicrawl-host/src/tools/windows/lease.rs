//! 桌面执行租约：同一会话里只允许一段后台脚本操作桌面。
//!
//! 工具是跨进程执行的（`run_in_subprocess`），两个子进程同时点同一个窗口时，
//! 坐标会互相错位、校验也会互相污染。用会话级命名互斥量把「取帧 + 动作 + 校验」
//! 整段串起来：后来者排队，超时则明确回报，而不是硬闯。
//!
//! 用 `Local\` 而不是 `Global\`：桌面本来就是会话级资源，跨会话操作也不被允许，
//! 而且 `Global\` 需要额外的创建全局对象权限。

use std::time::Instant;

use super::super::error::ToolError;
use super::ffi;

const LEASE_NAME: &str = "Local\\omnicrawl.desktop.lease";

/// 一个已持有的租约；`Drop` 时释放并关闭句柄。
pub struct DesktopLease {
    handle: ffi::Handle,
}

impl DesktopLease {
    /// 在 `timeout_ms` 内等租约。超时不是错误状态的泄漏：调用方据此告诉模型
    /// 「另一段脚本在跑」，让它稍后重试。
    pub fn acquire(timeout_ms: u32) -> Result<Self, ToolError> {
        let name: Vec<u16> = LEASE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { ffi::CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(super::args::last_error("创建桌面租约失败"));
        }
        let started = Instant::now();
        let wait = unsafe { ffi::WaitForSingleObject(handle, timeout_ms) };
        match wait {
            ffi::WAIT_OBJECT_0 | ffi::WAIT_ABANDONED => Ok(Self { handle }),
            ffi::WAIT_TIMEOUT => {
                unsafe { ffi::CloseHandle(handle) };
                Err(ToolError::new(format!(
                    "另一段桌面脚本正在执行，等待 {} ms 仍未取得桌面租约（waiting_for_lease）：请稍后重试，或把脚本拆小。",
                    started.elapsed().as_millis()
                )))
            }
            _ => {
                let error = super::args::last_error("等待桌面租约失败");
                unsafe { ffi::CloseHandle(handle) };
                Err(error)
            }
        }
    }
}

impl Drop for DesktopLease {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                ffi::ReleaseMutex(self.handle);
                ffi::CloseHandle(self.handle);
            }
        }
    }
}

/// 后台脚本的默认等待：一段 50 步脚本通常 2 秒内跑完，留一点余量。
pub const DEFAULT_LEASE_TIMEOUT_MS: u32 = 2_000;
