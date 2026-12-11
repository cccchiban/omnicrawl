//! 托盘本体：隐藏消息窗口 + 任务栏图标 + 右键菜单。
//!
//! 托盘不显示主窗口，因此这里建的是一个从不 `ShowWindow` 的 `WS_POPUP` 窗口——它只用来收
//! 托盘图标的回调消息。右键菜单里的「退出 OmniCrawl」结束本进程；双击图标把工作台拉起来
//! （能拉起时开一个新终端窗口，打不开就不纠缠用户）。
//!
//! 单实例由调用方（[`crate::ensure_running`]）与这里的 PID 记录共同保证：已有活着的托盘时
//! 新进程直接返回，不会出现两个图标。

use omnicrawl_config::core::runtime::ConfigEnvironment;

/// 当前平台能不能出托盘（只有 Windows 有这条通路）。
pub fn tray_supported() -> bool {
    cfg!(windows)
}

/// 跑一次托盘消息循环，直到用户在菜单里选「退出」。
pub fn run_tray(environment: &ConfigEnvironment) -> Result<(), String> {
    if !tray_supported() {
        return Err("当前平台没有托盘后台（只有 Windows 支持）。".to_string());
    }
    imp::run(environment)
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::ffi;
    use crate::icon::TrayIcon;
    use crate::resident;

    /// 托盘图标的标识（同一个窗口可以挂多个图标，用 id 区分）。
    const TRAY_ICON_ID: u32 = 1;
    /// 右键菜单里「退出」的菜单项 id。
    const MENU_EXIT: usize = 1001;
    /// 右键菜单里「打开 OmniCrawl」的菜单项 id。
    const MENU_OPEN: usize = 1002;
    /// 窗口类名。
    const WINDOW_CLASS: &str = "OmniCrawlTrayWindow";
    /// 窗口标题（也是那个从不显示的主窗口的名字）。
    const WINDOW_TITLE: &str = "OmniCrawl";
    /// 图标提示文本。
    const TRAY_TIP: &str = "OmniCrawl 在后台运行（右键可退出）";
    const MENU_OPEN_TITLE: &str = "打开 OmniCrawl";
    const MENU_EXIT_TITLE: &str = "退出 OmniCrawl";

    /// 建窗口、挂图标、进消息循环；返回即表示用户已退出。
    pub(super) fn run(environment: &ConfigEnvironment) -> Result<(), String> {
        // 自己写 PID 记录：复用判定靠它，别的实例据此知道后台已经在跑。
        resident::write_pid(environment, std::process::id());
        let guard = PidGuard {
            environment: environment.clone(),
        };
        // 记忆整理轮询：托盘是工作台关掉后唯一还在跑的那一方，也就只有它能观察到
        // 「用户已经离开」这个时刻。判定与执行都在 `omnicrawl-dream` 里。
        let dream_worker = crate::dream::start_dream_worker(environment);
        let dream_guard = DreamGuard { worker: dream_worker };

        let class = ffi::wide(WINDOW_CLASS);
        let instance = unsafe { ffi::GetModuleHandleW(std::ptr::null()) };
        // 图标自己带：窗口类与通知区域各要一份句柄，句柄由 `TrayIcon` 持有到退出。
        let icon = TrayIcon::load();
        let cursor = unsafe { ffi::LoadCursorW(0, ffi::IDC_ARROW) };
        let window_class = ffi::WndClassW {
            style: ffi::CS_HREDRAW | ffi::CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hIcon: icon.handle(),
            hCursor: cursor,
            lpszClassName: class.as_ptr(),
            ..ffi::WndClassW::default()
        };
        // 类已注册过（同一进程里重复 run）时 `RegisterClassW` 会失败，那不是错误：
        // 只要类名可用就能建窗口。
        unsafe {
            ffi::RegisterClassW(&window_class);
        }

        let title = ffi::wide(WINDOW_TITLE);
        let hwnd = unsafe {
            ffi::CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                ffi::WS_POPUP,
                0,
                0,
                0,
                0,
                0,
                0,
                instance,
                std::ptr::null_mut(),
            )
        };
        if hwnd == 0 {
            return Err("创建托盘窗口失败。".to_string());
        }

        let mut data = ffi::NotifyIconDataW {
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: ffi::NIF_MESSAGE | ffi::NIF_ICON | ffi::NIF_TIP,
            uCallbackMessage: ffi::TRAY_CALLBACK_MESSAGE,
            hIcon: icon.handle(),
            ..ffi::NotifyIconDataW::default()
        };
        ffi::write_fixed(&mut data.szTip, TRAY_TIP);
        if unsafe { ffi::Shell_NotifyIconW(ffi::NIM_ADD, &data) } == 0 {
            unsafe {
                ffi::DestroyWindow(hwnd);
            }
            return Err("添加任务栏图标失败。".to_string());
        }
        let icon_guard = IconGuard { hwnd, data };

        let mut message = ffi::Msg {
            hwnd: 0,
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: ffi::Point { x: 0, y: 0 },
            private: 0,
        };
        // 消息循环直到 `PostQuitMessage`（`GetMessageW` 返回 0）。
        loop {
            let result = unsafe { ffi::GetMessageW(&mut message, 0, 0, 0) };
            // 0 是退出、负数是读消息失败：两种都不该再空转。
            if result <= 0 {
                break;
            }
            unsafe {
                ffi::TranslateMessage(&message);
                ffi::DispatchMessageW(&message);
            }
        }
        drop(icon_guard);
        drop(dream_guard);
        drop(guard);
        unsafe {
            ffi::DestroyWindow(hwnd);
        }
        // 图标句柄要等窗口销毁后再放：图标在窗口销毁前仍被 shell 引用。
        drop(icon);
        Ok(())
    }

    /// 退出时清掉 PID 记录（异常路径也不留下指向死进程的记录）。
    struct PidGuard {
        environment: ConfigEnvironment,
    }

    impl Drop for PidGuard {
        fn drop(&mut self) {
            resident::clear_pid(&self.environment);
        }
    }

    /// 退出时叫停记忆整理轮询：它逐段睡，置假之后不再起新的整理进程。
    struct DreamGuard {
        worker: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for DreamGuard {
        fn drop(&mut self) {
            self.worker
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// 从任务栏移除图标。
    struct IconGuard {
        hwnd: isize,
        data: ffi::NotifyIconDataW,
    }

    impl Drop for IconGuard {
        fn drop(&mut self) {
            let mut data = self.data;
            data.hWnd = self.hwnd;
            unsafe {
                ffi::Shell_NotifyIconW(ffi::NIM_DELETE, &data);
            }
        }
    }

    /// 托盘窗口的消息处理：右键弹菜单、双击拉起工作台、关闭即退出。
    unsafe extern "system" fn window_proc(
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match message {
            ffi::TRAY_CALLBACK_MESSAGE => {
                // 托盘回调把真实事件放在 `lParam` 低位里。
                let event = (l_param as usize) & 0xFFFF;
                if event == ffi::WM_RBUTTONUP as usize || event == ffi::WM_CONTEXTMENU as usize {
                    show_menu(hwnd);
                } else if event == ffi::WM_LBUTTONDBLCLK as usize {
                    // 双击图标打开工作台；失败同样在托盘内静默。
                    let _ = crate::open_workspace_window();
                }
                0
            }
            // 菜单项走 `TPM_RETURNCMD` 直接拿返回值，这里只兜底「菜单发消息」那条路径。
            ffi::WM_COMMAND => {
                // 打开工作台失败只在托盘进程里静默：这条路径没有终端可回显。
                let _ = match w_param & 0xFFFF {
                    MENU_OPEN => crate::open_workspace_window(),
                    MENU_EXIT => {
                        request_exit(hwnd);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                0
            }
            ffi::WM_CLOSE | ffi::WM_DESTROY => {
                request_exit(hwnd);
                0
            }
            _ => ffi::DefWindowProcW(hwnd, message, w_param, l_param),
        }
    }

    /// 请求退出：让消息循环收敛（`GetMessageW` 随即返回 0）。
    fn request_exit(_hwnd: isize) {
        unsafe {
            ffi::PostQuitMessage(0);
        }
    }

    /// 弹出右键菜单并处理选择结果。
    ///
    /// `TPM_RETURNCMD` 让 `TrackPopupMenu` 直接返回选中的 id：这条路径不依赖 `WM_COMMAND`。
    /// 弹之前先 `SetForegroundWindow`——不这么做点击别处时菜单不会收起（`TrackPopupMenu`
    /// 的既有要求，不是可选的修饰）。
    fn show_menu(hwnd: isize) {
        let menu = unsafe { ffi::CreatePopupMenu() };
        if menu == 0 {
            return;
        }
        let open = ffi::wide(MENU_OPEN_TITLE);
        let exit = ffi::wide(MENU_EXIT_TITLE);
        unsafe {
            ffi::AppendMenuW(menu, ffi::MF_STRING, MENU_OPEN, open.as_ptr());
            ffi::AppendMenuW(menu, ffi::MF_SEPARATOR, 0, std::ptr::null());
            ffi::AppendMenuW(menu, ffi::MF_STRING, MENU_EXIT, exit.as_ptr());
        }
        let mut point = ffi::Point { x: 0, y: 0 };
        unsafe {
            ffi::GetCursorPos(&mut point);
            ffi::SetForegroundWindow(hwnd);
        }
        let chosen = unsafe {
            ffi::TrackPopupMenu(
                menu,
                ffi::TPM_RETURNCMD | ffi::TPM_RIGHTBUTTON | ffi::TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            )
        } as usize;
        unsafe {
            ffi::DestroyMenu(menu);
            // 菜单收起后补一条空消息，否则焦点会留在菜单上（同样出自 `TrackPopupMenu` 的用法约定）。
            ffi::PostMessageW(hwnd, ffi::WM_NULL, 0, 0);
        }
        // 打开工作台失败只在托盘进程内静默（没有终端可回显）；退出项到这里就该收起菜单。
        let _ = match chosen {
            MENU_OPEN => crate::open_workspace_window(),
            MENU_EXIT => {
                request_exit(hwnd);
                Ok(())
            }
            _ => Ok(()),
        };
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    /// 非 Windows 平台没有托盘窗口，进来就是错误。
    pub(super) fn run(_environment: &ConfigEnvironment) -> Result<(), String> {
        Err("当前平台没有托盘后台（只有 Windows 支持）。".to_string())
    }
}
