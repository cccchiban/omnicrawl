//! 系统托盘与主窗口显隐（Windows）。
//!
//! cpui 不提供窗口句柄，也没有托盘能力，所以这一层直接对着 Win32 做：
//!
//! * 后台起一个线程，自建一个隐藏窗口挂 `Shell_NotifyIconW`，托盘图标与右键菜单都在这里；
//! * 主窗口句柄靠「按进程号 + 标题枚举顶层窗口」找到（标题就是 `Options::new` 里那串）；
//! * 关闭按钮改成「隐藏到托盘」，真正退出只有托盘菜单的「退出」与 `Ctrl+Q`。
//!
//! 非 Windows 平台整块退化成空实现：`ready()` 永远是假，关窗就是关窗。

/// cpui 的主窗口标题，找窗口时按它匹配。
pub const WINDOW_TITLE: &str = "OmniCrawl Desktop";

/// 托盘线程的三种状态，给设置页显示一行用。
pub const STATE_STARTING: u8 = 0;
pub const STATE_READY: u8 = 1;
pub const STATE_FAILED: u8 = 2;
pub const STATE_OFF: u8 = 3;

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

#[cfg(not(windows))]
mod stub {
    use cpui::Window;

    pub fn start() {}
    pub fn stop() {}
    pub fn state() -> u8 {
        super::STATE_OFF
    }
    pub fn ready() -> bool {
        false
    }
    pub fn enabled() -> bool {
        false
    }
    pub fn hide_main() {}
    pub fn show_main() {}
    pub fn toggle_main() {}
    pub fn request_quit() {}
    pub fn quit_requested() -> bool {
        true
    }
    pub fn close_allowed(_window: Window) -> bool {
        true
    }
}

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};

    use cpui::Window;
    use windows_sys::core::{BOOL, PCWSTR};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, EnumWindows, GetCursorPos, GetMessageW, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, LoadIconW,
        PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, ShowWindow,
        TrackPopupMenu, TranslateMessage, IDI_APPLICATION, MF_STRING, MSG, SW_HIDE, SW_RESTORE,
        SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
        WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    use super::{STATE_FAILED, STATE_OFF, STATE_READY, STATE_STARTING, WINDOW_TITLE};

    const TRAY_CLASS: &str = "OmniCrawlTrayWindow";
    const TRAY_MESSAGE: u32 = WM_APP + 1;
    const TRAY_STOP: u32 = WM_APP + 2;
    const MENU_SHOW: usize = 1;
    const MENU_HIDE: usize = 2;
    const MENU_QUIT: usize = 3;

    static STATE: AtomicU8 = AtomicU8::new(STATE_STARTING);
    /// 主窗口句柄（`HWND` 是指针，用 `isize` 存）。
    static MAIN: AtomicIsize = AtomicIsize::new(0);
    /// 托盘自己的隐藏窗口。
    static TRAY: AtomicIsize = AtomicIsize::new(0);
    /// 是否调用过 `start()`（`--no-tray` 时不会）。
    static ENABLED: AtomicBool = AtomicBool::new(false);
    /// 托盘菜单点了「退出」：`close_requested` 见到它才真的放行。
    static QUIT: AtomicBool = AtomicBool::new(false);

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn state() -> u8 {
        STATE.load(Ordering::Relaxed)
    }

    /// 是否启用了托盘（`--no-tray` 时为假）。
    pub fn enabled() -> bool {
        ENABLED.load(Ordering::Relaxed)
    }

    pub fn ready() -> bool {
        state() == STATE_READY
    }

    pub fn request_quit() {
        QUIT.store(true, Ordering::SeqCst);
    }

    pub fn quit_requested() -> bool {
        QUIT.load(Ordering::SeqCst)
    }

    /// 启动托盘线程。失败只是没有托盘图标，其余功能照旧。
    pub fn start() {
        ENABLED.store(true, Ordering::Relaxed);
        STATE.store(STATE_STARTING, Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("omnicrawl-tray".to_string())
            .spawn(|| {
                // 状态由线程自己置位：`run()` 里挂上图标就算就绪，退回就算失败。
                unsafe { run() };
            });
        if spawned.is_err() {
            STATE.store(STATE_FAILED, Ordering::Relaxed);
        }
    }

    /// 让托盘线程删图标退出（进程收尾时调用）。
    pub fn stop() {
        let tray = TRAY.load(Ordering::Relaxed);
        if tray == 0 {
            return;
        }
        unsafe {
            PostMessageW(tray as HWND, TRAY_STOP, 0, 0);
        }
        // 线程要跑完一轮消息循环才会退出；最多等半秒，等不到也没关系。
        for _ in 0..20 {
            if TRAY.load(Ordering::Relaxed) == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        STATE.store(STATE_OFF, Ordering::Relaxed);
    }

    /// 按进程号 + 标题找主窗口；找不到返回 0。
    ///
    /// 不能按「可见」过滤：藏到托盘后窗口不可见，但仍要能找回来。
    unsafe fn find_main() -> HWND {
        struct Search {
            pid: u32,
            found: HWND,
        }

        unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let search = &mut *(lparam as *mut Search);
            let mut pid = 0_u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != search.pid {
                return 1;
            }
            let length = GetWindowTextLengthW(hwnd);
            if length <= 0 {
                return 1;
            }
            let mut buffer = vec![0_u16; length as usize + 1];
            let written = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
            if written <= 0 {
                return 1;
            }
            let title = String::from_utf16_lossy(&buffer[..written as usize]);
            if title == WINDOW_TITLE {
                search.found = hwnd;
                return 0;
            }
            1
        }

        let mut search = Search {
            pid: std::process::id(),
            found: null_mut(),
        };
        EnumWindows(Some(callback), &mut search as *mut Search as LPARAM);
        search.found
    }

    /// 取主窗口句柄，缓存失效就重找一次。
    fn main_window() -> HWND {
        let cached = MAIN.load(Ordering::Relaxed);
        if cached != 0 && unsafe { IsWindow(cached as HWND) } != 0 {
            return cached as HWND;
        }
        // 窗口是刚建出来的：给它一点时间出现在枚举里（首帧就可能要藏）。
        for _ in 0..20 {
            let found = unsafe { find_main() };
            if !found.is_null() {
                MAIN.store(found as isize, Ordering::Relaxed);
                return found;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        null_mut()
    }

    pub fn show_main() {
        let window = main_window();
        if window.is_null() {
            return;
        }
        unsafe {
            // 最小化的窗口先还原，否则 `SW_SHOW` 只是把任务栏按钮点亮。
            if IsIconic(window) != 0 {
                ShowWindow(window, SW_RESTORE);
            } else {
                ShowWindow(window, SW_SHOW);
            }
            SetForegroundWindow(window);
        }
    }

    pub fn hide_main() {
        let window = main_window();
        if window.is_null() {
            return;
        }
        unsafe {
            ShowWindow(window, SW_HIDE);
        }
    }

    pub fn toggle_main() {
        let window = main_window();
        if window.is_null() {
            return;
        }
        if unsafe { IsWindowVisible(window) } != 0 {
            hide_main();
        } else {
            show_main();
        }
    }

    /// `close_requested` 的判定：托盘在、且不是托盘点的退出，就把窗口藏起来。
    ///
    /// 返回值语义与 cpui 一致——`true` 放行关闭，`false` 留住窗口。
    pub fn close_allowed(_window: Window) -> bool {
        if quit_requested() {
            return true;
        }
        if !ready() {
            return true;
        }
        hide_main();
        false
    }

    /// 弹出右键菜单；返回选中的菜单项编号（0 表示没选）。
    unsafe fn popup_menu(tray: HWND) -> usize {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        let show = wide("显示主窗口");
        let hide = wide("隐藏到托盘");
        let quit = wide("退出 OmniCrawl");
        AppendMenuW(menu, MF_STRING, MENU_SHOW, show.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_HIDE, hide.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
        let mut point = POINT { x: 0, y: 0 };
        GetCursorPos(&mut point);
        // 先抢前台，否则点菜单外面菜单不消失（Win32 的老毛病）。
        SetForegroundWindow(tray);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            point.x,
            point.y,
            0,
            tray,
            null(),
        );
        PostMessageW(tray, WM_NULL, 0, 0);
        DestroyMenu(menu);
        picked as usize
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            TRAY_MESSAGE => {
                // 左键单击/双击切换显隐，右键出菜单。
                match lparam as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => toggle_main(),
                    WM_RBUTTONUP => match popup_menu(hwnd) {
                        MENU_SHOW => show_main(),
                        MENU_HIDE => hide_main(),
                        MENU_QUIT => {
                            request_quit();
                            let window = main_window();
                            if !window.is_null() {
                                PostMessageW(window, WM_CLOSE, 0, 0);
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
                0
            }
            TRAY_STOP | WM_CLOSE => {
                remove_icon(hwnd);
                TRAY.store(0, Ordering::Relaxed);
                DestroyWindow(hwnd);
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }

    unsafe fn remove_icon(hwnd: HWND) {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        Shell_NotifyIconW(NIM_DELETE, &data);
    }

    /// 托盘线程主体：建隐藏窗口 → 加图标 → 跑消息循环。
    ///
    /// 挂上图标就置 `READY`（之后一直阻塞在消息循环里，不能等它返回再置位），
    /// 任何一步失败置 `FAILED`——界面据此决定「关窗是藏起来还是关掉」。
    unsafe fn run() {
        let fail = || STATE.store(STATE_FAILED, Ordering::Relaxed);
        let instance = GetModuleHandleW(null());
        let class_name = wide(TRAY_CLASS);
        let window_name = wide("OmniCrawl Tray");
        let class = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null() as PCWSTR,
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            fail();
            return;
        }
        TRAY.store(hwnd as isize, Ordering::Relaxed);

        let icon = LoadIconW(null_mut(), IDI_APPLICATION);
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        data.hIcon = icon;
        let tip: Vec<u16> = "OmniCrawl Desktop".encode_utf16().take(120).collect();
        data.szTip[..tip.len()].copy_from_slice(&tip);
        if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
            TRAY.store(0, Ordering::Relaxed);
            DestroyWindow(hwnd);
            fail();
            return;
        }
        STATE.store(STATE_READY, Ordering::Relaxed);

        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        TRAY.store(0, Ordering::Relaxed);
        STATE.store(STATE_OFF, Ordering::Relaxed);
    }
}
