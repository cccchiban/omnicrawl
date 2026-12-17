//! 启动期的三件事：输出去哪、是不是第二个实例、窗口怎么真正出现。
//!
//! 1. **输出通道**：发布构建是 GUI 子系统，双击不该弹控制台。但内核与 api 一直在
//!    `println!` / `eprintln!`，没有控制台时这些句柄是无效的，打印会直接 panic。
//!    所以 GUI 启动把 stdout/stderr 接到 `%LOCALAPPDATA%\OmniCrawl\logs\console.log`；
//!    反过来，`--probe`、`--snapshot` 这类命令行用法要接管父进程的控制台，
//!    否则在 PowerShell 里跑什么都看不见。
//! 2. **单实例**：已经是第二个进程就把它叫醒、退出。托盘里那个实例才是「应用」，
//!    用户再双击一次不该多开一份内核、多占一份配置。
//! 3. **首帧显示**：cpui 的窗口是「先以隐藏状态创建，画完首帧再显示」——macOS 能在隐藏
//!    状态下出图，Windows 不会：隐藏窗口收不到 `WM_PAINT`，首帧永远不来，窗口也就永远
//!    不出现，双击之后只剩控制台。这里挂一只一次性看门狗，把窗口显式显示出来（必要时先
//!    挪到屏幕外再显示）。窗口一显示，cpui 自己的首帧与显隐逻辑照旧接管。

/// 准备本进程的标准输出。
///
/// `cli` 为真：接管父进程的控制台（从 PowerShell / cmd 里跑自检时要用）。
/// `cli` 为假：不建控制台，把 stdout/stderr 落到日志文件。
pub fn prepare_output(cli: bool) {
    #[cfg(windows)]
    {
        if cli {
            imp::attach_parent_console();
        } else {
            imp::redirect_output(&crate::log::dir().join("console.log"));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cli;
    }
}

/// 已经有一个实例在跑吗？必须在 [`prepare_output`] 之后、动手干活之前问。
pub fn already_running() -> bool {
    #[cfg(windows)]
    {
        imp::already_running()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 放掉本进程占着的单实例互斥体。
///
/// 只给「即将提权重启自己」用：管理员实例马上要起来接替本进程，互斥体若还占着，
/// 新实例会在 `already_running` 这一步把自己当成重复实例直接退出。
pub fn release_instance_lock() {
    #[cfg(windows)]
    {
        imp::release_instance_lock();
    }
}

/// 把已有实例的窗口叫到前面（它可能正藏在托盘里）。
pub fn focus_existing(title: &'static str) {
    #[cfg(windows)]
    {
        imp::focus_existing(title)
    }
    #[cfg(not(windows))]
    {
        let _ = title;
    }
}

/// 建窗前的最后一道闸：桌面上已经有同名窗口就只唤醒它，不再建新的。
///
/// 互斥体只覆盖 `Local\` 命名空间，而且 `CreateMutexW` 在跨完整性级别（管理员启动
/// 一份、普通权限再启动一份）时会直接失败；那时 [`already_running`] 只能当成「我是
/// 第一个」，于是第二个窗口照样建出来——这就是「窗口自己叠出好几个」的来源。
/// 这里不看互斥体，直接按标题找窗口：找到就把别人的窗口叫出来，自己退出。
///
/// 返回 `true` 表示可以建窗；`false` 表示已经有窗口了，调用方应当收尾退出。
pub fn claim_window(title: &'static str) -> bool {
    #[cfg(windows)]
    {
        match imp::foreign_window(title) {
            Some(pid) => {
                crate::log::line(&format!("已有同名窗口（pid {pid}），唤醒它并退出：{title}"));
                imp::focus_existing(title);
                false
            }
            None => true,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = title;
        true
    }
}

/// 挂看门狗：等标题为 `title` 的窗口建出来，把它显示出来。
///
/// `hidden_start` 对应 `--minimized`（开机自启）：先把窗口挪到屏幕外再显示，让首帧能画，
/// 界面自己会把它藏回托盘，藏好之后再把位置放回屏幕内，避免开机时闪一下。
pub fn arm_window(title: &'static str, hidden_start: bool) {
    #[cfg(windows)]
    {
        imp::arm_window(title, hidden_start);
    }
    #[cfg(not(windows))]
    {
        let _ = (title, hidden_start);
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::fs::OpenOptions;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, RECT};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, SetConsoleOutputCP, SetStdHandle, ATTACH_PARENT_PROCESS,
        STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible, SetForegroundWindow, SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SWP_SHOWWINDOW,
    };

    /// 单实例的命名互斥体：`Local\` 前缀表示「按登录会话」，多个用户各跑一份互不干扰。
    const INSTANCE_MUTEX: &str = "Local\\OmniCrawlDesktop.SingleInstance";

    /// 互斥体句柄：活到进程结束（中途释放会让第二个实例误以为没人在跑）。
    static INSTANCE: AtomicIsize = AtomicIsize::new(0);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 把标准输出接到父进程的控制台。
    ///
    /// GUI 子系统程序自己在 cmd / PowerShell 里启动时并不带控制台，`AttachConsole` 是
    /// 官方给的做法；接上之后要把 stdout/stderr 换成 `CONOUT$`，否则句柄仍是空的。
    /// 但如果调用方已经把 stdout 接成了管道或文件（`$out = app.exe --probe`、`> log.txt`），
    /// 那个句柄是有效的，必须原样留着，否则重定向就白写了。
    pub fn attach_parent_console() {
        unsafe {
            if !GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
                return;
            }
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                // 宿主没有控制台（例如被资源管理器直接拉起）：退回日志文件，别 panic。
                redirect_output(&crate::log::dir().join("console.log"));
                return;
            }
            // 中文输出要 UTF-8：Rust 写的是 UTF-8 字节，控制台默认代码页会花屏。
            SetConsoleOutputCP(65001);
            if let Ok(console) = OpenOptions::new().read(true).write(true).open("CONOUT$") {
                let handle = console.as_raw_handle() as *mut c_void;
                SetStdHandle(STD_OUTPUT_HANDLE, handle);
                SetStdHandle(STD_ERROR_HANDLE, handle);
                // 句柄要一直有效：交出去之后不关。
                std::mem::forget(console);
            }
        }
    }

    /// 把标准输出接到一个日志文件（追加写）。建不出文件就什么都不做。
    pub fn redirect_output(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(file) = OpenOptions::new().create(true).append(true).open(path) else {
            return;
        };
        unsafe {
            let handle = file.as_raw_handle() as *mut c_void;
            SetStdHandle(STD_OUTPUT_HANDLE, handle);
            SetStdHandle(STD_ERROR_HANDLE, handle);
        }
        std::mem::forget(file);
    }

    /// 拿一次互斥体；返回「是否已经有实例在跑」。
    pub fn already_running() -> bool {
        if INSTANCE.load(Ordering::Relaxed) != 0 {
            return false;
        }
        let name = wide(INSTANCE_MUTEX);
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            // 建不出互斥体（跨权限级别最常见）：当成第一个实例，宁可多开也别打不开。
            // 建窗前面还有 `claim_window` 兜着，按标题也能把重复的窗口挡住。
            crate::log::line(&format!(
                "互斥体建不出来（{:?}），改按窗口标题判重",
                unsafe { GetLastError() }
            ));
            return false;
        }
        INSTANCE.store(handle as isize, Ordering::Relaxed);
        unsafe { GetLastError() == ERROR_ALREADY_EXISTS }
    }

    /// 关闭并清零单实例互斥体句柄（见上层 `release_instance_lock`）。
    pub fn release_instance_lock() {
        let previous = INSTANCE.swap(0, Ordering::Relaxed);
        if previous != 0 {
            // SAFETY: previous 是 `CreateMutexW` 交出的合法句柄，只在这里归还一次。
            unsafe { windows_sys::Win32::Foundation::CloseHandle(previous as *mut c_void) };
        }
    }

    /// 桌面上有没有「别人」的、标题为 `title` 的窗口；有就返回它的 pid。
    ///
    /// 只看标题不看可见性：藏进托盘的窗口也要算，否则再启动一次又会多开一个。
    pub fn foreign_window(title: &'static str) -> Option<u32> {
        struct Search {
            title: &'static str,
            me: u32,
            found: u32,
        }

        unsafe extern "system" fn callback(window: HWND, lparam: LPARAM) -> BOOL {
            let search = &mut *(lparam as *mut Search);
            let mut pid = 0_u32;
            GetWindowThreadProcessId(window, &mut pid);
            if pid == search.me || pid == 0 {
                return 1;
            }
            let length = GetWindowTextLengthW(window);
            if length <= 0 {
                return 1;
            }
            let mut buffer = vec![0_u16; length as usize + 1];
            let written = GetWindowTextW(window, buffer.as_mut_ptr(), buffer.len() as i32);
            if written <= 0 {
                return 1;
            }
            if String::from_utf16_lossy(&buffer[..written as usize]) == search.title {
                search.found = pid;
                return 0;
            }
            1
        }

        let mut search = Search {
            title,
            me: std::process::id(),
            found: 0,
        };
        unsafe {
            EnumWindows(Some(callback), &mut search as *mut Search as LPARAM);
        }
        (search.found != 0).then_some(search.found)
    }

    /// 把已有的窗口叫出来。
    pub fn focus_existing(title: &'static str) {
        let Some(window) = find_window(title, None) else {
            return;
        };
        unsafe {
            // 走 `SetWindowPos` 而不是 `ShowWindow`：后者对别的线程的窗口不一定生效。
            SetWindowPos(
                window,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            SetForegroundWindow(window);
        }
    }

    /// 看门狗线程：最多等 15 秒，窗口建出来就显示。
    pub fn arm_window(title: &'static str, hidden_start: bool) {
        let waiter = thread::Builder::new()
            .name("omnicrawl-window-boot".to_string())
            .spawn(move || {
                let pid = std::process::id();
                let mut window = None;
                for _ in 0..600 {
                    if let Some(found) = find_window(title, Some(pid)) {
                        window = Some(found);
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                let Some(window) = window else {
                    return;
                };
                // 先摘掉系统标题栏再显示：cpui 的窗口按「有标题栏」建出来，
                // 蓝条一旦亮过再消失会看到一次跳变。
                crate::chrome::adopt(window as isize);
                // 已经显示过（cpui 自己画完首帧了）就不用管。
                if unsafe { IsWindowVisible(window) } != 0 {
                    return;
                }
                if hidden_start {
                    show_offscreen_then_restore(window);
                } else {
                    unsafe {
                        SetWindowPos(
                            window,
                            null_mut(),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOSIZE
                                | SWP_NOMOVE
                                | SWP_NOZORDER
                                | SWP_NOACTIVATE
                                | SWP_SHOWWINDOW,
                        );
                    }
                }
            });
        let _ = waiter;
    }

    /// 自启实例的显示：挪到屏幕外 → 显示（拿到首帧）→ 等界面藏回托盘 → 位置放回来。
    fn show_offscreen_then_restore(window: HWND) {
        let mut rect = RECT::default();
        unsafe {
            if GetWindowRect(window, &mut rect) == 0 {
                return;
            }
            // -32000 是 Windows 自己的「最小化位置」，多屏也不会真的露出来。
            SetWindowPos(
                window,
                null_mut(),
                -32000,
                -32000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        // 首帧画完界面会按 `hide_after_tray` 把自己藏起来；等它藏好（最多 5 秒）。
        for _ in 0..100 {
            thread::sleep(Duration::from_millis(50));
            if unsafe { IsWindowVisible(window) } == 0 {
                break;
            }
        }
        unsafe {
            SetWindowPos(
                window,
                null_mut(),
                rect.left,
                rect.top,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// 按标题找窗口；`pid` 为 `None` 时不限进程（找别的实例）。
    fn find_window(title: &'static str, pid: Option<u32>) -> Option<HWND> {
        struct Search {
            pid: Option<u32>,
            title: &'static str,
            found: HWND,
        }

        unsafe extern "system" fn callback(window: HWND, lparam: LPARAM) -> BOOL {
            let search = &mut *(lparam as *mut Search);
            if let Some(wanted) = search.pid {
                let mut actual = 0_u32;
                GetWindowThreadProcessId(window, &mut actual);
                if actual != wanted {
                    return 1;
                }
            }
            let length = GetWindowTextLengthW(window);
            if length <= 0 {
                return 1;
            }
            let mut buffer = vec![0_u16; length as usize + 1];
            let written = GetWindowTextW(window, buffer.as_mut_ptr(), buffer.len() as i32);
            if written <= 0 {
                return 1;
            }
            if String::from_utf16_lossy(&buffer[..written as usize]) == search.title {
                search.found = window;
                return 0;
            }
            1
        }

        let mut search = Search {
            pid,
            title,
            found: null_mut(),
        };
        unsafe {
            EnumWindows(Some(callback), &mut search as *mut Search as LPARAM);
        }
        (!search.found.is_null()).then_some(search.found)
    }
}
