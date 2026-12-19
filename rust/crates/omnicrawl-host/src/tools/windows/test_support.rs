//! 测试用真实窗口：注册窗口类、建窗、跑消息泵，并按句柄收集收到的消息。
//!
//! 为什么要真窗口：`PostMessage` 的成败取决于目标线程是否真的在泵消息、
//! 窗口过程是否接受这个消息。用假句柄或 mock 只能验证「我们把参数拼对了」，
//! 验证不了「消息真的进了队列」，而后台输入的核心承诺正是后者。
//!
//! 只在 `cfg(test)` 下编译，不进产物。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use super::ffi;

/// 一个测试窗口收到的消息：`(message, lparam, wparam)`。
pub type Received = Arc<Mutex<Vec<(u32, isize, usize)>>>;

/// 句柄 → 收件箱。窗口过程是 C 回调，拿不到 `self`，只能按句柄回查。
///
/// 用全局表而不是每窗口一个静态：测试并行跑时两个窗口的消息不能混在一起。
static INBOXES: OnceLock<Mutex<HashMap<isize, Received>>> = OnceLock::new();

fn inboxes() -> &'static Mutex<HashMap<isize, Received>> {
    INBOXES.get_or_init(|| Mutex::new(HashMap::new()))
}

unsafe extern "system" fn record_proc(
    hwnd: ffi::Hwnd,
    message: u32,
    wparam: ffi::Wparam,
    lparam: ffi::Lparam,
) -> ffi::Lresult {
    // 鼠标移动的噪声太多，只记录按下/抬起、滚轮与字符。
    if message != ffi::WM_MOUSEMOVE {
        let sink = inboxes()
            .lock()
            .ok()
            .and_then(|map| map.get(&(hwnd as isize)).cloned());
        if let Some(sink) = sink {
            if let Ok(mut items) = sink.lock() {
                items.push((message, lparam, wparam));
            }
        }
    }
    unsafe { ffi::DefWindowProcW(hwnd, message, wparam, lparam) }
}

/// 活着的测试窗口；`Drop` 时发 `WM_CLOSE` 关窗并等消息泵退出。
pub struct TestWindow {
    pub handle: isize,
    received: Received,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestWindow {
    /// 建一个不可见窗口并开始泵消息。类名要唯一：重复注册同一个类会失败。
    pub fn spawn(class: &'static str) -> Self {
        Self::with_dpi(class, true)
    }
    pub fn with_dpi(class: &'static str, aware: bool) -> Self {
        let received: Received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        let (sender, receiver) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _dpi = aware.then(ffi::DpiGuard::enter);
            let class_name: Vec<u16> = format!("{class}\0").encode_utf16().collect();
            let instance = unsafe { ffi::GetModuleHandleW(std::ptr::null()) };
            let class = ffi::WndClassW {
                style: 0,
                wnd_proc: Some(record_proc),
                cls_extra: 0,
                wnd_extra: 0,
                instance,
                icon: std::ptr::null_mut(),
                cursor: std::ptr::null_mut(),
                background: std::ptr::null_mut(),
                menu_name: std::ptr::null(),
                class_name: class_name.as_ptr(),
            };
            unsafe { ffi::RegisterClassW(&class) };
            let hwnd = unsafe {
                ffi::CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    std::ptr::null(),
                    ffi::WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    400,
                    300,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null_mut(),
                )
            };
            assert!(!hwnd.is_null(), "创建测试窗口失败");
            inboxes()
                .lock()
                .expect("收件箱锁")
                .insert(hwnd as isize, sink);
            sender.send(hwnd as isize).expect("回传句柄");
            let mut message = ffi::Msg::default();
            while unsafe { ffi::GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
                unsafe {
                    ffi::TranslateMessage(&message);
                    ffi::DispatchMessageW(&message);
                }
            }
            unsafe { ffi::DestroyWindow(hwnd) };
            inboxes().lock().expect("收件箱锁").remove(&(hwnd as isize));
        });

        let handle = receiver.recv().expect("测试窗口句柄");
        Self {
            handle,
            received,
            thread: Some(thread),
        }
    }

    /// 到目前为止收到的全部消息（拷贝一份，避免持锁断言）。
    pub fn messages(&self) -> Vec<(u32, isize, usize)> {
        self.received.lock().expect("收件箱锁").clone()
    }

    /// 某类消息的条数。
    pub fn count(&self, message: u32) -> usize {
        self.messages()
            .iter()
            .filter(|(kind, _, _)| *kind == message)
            .count()
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // 直接投 `WM_QUIT`：`WM_CLOSE` 被 `DefWindowProc` 处理掉后不会退出消息循环。
        unsafe { ffi::PostMessageW(self.handle as ffi::Hwnd, ffi::WM_QUIT, 0, 0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
