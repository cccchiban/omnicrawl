//! 目标窗口解析：一次拿到后台操作需要的全部事实。
//!
//! 后台操作与前台操作的分界线就在这里：`windows_input` 只要拿到 `Target`，
//! 后面的鼠标/键盘就发往这个窗口，而不是发往「当前前台」。
//!
//! 这里采集的都是**决策必需**的字段，不做展示性冗余：
//! - `session_id` / `integrity`：跨会话与 UIPI 是消息通道的硬边界，提前报错好过静默失败；
//! - `dpi`：截图坐标与客户区坐标的换算基准，125%/150% 缩放下缺它就是错位；
//! - `cloaked`：UWP 挂起窗口不渲染，取帧只会得到陈旧内容。

use std::ffi::c_void;

use serde_json::{json, Value};

use super::super::error::ToolError;
use super::args::last_error;
use super::ffi;

/// 一个已解析的目标窗口。
#[derive(Debug, Clone)]
pub struct Target {
    pub handle: isize,
    pub title: String,
    pub class_name: String,
    pub process_id: u32,
    /// 真实进程名（如 `excel.exe`）。窗口标题可以被用户改，进程名才是策略路由的稳定依据。
    pub process_name: String,
    /// 进程映像完整路径；拿不到时为空串，不阻断任何判断。
    pub process_path: String,
    pub session_id: Option<u32>,
    pub integrity: String,
    pub dpi: u32,
    pub monitor_dpi: u32,
    pub monitor_bounds: [i64; 4],
    pub visible: bool,
    pub enabled: bool,
    pub minimized: bool,
    pub cloaked: bool,
    pub window_left: i64,
    pub window_top: i64,
    pub window_right: i64,
    pub window_bottom: i64,
    pub client_left: i64,
    pub client_top: i64,
    pub client_width: i64,
    pub client_height: i64,
}

impl Target {
    /// 解析句柄；句柄失效是调用方最常犯的错，错误文案要能指导它先 `list`。
    pub fn resolve(handle: isize) -> Result<Self, ToolError> {
        let _dpi = ffi::DpiGuard::enter();
        let hwnd = handle as ffi::Hwnd;
        if handle <= 0 || unsafe { ffi::IsWindow(hwnd) } == 0 {
            return Err(ToolError::new(format!(
                "无效或已关闭的 window_handle：{}。",
                super::window::format_window_handle(handle)
            )));
        }

        let mut rect = ffi::Rect::default();
        if unsafe { ffi::GetWindowRect(hwnd, &mut rect) } == 0 {
            return Err(last_error("读取窗口位置失败"));
        }
        let mut origin = ffi::Point::default();
        if unsafe { ffi::ClientToScreen(hwnd, &mut origin) } == 0 {
            return Err(last_error("换算客户区原点失败"));
        }
        let mut client = ffi::Rect::default();
        if unsafe { ffi::GetClientRect(hwnd, &mut client) } == 0 {
            return Err(last_error("读取客户区大小失败"));
        }

        let mut process_id = 0u32;
        unsafe { ffi::GetWindowThreadProcessId(hwnd, &mut process_id) };

        let mut session_id = 0u32;
        let session = if process_id != 0
            && unsafe { ffi::ProcessIdToSessionId(process_id, &mut session_id) } != 0
        {
            Some(session_id)
        } else {
            None
        };

        let dpi = unsafe { ffi::GetDpiForWindow(hwnd) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        let (monitor_bounds, monitor_dpi) = ffi::monitor_info(hwnd, dpi).unwrap_or((
            [rect.left, rect.top, rect.right, rect.bottom].map(i64::from),
            dpi,
        ));
        let cloaked = cloaked(hwnd);
        let (process_path, process_name) = process_image(process_id);

        Ok(Self {
            handle,
            title: read_title(hwnd),
            class_name: read_class(hwnd),
            process_id,
            process_name,
            process_path,
            session_id: session,
            integrity: integrity_of(process_id),
            dpi,
            monitor_bounds,
            monitor_dpi,
            visible: unsafe { ffi::IsWindowVisible(hwnd) } != 0,
            enabled: unsafe { ffi::IsWindowEnabled(hwnd) } != 0,
            minimized: unsafe { ffi::IsIconic(hwnd) } != 0,
            cloaked,
            window_left: rect.left as i64,
            window_top: rect.top as i64,
            window_right: rect.right as i64,
            window_bottom: rect.bottom as i64,
            client_left: origin.x as i64,
            client_top: origin.y as i64,
            client_width: (client.right - client.left) as i64,
            client_height: (client.bottom - client.top) as i64,
        })
    }

    pub fn width(&self) -> i64 {
        (self.window_right - self.window_left).max(0)
    }

    pub fn height(&self) -> i64 {
        (self.window_bottom - self.window_top).max(0)
    }

    pub fn is_foreground(&self) -> bool {
        (unsafe { ffi::GetForegroundWindow() }) as isize == self.handle
    }

    /// 应用类型：策略层只认进程名，不认标题。`generic` 表示没有专用适配器。
    pub fn app_kind(&self) -> &'static str {
        app_kind(&self.process_name)
    }

    /// 是否支持 `Range.Value2` 单元格接口。WPS 的 Writer / Presentation 没有工作簿，
    /// 不能因为进程名属于 WPS 就把它们当成表格。
    pub fn supports_cells(&self) -> bool {
        matches!(
            self.process_name.trim().to_ascii_lowercase().as_str(),
            "excel.exe" | "et.exe" | "ket.exe"
        )
    }

    /// 进程事实：窗口描述与策略输出共用，避免两处各猜一遍。
    pub fn process_json(&self) -> Value {
        json!({
            "id": self.process_id,
            "name": self.process_name,
            "path": self.process_path,
            "kind": self.app_kind(),
        })
    }

    /// 屏幕坐标 → 目标窗口客户区坐标（后台消息用的坐标系）。
    pub fn to_client(&self, x: i64, y: i64) -> (i64, i64) {
        (x - self.client_left, y - self.client_top)
    }

    /// 后台操作能不能做：先把硬边界讲清楚，别让模型在消息石沉大海后猜原因。
    pub fn capabilities(&self) -> Value {
        let mut blockers: Vec<&str> = Vec::new();
        if self
            .session_id
            .map(|id| id != current_session_id())
            .unwrap_or(false)
        {
            blockers.push("cross_session");
        }
        if self.cloaked {
            blockers.push("cloaked");
        }
        // 目标比本进程权限高时 `PostMessage` 会被 UIPI 拒绝，提前说清楚。
        let own = current_integrity();
        if integrity_rank(&self.integrity) > integrity_rank(&own) {
            blockers.push("higher_integrity");
        }
        json!({
            "background_input": blockers.is_empty(),
            "background_capture": !self.minimized,
            "session_id": self.session_id,
            "integrity": self.integrity,
            "dpi": self.dpi,"monitor_dpi":self.monitor_dpi,"monitor_bounds": self.monitor_bounds,
            "cloaked": self.cloaked,
            "minimized": self.minimized,
            "visible": self.visible,
            "enabled": self.enabled,
            "blockers": blockers,
        })
    }

    /// 供窗口描述与输入结果复用的一段 JSON。
    pub fn to_json(&self) -> Value {
        json!({
            "window_handle": super::window::format_window_handle(self.handle),
            "title": self.title,
            "class_name": self.class_name,
            "process_id": self.process_id,
            "process": self.process_json(),
            "session_id": self.session_id,
            "integrity": self.integrity,
            "dpi": self.dpi,"monitor_dpi":self.monitor_dpi,"monitor_bounds": self.monitor_bounds,
            "cloaked": self.cloaked,
            "is_visible": self.visible,
            "is_enabled": self.enabled,
            "is_minimized": self.minimized,
            "bounds": {
                "left": self.window_left,
                "top": self.window_top,
                "right": self.window_right,
                "bottom": self.window_bottom,
                "width": self.width(),
                "height": self.height(),
            },
            "client_bounds": {
                "left": self.client_left,
                "top": self.client_top,
                "width": self.client_width,
                "height": self.client_height,
            },
            "capabilities": self.capabilities(),
        })
    }
}

fn read_title(hwnd: ffi::Hwnd) -> String {
    let length = unsafe { ffi::GetWindowTextLengthW(hwnd) };
    let mut buffer = vec![0u16; (length.max(0) as usize) + 1];
    let written = unsafe { ffi::GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    utf16(&buffer[..written.max(0) as usize])
}

fn read_class(hwnd: ffi::Hwnd) -> String {
    let mut buffer = [0u16; 256];
    let written = unsafe { ffi::GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    utf16(&buffer[..written.max(0) as usize])
}

fn utf16(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

fn cloaked(hwnd: ffi::Hwnd) -> bool {
    let mut value: u32 = 0;
    let hr = unsafe {
        ffi::DwmGetWindowAttribute(
            hwnd,
            ffi::DWMWA_CLOAKED,
            &mut value as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr == 0 && value != 0
}

/// 目标进程的完整性级别标签；拿不到就返回 `unknown`，不阻断后续判断。
fn integrity_of(process_id: u32) -> String {
    if process_id == 0 {
        return "unknown".to_string();
    }
    unsafe {
        let process = ffi::OpenProcess(ffi::PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if process.is_null() {
            return "unknown".to_string();
        }
        let mut token: ffi::Handle = std::ptr::null_mut();
        let opened = ffi::OpenProcessToken(process, ffi::TOKEN_QUERY, &mut token);
        if opened == 0 {
            ffi::CloseHandle(process);
            return "unknown".to_string();
        }
        // TOKEN_MANDATORY_LABEL 自带一个 SID，256 字节足够覆盖内置完整性 SID。
        // 必须按指针宽度对齐：`[u8; N]` 的对齐是 1，直接把它当结构体读会触发
        // 未对齐指针解引用（Rust 2024 下是硬错误）。
        #[repr(C, align(8))]
        struct AlignedBuffer([u8; 256]);
        let mut storage = AlignedBuffer([0u8; 256]);
        let mut returned: u32 = 0;
        let ok = ffi::GetTokenInformation(
            token,
            ffi::TOKEN_INTEGRITY_LEVEL,
            storage.0.as_mut_ptr() as *mut c_void,
            storage.0.len() as u32,
            &mut returned,
        );
        ffi::CloseHandle(token);
        ffi::CloseHandle(process);
        if ok == 0 {
            return "unknown".to_string();
        }
        let label = &*(storage.0.as_ptr() as *const ffi::TokenMandatoryLabel);
        if label.label.sid.is_null() {
            return "unknown".to_string();
        }
        let count = *ffi::GetSidSubAuthorityCount(label.label.sid);
        if count == 0 {
            return "unknown".to_string();
        }
        let rid = *ffi::GetSidSubAuthority(label.label.sid, (count - 1) as u32);
        integrity_label(rid).to_string()
    }
}

fn integrity_label(rid: u32) -> &'static str {
    match rid {
        0x0000 => "untrusted",
        0x1000 => "low",
        0x2000 => "medium",
        0x3000 => "high",
        0x4000 => "system",
        0x5000 => "protected",
        _ => "unknown",
    }
}

/// 完整性级别的高低序：只用于比较「目标是否比我高」，未知一律按不可比处理。
fn integrity_rank(label: &str) -> i32 {
    match label {
        "untrusted" => 0,
        "low" => 1,
        "medium" => 2,
        "high" => 3,
        "system" => 4,
        "protected" => 5,
        _ => -1,
    }
}

/// 本进程的完整性级别。可能拿不到（受保护进程），这时不阻断判断。
pub fn current_integrity() -> String {
    integrity_of(std::process::id())
}

/// 当前进程所在会话：与目标不同就意味着消息与 UIA 都过不去。
pub fn current_session_id() -> u32 {
    let mut id = 0u32;
    unsafe {
        ffi::ProcessIdToSessionId(std::process::id(), &mut id);
    }
    id
}

/// 进程名 → 应用类型。只做名字匹配，不读注册表、不启动任何进程。
pub fn app_kind(process_name: &str) -> &'static str {
    match process_name.trim().to_ascii_lowercase().as_str() {
        "excel.exe" => "excel",
        // WPS Office 三个组件分别是 Writer / Spreadsheets / Presentation。
        "wps.exe" | "kwps.exe" | "et.exe" | "ket.exe" | "wpp.exe" | "kwpp.exe" => "wps",
        "chrome.exe" | "msedge.exe" | "firefox.exe" | "iexplore.exe" | "brave.exe"
        | "opera.exe" | "vivaldi.exe" | "chromium.exe" | "msedgewebview2.exe" => "browser",
        _ => "generic",
    }
}

/// 读取进程映像路径与文件名；失败时返回空串，让上层退回 `generic` 而不是整个失败。
fn process_image(process_id: u32) -> (String, String) {
    if process_id == 0 {
        return (String::new(), String::new());
    }
    unsafe {
        let process = ffi::OpenProcess(ffi::PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
        if process.is_null() {
            return (String::new(), String::new());
        }
        // 32767 是 Win32 路径上限；QueryFullProcessImageNameW 会回写实际长度。
        let mut buffer = vec![0u16; 32_768];
        let mut size = buffer.len() as u32;
        let ok = ffi::QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size);
        ffi::CloseHandle(process);
        if ok == 0 {
            return (String::new(), String::new());
        }
        let path = String::from_utf16_lossy(&buffer[..size as usize]);
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        (path, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integrity_labels_cover_the_standard_rids() {
        assert_eq!(integrity_label(0x2000), "medium");
        assert_eq!(integrity_label(0x3000), "high");
        assert_eq!(integrity_label(0x4000), "system");
        assert_eq!(integrity_label(0x9999), "unknown");
    }

    /// 能力位只按「目标比我高」报错：未知级别不阻断，否则受保护进程的窗口会被误判。
    #[test]
    fn higher_integrity_is_a_one_way_comparison() {
        assert!(integrity_rank("high") > integrity_rank("medium"));
        assert!(integrity_rank("medium") > integrity_rank("low"));
        assert_eq!(integrity_rank("medium"), integrity_rank("medium"));
        assert!(integrity_rank("unknown") < integrity_rank("untrusted"));
    }

    #[test]
    fn app_kind_maps_known_binaries_and_falls_back() {
        assert_eq!(app_kind("Excel.EXE"), "excel");
        assert_eq!(app_kind("et.exe"), "wps");
        assert_eq!(app_kind("WINWORD.EXE"), "generic");
        assert_eq!(app_kind("chrome.exe"), "browser");
        assert_eq!(app_kind("msedgewebview2.exe"), "browser");
        assert_eq!(app_kind(""), "generic");
    }

    #[test]
    fn only_spreadsheet_processes_support_cells() {
        let target = |name: &str| Target {
            handle: 1,
            title: String::new(),
            class_name: String::new(),
            process_id: 0,
            process_name: name.to_string(),
            process_path: String::new(),
            session_id: Some(1),
            integrity: "medium".to_string(),
            dpi: 96,
            monitor_dpi: 96,
            monitor_bounds: [0; 4],
            visible: true,
            enabled: true,
            minimized: false,
            cloaked: false,
            window_left: 0,
            window_top: 0,
            window_right: 0,
            window_bottom: 0,
            client_left: 0,
            client_top: 0,
            client_width: 0,
            client_height: 0,
        };
        assert!(target("excel.exe").supports_cells());
        assert!(target("et.exe").supports_cells());
        assert!(target("ket.exe").supports_cells());
        assert!(!target("wps.exe").supports_cells());
        assert!(!target("wpp.exe").supports_cells());
    }

    #[test]
    fn resolving_a_null_handle_fails_before_touching_win32() {
        let error = Target::resolve(0).unwrap_err();
        assert!(error.message.contains("window_handle"));
    }
}
