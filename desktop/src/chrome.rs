//! 窗口外壳：去掉系统标题栏，把最小化 / 最大化 / 关闭交给自绘标题栏。
//!
//! cpui 的 `Options` 没有「无边框窗口」这一项，所以窗口建出来之后在这里改窗口样式：
//! 摘掉 `WS_CAPTION`（那条蓝底白字的系统标题栏），保留 `WS_THICKFRAME` —— 缩放边框、
//! 圆角、阴影、贴边分屏都还是系统行为，只是标题区改成由 `ui::titlebar` 自己画。
//!
//! 光摘 `WS_CAPTION` 还不够：窗口外圈那圈约 6px 的非客户区还在，DWM 会拿强调色把它
//! 填成一条色带（顶边最明显，像给窗口描了一道彩边）。`seamless` 接一层窗口过程，
//! 让客户区铺满整窗，那道边就直接被界面盖掉了。
//!
//! 还有一层是「失焦才现」的：客户区虽然铺满了，系统的默认窗口过程在收到 `WM_NCACTIVATE`
//! 时仍会用**系统边框色**把非客户区再画一遍（`COLOR_ACTIVEBORDER` / `COLOR_INACTIVEBORDER`）。
//! 客户区既然等于整窗，这一遍就落在窗口内圈的四条边上，成了 6~8px 的色带：有焦点时是
//! `#B4B4B4`，一点窗口外面（失焦）就换成近白的 `#F4F7FC`——深色界面上就是一圈扎眼的白边。
//! 界面自己每帧都在重画也盖不住它（系统是随后补画的）；拦 `WM_NCCALCSIZE` 不管用，
//! `DWMWA_NCRENDERING_POLICY = DWMNCRP_DISABLED`、`DWMWA_BORDER_COLOR` 也都试过无效。
//! 有效的是 `window_proc` 里截住 `WM_NCACTIVATE` 直接回 TRUE、不再往下转，系统就不会补
//! 那一遍非客户区。窗口圆角另要一次（`DWMWA_WINDOW_CORNER_PREFERENCE`）。
//!
//! 拖动同样走系统：在标题栏空白处按下就让 `WM_NCLBUTTONDOWN` + `HTCAPTION` 接管，
//! Windows 自己完成移动、贴边吸附、跨屏拖动，不需要在这里跟踪鼠标。

use std::sync::atomic::{AtomicIsize, Ordering};

/// 标题栏上按钮要触发的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleAction {
    None,
    Minimize,
    ToggleMaximize,
    Close,
    /// 侧栏收起后出现在标题栏左边的展开按钮：这不是窗口动作，
    /// 只是借同一条返回值把「点了哪个按钮」交回 `app`，由它翻侧栏状态。
    ToggleSidebar,
}

/// 记住主窗口句柄；0 表示还没拿到（窗口还在建）。
static WINDOW: AtomicIsize = AtomicIsize::new(0);

/// 窗口建好后调用：摘掉系统标题栏，并把客户区铺满整个窗口。
pub fn adopt(window: isize) {
    WINDOW.store(window, Ordering::Relaxed);
    #[cfg(windows)]
    imp::adopt(window);
}

/// 窗口句柄还在不在（自检与出图路径根本没有窗口）。
fn window() -> Option<isize> {
    match WINDOW.load(Ordering::Relaxed) {
        0 => None,
        handle => Some(handle),
    }
}

/// 每帧调一次：保证系统标题栏确实是摘掉的。
///
/// winit 在窗口建好后还会应用一批窗口属性（最小尺寸、图标、标题……），有时会把
/// `WS_CAPTION` 重新贴回来，于是蓝条在启动后一两百毫秒又冒出来。这里每帧看一次样式位，
/// 已经摘掉时只多一次 `GetWindowLongW`，摘掉之后什么都不做。
pub fn sync() {
    if let Some(window) = window() {
        adopt(window);
    }
}

/// 在标题栏空白处按下：交给系统开始拖动 / 双击最大化。
pub fn drag() {
    #[cfg(windows)]
    if let Some(window) = window() {
        imp::drag(window);
    }
}

/// 最小化到任务栏。
pub fn minimize() {
    #[cfg(windows)]
    if let Some(window) = window() {
        imp::minimize(window);
    }
}

/// 最大化 / 还原，返回操作后是否处于最大化。
pub fn toggle_maximize() -> bool {
    #[cfg(windows)]
    if let Some(window) = window() {
        return imp::toggle_maximize(window);
    }
    false
}

/// 当前是否最大化：标题栏据此换图标。
pub fn is_maximized() -> bool {
    #[cfg(windows)]
    if let Some(window) = window() {
        return imp::is_maximized(window);
    }
    false
}

/// 走和系统关闭按钮同一条路：`WM_CLOSE` → cpui 的 `close_requested` → 收进托盘。
pub fn close() {
    #[cfg(windows)]
    if let Some(window) = window() {
        imp::close(window);
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::mem::{size_of, transmute, zeroed};
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GetWindowLongPtrW, GetWindowLongW, IsZoomed, PostMessageW, SendMessageW,
        SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow, GWLP_WNDPROC, GWL_STYLE,
        HTCAPTION, MINMAXINFO, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, WM_CLOSE, WM_GETMINMAXINFO,
        WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCLBUTTONDOWN, WNDPROC,
    };

    /// 系统标题栏：`WS_BORDER | WS_DLGFRAME` 合起来的两位。
    const WS_CAPTION: i32 = 0x00C0_0000;

    /// 原来的窗口过程，我们这层只截几条消息，其余原样转发回去。
    static PREV_PROC: AtomicIsize = AtomicIsize::new(0);

    /// 窗口过程只挂一次。
    static HOOKED: AtomicBool = AtomicBool::new(false);

    /// 圆角偏好只设一次（`adopt` 每帧都会被 `sync` 调）。
    static ROUNDED: AtomicBool = AtomicBool::new(false);

    fn handle(window: isize) -> *mut c_void {
        window as *mut c_void
    }

    /// 第一次拿到窗口时做三件事：摘掉系统标题栏、把圆角要回来、把客户区铺满整窗。
    ///
    /// `adopt` 每帧都会被 `sync` 调一次，所以三步都要幂等：摘标题栏自带「已经摘掉
    /// 就返回」的判断，圆角偏好与挂窗口过程分别靠 `ROUNDED` / `HOOKED` 兜住，
    /// 否则每帧都会往回套一层。
    pub fn adopt(window: isize) {
        strip_caption(window);
        round(window);
        seamless(window);
    }

    pub fn strip_caption(window: isize) {
        let window = handle(window);
        unsafe {
            let style = GetWindowLongW(window, GWL_STYLE);
            if style & WS_CAPTION == 0 {
                return;
            }
            SetWindowLongW(window, GWL_STYLE, style & !WS_CAPTION);
            // 不重新算一次非客户区，旧标题栏的空白会留在原位。
            SetWindowPos(
                window,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// 把窗口圆角要回来。
    ///
    /// 摘掉标题栏的窗口在 Win11 上默认是直角（圆角原本挂在系统标题栏那层上），界面自己画的
    /// 背景又是方的，四角就会露出底下的桌面。`DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`
    /// 让 DWM 照旧给一个 8px 圆角，界面铺满到边上也还是圆的。
    ///
    /// 不看返回值：Win10 不认这条属性，设不上就保持直角，不值得为它报错。
    fn round(window: isize) {
        if ROUNDED.load(Ordering::Relaxed) {
            return;
        }
        unsafe {
            let round = DWMWCP_ROUND;
            DwmSetWindowAttribute(
                handle(window),
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                &round as *const _ as *const c_void,
                size_of::<i32>() as u32,
            );
            ROUNDED.store(true, Ordering::Relaxed);
        }
    }

    /// 客户区铺满整个窗口，并且不让系统往客户区上补画边框。
    ///
    /// 只摘 `WS_CAPTION` 时窗口外圈还留着一条非客户区，DWM 会按强调色把它填满，
    /// 顶边看过去就是一道窄窄的彩边。这里接手窗口过程，回答三件事：
    ///
    /// - `WM_NCCALCSIZE` 直接返回 0，等于宣布「没有非客户区」，客户区从窗口左上角
    ///   一直铺到右下角，那道边就被界面自己画的背景盖掉了；
    /// - `WM_NCACTIVATE` 直接回 TRUE、不往下转。默认窗口过程处理这条消息时会拿系统
    ///   边框色把非客户区重画一遍，而这里的非客户区等于整窗，于是内容四边被描上一圈
    ///   6~8px 的色带；失焦（点窗口外面）时它换成近白的 `COLOR_INACTIVEBORDER`，
    ///   就是「白边」的来路。回 TRUE 表示「激活态的外观我自己管了」，系统不再补画；
    /// - `WM_GETMINMAXINFO` 把最大化尺寸算成显示器的工作区。少了这一条，最大化会按
    ///   「显示器 + 边框」取尺寸，客户区四边各被切掉一截。
    fn seamless(window: isize) {
        if HOOKED.swap(true, Ordering::Relaxed) {
            return;
        }
        unsafe {
            let hwnd: HWND = handle(window);
            let prev = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            PREV_PROC.store(prev, Ordering::Relaxed);
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, window_proc as *const () as isize);
        }
    }

    /// 我们这层的窗口过程：只处理上面几条消息，其余原样交回原来那层。
    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // wparam 为 0 时是「按给定矩形算客户区」，那种问法要照旧交给系统。
            WM_NCCALCSIZE if wparam != 0 => return 0,
            // 激活 / 失焦：默认处理会拿系统边框色重画非客户区，客户区铺满整窗时那就是
            // 一圈白边。回 TRUE 表示外观已经由界面自己负责，不往下转。
            WM_NCACTIVATE => return 1,
            WM_GETMINMAXINFO => {
                let info = lparam as *mut MINMAXINFO;
                let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut area: MONITORINFO = zeroed();
                area.cbSize = size_of::<MONITORINFO>() as u32;
                if !info.is_null() && GetMonitorInfoW(monitor, &mut area) != 0 {
                    // 位置相对显示器原点：工作区在任务栏那一侧要减掉一条。
                    (*info).ptMaxPosition.x = area.rcWork.left - area.rcMonitor.left;
                    (*info).ptMaxPosition.y = area.rcWork.top - area.rcMonitor.top;
                    (*info).ptMaxSize.x = area.rcWork.right - area.rcWork.left;
                    (*info).ptMaxSize.y = area.rcWork.bottom - area.rcWork.top;
                }
                return 0;
            }
            _ => {}
        }
        let prev: WNDPROC = transmute(PREV_PROC.load(Ordering::Relaxed));
        CallWindowProcW(prev, hwnd, msg, wparam, lparam)
    }

    pub fn drag(window: isize) {
        let window = handle(window);
        unsafe {
            ReleaseCapture();
            SendMessageW(window, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
        }
    }

    pub fn minimize(window: isize) {
        unsafe {
            ShowWindow(handle(window), SW_MINIMIZE);
        }
    }

    pub fn toggle_maximize(window: isize) -> bool {
        let window = handle(window);
        let maximized = unsafe { IsZoomed(window) } != 0;
        unsafe {
            ShowWindow(window, if maximized { SW_RESTORE } else { SW_MAXIMIZE });
        }
        !maximized
    }

    pub fn is_maximized(window: isize) -> bool {
        unsafe { IsZoomed(handle(window)) != 0 }
    }

    pub fn close(window: isize) {
        unsafe {
            PostMessageW(handle(window), WM_CLOSE, 0, 0);
        }
    }
}
