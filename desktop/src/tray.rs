//! 系统托盘与主窗口显隐（Windows）。
//!
//! cpui 不提供窗口句柄，也没有托盘能力，所以这一层直接对着 Win32 做：
//!
//! * 后台起一个线程，自建一个隐藏窗口挂 `Shell_NotifyIconW`，托盘图标与右键菜单都在这里；
//! * 主窗口句柄靠「按进程号 + 标题枚举顶层窗口」找到（标题就是 `Options::new` 里那串）；
//! * 关闭按钮改成「隐藏到托盘」，真正退出只有托盘菜单的「退出」与 `Ctrl+Q`。
//!
//! 图标不用系统那只通用的 `IDI_APPLICATION`，而是 `tray::icon` 自己画的：
//! 空闲一色、生成中一圈扫掠、有事等你是琥珀色。气泡通知与悬停提示都走
//! `Shell_NotifyIconW(NIM_MODIFY)`，右键菜单除了显隐退出，还能直接开一个新会话、
//! 停掉当前回合——这两项没法在这个线程里执行，只能排进队列交给界面那一帧去办。
//!
//! 非 Windows 平台整块退化成空实现：`ready()` 永远是假，关窗就是关窗。

pub mod icon;
/// exe 资源里那份 `.ico` 的打包（`--icon-ico` 生成，`build.rs` 编进可执行文件）。
pub mod ico;

/// cpui 的主窗口标题，找窗口时按它匹配。
pub const WINDOW_TITLE: &str = "OmniCrawl Desktop";

/// 托盘线程的四种状态，给设置页显示一行用。
pub const STATE_STARTING: u8 = 0;
pub const STATE_READY: u8 = 1;
pub const STATE_FAILED: u8 = 2;
pub const STATE_OFF: u8 = 3;

/// 图标状态（托盘与窗口图标共用一套画法）。
pub use icon::State as IconState;

/// 托盘菜单抛回界面的动作。
///
/// 菜单回调跑在托盘线程上，改不了界面状态，所以只往队列里塞一条，
/// 由界面下一帧取走执行。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// 新建会话（和后端 `Command::NewSession` 同一件事）。
    NewSession,
    /// 停掉正在生成的回合。
    CancelRun,
}

/// 气泡的口气：决定图标与小标题配色（`NIIF_INFO` / `NIIF_WARNING` / `NIIF_ERROR`）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info,
    Warning,
    Error,
}

#[cfg(windows)]
pub use imp::*;

#[cfg(not(windows))]
pub use stub::*;

#[cfg(not(windows))]
mod stub {
    use cpui::{Window, Waker};

    use super::{Action, IconState, Level};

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
    pub fn window_visible() -> bool {
        true
    }
    pub fn attach_waker(_waker: Waker) {}
    pub fn pulse(_ms: u64) {}
    pub fn take_actions() -> Vec<Action> {
        Vec::new()
    }
    pub fn notify(_title: &str, _body: &str, _level: Level) -> bool {
        false
    }
    pub fn set_state(_state: IconState) -> bool {
        false
    }
    pub fn set_progress(_fraction: f32) -> bool {
        false
    }
    pub fn set_tip(_text: &str) {}
    pub fn set_running(_running: bool) {}
    pub fn running() -> bool {
        false
    }
}

#[cfg(windows)]
mod imp {
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    use cpui::{Waker, Window};
    use windows_sys::core::{BOOL, PCWSTR};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO,
        NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, EnumWindows, GetCursorPos, GetMessageW,
        GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
        IsWindowVisible, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
        SetForegroundWindow, SetMenuDefaultItem, ShowWindow, TrackPopupMenu, TranslateMessage,
        IDI_APPLICATION, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_HIDE, SW_RESTORE, SW_SHOW,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_LBUTTONDBLCLK, WM_LBUTTONUP,
        WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    use super::icon::{self, State as IconState};
    use super::{
        Action, Level, STATE_FAILED, STATE_OFF, STATE_READY, STATE_STARTING, WINDOW_TITLE,
    };

    const TRAY_CLASS: &str = "OmniCrawlTrayWindow";
    const TRAY_MESSAGE: u32 = WM_APP + 1;
    const TRAY_STOP: u32 = WM_APP + 2;
    const MENU_SHOW: usize = 1;
    const MENU_HIDE: usize = 2;
    const MENU_NEW: usize = 3;
    const MENU_CANCEL: usize = 4;
    const MENU_QUIT: usize = 5;

    /// 扫掠一圈的时长（毫秒）与分几帧画，合起来约 13 帧/秒，够顺又不费。
    const SPIN_MS: u128 = 1400;
    const SPIN_STEPS: u32 = 18;

    /// 句柄回收上限：通知区可能还在用上一帧的图标重绘，立刻销毁会闪黑块，
    /// 所以留最近几只，超了才从最老的开始销毁。
    const ICON_KEEP: usize = 8;

    static STATE: AtomicU8 = AtomicU8::new(STATE_STARTING);
    /// 主窗口句柄（`HWND` 是指针，用 `isize` 存）。
    static MAIN: AtomicIsize = AtomicIsize::new(0);
    /// 托盘自己的隐藏窗口。
    static TRAY: AtomicIsize = AtomicIsize::new(0);
    /// 是否调用过 `start()`（`--no-tray` 时不会）。
    static ENABLED: AtomicBool = AtomicBool::new(false);
    /// 托盘菜单点了「退出」：`close_requested` 见到它才真的放行。
    static QUIT: AtomicBool = AtomicBool::new(false);
    /// 当前有没有回合在跑（菜单里「停止当前回合」据此灰度）。
    static RUNNING: AtomicBool = AtomicBool::new(false);
    /// 图标状态（0 空闲 / 1 生成中 / 2 有事等你）与扫掠的第几格。
    static ICON_STATE: AtomicU8 = AtomicU8::new(0);
    static ICON_BUCKET: AtomicU32 = AtomicU32::new(0);
    /// 扫掠从哪一刻开始算，别每帧都从头转。
    static SPIN_START: OnceLock<Instant> = OnceLock::new();
    /// 上一次发出去的悬停提示（一样的就不必再发）。
    static TIP: Mutex<String> = Mutex::new(String::new());
    /// 菜单抛回来的动作，等界面来取。
    static PENDING: Mutex<Vec<Action>> = Mutex::new(Vec::new());
    /// 界面每帧登记的唤醒器：托盘线程塞完动作要它踢一帧，否则界面空闲时不动。
    static WAKER: Mutex<Option<Waker>> = Mutex::new(None);
    /// 是否已经排了一次「定时叫醒」（见 `pulse`）。
    static PULSE: AtomicBool = AtomicBool::new(false);
    /// 用过的图标句柄，攒几只再回收。
    static ICONS: Mutex<Vec<isize>> = Mutex::new(Vec::new());

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 往定长宽字符数组里填一段文本（留一个结尾 0）。
    fn fill(target: &mut [u16], text: &str) {
        let limit = target.len().saturating_sub(1);
        for (slot, unit) in target.iter_mut().zip(text.encode_utf16().take(limit)) {
            *slot = unit;
        }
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

    pub fn set_running(value: bool) {
        RUNNING.store(value, Ordering::Relaxed);
    }

    pub fn running() -> bool {
        RUNNING.load(Ordering::Relaxed)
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

    /// 界面每帧登记一次唤醒器，托盘菜单的动作才能把界面叫醒。
    pub fn attach_waker(waker: Waker) {
        if let Ok(mut slot) = WAKER.lock() {
            *slot = Some(waker);
        }
    }

    /// 取走托盘菜单攒下的动作（界面每帧调一次）。
    pub fn take_actions() -> Vec<Action> {
        match PENDING.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => Vec::new(),
        }
    }

    /// 排一次「过 `ms` 毫秒叫醒界面」。同一时刻只排一个，别把线程当闹钟。
    ///
    /// 生成中图标要转圈，可界面空闲时一帧都不画；靠这个按需踢一脚，
    /// 比让界面一直空转重绘省得多。
    pub fn pulse(ms: u64) {
        if !ready() {
            return;
        }
        // 已经排过一个就别排了，等它叫醒之后再说。
        if PULSE.swap(true, Ordering::SeqCst) {
            return;
        }
        let waker = WAKER.lock().ok().and_then(|slot| slot.clone());
        let Some(waker) = waker else {
            PULSE.store(false, Ordering::SeqCst);
            return;
        };
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(ms));
            PULSE.store(false, Ordering::SeqCst);
            waker.wake();
        });
    }

    fn push_action(action: Action) {
        if let Ok(mut queue) = PENDING.lock() {
            queue.push(action);
        }
        if let Ok(slot) = WAKER.lock() {
            if let Some(waker) = slot.as_ref() {
                waker.wake();
            }
        }
    }

    fn spin_phase() -> f32 {
        let start = SPIN_START.get_or_init(Instant::now);
        (start.elapsed().as_millis() % SPIN_MS) as f32 / SPIN_MS as f32
    }

    /// 把图标切到某个状态。同一个状态的同一格重复调用直接返回，免得白造句柄。
    ///
    /// 返回「通知区收下了没有」：没挂上、句柄造不出来、`NIM_MODIFY` 失败都是假。
    pub fn set_state(state: IconState) -> bool {
        if !ready() {
            return false;
        }
        let tray = TRAY.load(Ordering::Relaxed);
        if tray == 0 {
            return false;
        }
        let phase = spin_phase();
        let (code, bucket) = match state {
            IconState::Idle => (0_u8, 0_u32),
            IconState::Attention => (2, 0),
            IconState::Busy => (1, (phase * SPIN_STEPS as f32) as u32 % SPIN_STEPS),
            // 进度态由 `set_progress` 负责（它自带比例），这里落到空闲免得留一格旧图。
            IconState::Progress => (0, 0),
        };
        if ICON_STATE.load(Ordering::Relaxed) == code
            && ICON_BUCKET.load(Ordering::Relaxed) == bucket
        {
            return true;
        }
        ICON_STATE.store(code, Ordering::Relaxed);
        ICON_BUCKET.store(bucket, Ordering::Relaxed);
        unsafe { update_icon(tray as HWND, state, phase) }
    }

    /// 下载进度环：`fraction` 是 0 到 1 的完成比例。
    ///
    /// 每 2% 才换一次图（再造一个 `HICON` 太贵），回调里调得再密也只落到 50 格上。
    pub fn set_progress(fraction: f32) -> bool {
        if !ready() {
            return false;
        }
        let tray = TRAY.load(Ordering::Relaxed);
        if tray == 0 {
            return false;
        }
        let fraction = fraction.clamp(0.0, 1.0);
        let bucket = (fraction * 50.0).round() as u32;
        if ICON_STATE.load(Ordering::Relaxed) == 3
            && ICON_BUCKET.load(Ordering::Relaxed) == bucket
        {
            return true;
        }
        ICON_STATE.store(3, Ordering::Relaxed);
        ICON_BUCKET.store(bucket, Ordering::Relaxed);
        unsafe { update_icon(tray as HWND, IconState::Progress, fraction) }
    }

    /// 改悬停提示（`szTip`）。内容没变就不发。
    pub fn set_tip(text: &str) {
        if !ready() {
            return;
        }
        let tray = TRAY.load(Ordering::Relaxed);
        if tray == 0 {
            return;
        }
        {
            let Ok(mut current) = TIP.lock() else { return };
            if current.as_str() == text {
                return;
            }
            current.clear();
            current.push_str(text);
        }
        unsafe { update_tip(tray as HWND, text) };
    }

    /// 冒一个气泡。标题一行、正文两三行，Windows 会在通知区上方浮一块。
    ///
    /// 返回「通知区收下了没有」。系统把气泡关了（专注助手之类）也算收下，
    /// 这里只反映这条消息有没有送到通知区。
    pub fn notify(title: &str, body: &str, level: Level) -> bool {
        if !ready() {
            return false;
        }
        let tray = TRAY.load(Ordering::Relaxed);
        if tray == 0 {
            return false;
        }
        unsafe {
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = tray as HWND;
            data.uID = 1;
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = match level {
                Level::Info => NIIF_INFO,
                Level::Warning => NIIF_WARNING,
                Level::Error => NIIF_ERROR,
            };
            fill(&mut data.szInfoTitle, title);
            fill(&mut data.szInfo, body);
            Shell_NotifyIconW(NIM_MODIFY, &data) != 0
        }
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

    /// 只看缓存里那个句柄还活着没，绝不为了「探一眼」去等窗口。
    ///
    /// 界面每帧都要问「窗口可见吗」，用 `main_window()` 会在窗口还没建好时
    /// 白等半秒，把首帧拖住。
    fn peek_main() -> HWND {
        let cached = MAIN.load(Ordering::Relaxed);
        if cached != 0 && unsafe { IsWindow(cached as HWND) } != 0 {
            return cached as HWND;
        }
        null_mut()
    }

    /// 取主窗口句柄，缓存失效就重找一次。
    fn main_window() -> HWND {
        let cached = peek_main();
        if !cached.is_null() {
            return cached;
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

    /// 主窗口现在是不是看得见（藏到托盘后为假）。
    pub fn window_visible() -> bool {
        let window = peek_main();
        !window.is_null() && unsafe { IsWindowVisible(window) } != 0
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
        let window = peek_main();
        let shown = !window.is_null() && IsWindowVisible(window) != 0;
        let show = wide("显示主窗口");
        let hide = wide("隐藏到托盘");
        let new_session = wide("新建会话");
        let cancel = wide("停止当前回合");
        let quit = wide("退出 OmniCrawl");
        // 显隐两项按现状灰度：已经看得见，「显示」就是废话。
        AppendMenuW(
            menu,
            MF_STRING | if shown { MF_GRAYED } else { 0 },
            MENU_SHOW,
            show.as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING | if shown { 0 } else { MF_GRAYED },
            MENU_HIDE,
            hide.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, MENU_NEW, new_session.as_ptr());
        AppendMenuW(
            menu,
            MF_STRING | if running() { 0 } else { MF_GRAYED },
            MENU_CANCEL,
            cancel.as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
        // 双击图标等于「显示」，菜单里把这一项标成默认（粗体）。
        SetMenuDefaultItem(menu, MENU_SHOW as u32, 0);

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
                        // 这两项动的是界面状态，托盘线程自己办不了：排队 + 叫醒界面。
                        MENU_NEW => {
                            push_action(Action::NewSession);
                            show_main();
                        }
                        MENU_CANCEL => push_action(Action::CancelRun),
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
        // 图标摘了，句柄也就没人用了，一并收掉。
        if let Ok(mut icons) = ICONS.lock() {
            for handle in icons.drain(..) {
                DestroyIcon(handle as _);
            }
        }
    }

    /// 换图标：现画一只 `HICON`，`NIM_MODIFY` 推给通知区，旧句柄攒几只再销毁。
    unsafe fn update_icon(hwnd: HWND, state: IconState, phase: f32) -> bool {
        let handle = icon::hicon(state, phase);
        if handle.is_null() {
            return false;
        }
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_ICON;
        data.hIcon = handle;
        if Shell_NotifyIconW(NIM_MODIFY, &data) == 0 {
            // 通知区没接（图标已经被摘掉之类）：这只当场作废，别攒着。
            DestroyIcon(handle);
            return false;
        }
        if let Ok(mut icons) = ICONS.lock() {
            icons.push(handle as isize);
            while icons.len() > ICON_KEEP {
                let old = icons.remove(0);
                DestroyIcon(old as _);
            }
        }
        true
    }

    unsafe fn update_tip(hwnd: HWND, text: &str) {
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_TIP;
        fill(&mut data.szTip, text);
        Shell_NotifyIconW(NIM_MODIFY, &data);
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

        // 自绘图标；万一 GDI 那边不认，退回系统那只，至少有个图标在。
        let mut icon_handle = icon::hicon(IconState::Idle, 0.0);
        if icon_handle.is_null() {
            icon_handle = LoadIconW(null_mut(), IDI_APPLICATION);
        } else {
            if let Ok(mut icons) = ICONS.lock() {
                icons.push(icon_handle as isize);
            }
        }
        let mut data: NOTIFYICONDATAW = std::mem::zeroed();
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = hwnd;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = TRAY_MESSAGE;
        data.hIcon = icon_handle;
        fill(&mut data.szTip, "OmniCrawl Desktop · 就绪");
        if let Ok(mut tip) = TIP.lock() {
            tip.clear();
            tip.push_str("OmniCrawl Desktop · 就绪");
        }
        if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
            TRAY.store(0, Ordering::Relaxed);
            DestroyWindow(hwnd);
            fail();
            return;
        }
        SPIN_START.get_or_init(Instant::now);
        STATE.store(STATE_READY, Ordering::Relaxed);

        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        TRAY.store(0, Ordering::Relaxed);
        STATE.store(STATE_OFF, Ordering::Relaxed);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// 菜单项入队 → 界面一次取完，顺序不变；取过就是空的。
        #[test]
        fn menu_actions_queue_in_order() {
            push_action(Action::NewSession);
            push_action(Action::CancelRun);
            assert_eq!(take_actions(), vec![Action::NewSession, Action::CancelRun]);
            assert!(take_actions().is_empty());
        }
    }
}
