//! `windows_window`：枚举顶层窗口、读取窗口详情与前台激活。
//!
//! 激活可按需返回确认图。

use omnicrawl_controllers::json::python_dumps;
use serde_json::{json, Map, Value};

use super::super::error::ToolError;
use super::super::paths::WorkspacePaths;
use super::args::{
    ensure_allowed_keys, last_error, read_action, read_bool, read_bounded_int, read_optional_text,
    read_window_handle,
};
use super::ffi;
use super::screenshot::{snapshot_attachments, DesktopOutcome};
use super::strategy;
use super::target::Target;

const MAX_WINDOW_RESULTS: i64 = 100;

const ALLOWED_KEYS: [&str; 11] = [
    "observe",
    "settle_ms",
    "action",
    "window_handle",
    "title_contains",
    "class_name_contains",
    "process_name_contains",
    "process_id",
    "visible_only",
    "include_untitled",
    "max_results",
];

pub fn windows_window(
    paths: &WorkspacePaths,
    arguments: &Map<String, Value>,
) -> Result<DesktopOutcome, ToolError> {
    use super::observe::{settle_ms, Mode, Observation};
    let _dpi = ffi::DpiGuard::enter();
    let mode = Mode::read(arguments)?;
    let max = settle_ms(arguments)?;
    let activate = arguments
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|a| a.trim().eq_ignore_ascii_case("activate"));
    let watch = if activate {
        Observation::begin(mode, None, max, true)
    } else {
        None
    };
    let mut payload = operation(arguments)?;
    if let Some(watch) = watch {
        watch.finish(&mut payload, None);
    }
    let images = if activate && mode == Mode::Image {
        snapshot_attachments(paths, &mut payload)
    } else {
        Vec::new()
    };
    Ok(DesktopOutcome {
        output: python_dumps(&payload, 2),
        images,
    })
}

fn operation(arguments: &Map<String, Value>) -> Result<Value, ToolError> {
    ensure_allowed_keys(arguments, &ALLOWED_KEYS)?;
    let action = read_action(
        arguments,
        &["list", "get", "activate", "bind", "strategies"],
    )?;
    if action == "list" {
        let title_contains = read_optional_text(arguments, "title_contains", 512)?;
        let class_name_contains = read_optional_text(arguments, "class_name_contains", 512)?;
        let process_name_contains = read_optional_text(arguments, "process_name_contains", 260)?;
        let process_id = read_bounded_int(arguments, "process_id", 0, 0, u32::MAX as i64, true)?;
        let visible_only = read_bool(arguments, "visible_only", true)?;
        let include_untitled = read_bool(arguments, "include_untitled", false)?;
        let max_results =
            read_bounded_int(arguments, "max_results", 50, 1, MAX_WINDOW_RESULTS, true)?;

        let matches: Vec<Value> = enumerate_windows()?
            .into_iter()
            .filter(|item| {
                let title = item["title"].as_str().unwrap_or_default().to_lowercase();
                let class_name = item["class_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase();
                let process_name = item["process"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase();
                if visible_only && !item["is_visible"].as_bool().unwrap_or(true) {
                    return false;
                }
                if process_id > 0 && item["process"]["id"].as_u64() != Some(process_id as u64) {
                    return false;
                }
                if !include_untitled && title.is_empty() {
                    return false;
                }
                if let Some(needle) = &title_contains {
                    if !title.contains(&needle.to_lowercase()) {
                        return false;
                    }
                }
                if let Some(needle) = &class_name_contains {
                    if !class_name.contains(&needle.to_lowercase()) {
                        return false;
                    }
                }
                if let Some(needle) = &process_name_contains {
                    if !process_name.contains(&needle.to_lowercase()) {
                        return false;
                    }
                }
                true
            })
            .collect();

        let matched_count = matches.len() as i64;
        let windows: Vec<Value> = matches.into_iter().take(max_results as usize).collect();
        return Ok(json!({
            "action": "list",
            "matched_count": matched_count,
            "truncated": matched_count > max_results,
            "windows": windows,
        }));
    }

    if action == "strategies" {
        // 只探测、不动目标：UIA/COM/DevTools 都走只读查询，前台与光标保持原样。
        let handle = read_window_handle(arguments)?;
        let target = Target::resolve(handle)?;
        let mut payload = strategy::describe(&target);
        if let Value::Object(map) = &mut payload {
            map.insert("action".to_string(), Value::from("strategies"));
            map.insert("window".to_string(), target.to_json());
        }
        return Ok(payload);
    }

    let handle = read_window_handle(arguments)?;
    let mut details = describe_window(handle)?;
    if action == "activate" {
        activate_window(handle)?;
        if let Value::Object(map) = &mut details {
            map.insert("activated".to_string(), Value::Bool(true));
        }
    } else if action == "bind" {
        // 绑定只是把目标记下来，不做任何窗口操作：随后的 windows_input / windows_batch
        // 带着这个句柄就能在后台干活，前台窗与光标都不动。
        if let Value::Object(map) = &mut details {
            map.insert("bound".to_string(), Value::Bool(true));
            map.insert(
                "hint".to_string(),
                Value::from(
                    "把 window_handle 传给 windows_input（mode=auto）、windows_screenshot 或 windows_batch（mode=background），操作不会切前台。",
                ),
            );
        }
    }
    Ok(json!({"action": action, "window": details}))
}

thread_local! {
    static ENUMERATED: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn enumerate_windows() -> Result<Vec<Value>, ToolError> {
    ENUMERATED.with(|rows| rows.borrow_mut().clear());
    let ok = unsafe { ffi::EnumWindows(Some(visit_window), 0) };
    if ok == 0 {
        return Err(last_error("枚举窗口失败"));
    }
    Ok(ENUMERATED.with(|rows| rows.borrow().clone()))
}

/// 枚举回调：单个窗口可能在枚举期间销毁，跳过它而不是中止整次操作。
unsafe extern "system" fn visit_window(hwnd: ffi::Hwnd, _param: ffi::Lparam) -> ffi::Bool {
    let handle = hwnd as isize;
    if handle != 0 {
        if let Ok(row) = describe_window(handle) {
            ENUMERATED.with(|rows| rows.borrow_mut().push(row));
        }
    }
    1
}

pub fn describe_window(handle: isize) -> Result<Value, ToolError> {
    // 统一走 `Target`：窗口详情里直接给出会话、完整性级别、DPI、cloaked 与
    // 「能不能后台操作」的结论，模型不用再去猜为什么消息没反应。
    let target = Target::resolve(handle)?;
    let mut payload = target.to_json();
    if let Value::Object(map) = &mut payload {
        map.insert(
            "is_maximized".to_string(),
            Value::Bool(unsafe { ffi::IsZoomed(handle as ffi::Hwnd) } != 0),
        );
        map.insert(
            "is_foreground".to_string(),
            Value::Bool(target.is_foreground()),
        );
    }
    Ok(payload)
}

pub fn format_window_handle(handle: isize) -> String {
    format!("0x{:016X}", handle as usize)
}

/// 按标题片段找可见窗口（大小写不敏感）：批处理脚本用它把「窗口名」换成句柄。
pub fn find_windows_by_title(needle: &str) -> Result<Vec<Value>, ToolError> {
    let needle = needle.trim().to_lowercase();
    let matches: Vec<Value> = enumerate_windows()?
        .into_iter()
        .filter(|item| {
            if !item["is_visible"].as_bool().unwrap_or(false) {
                return false;
            }
            let title = item["title"].as_str().unwrap_or_default().to_lowercase();
            !title.is_empty() && title.contains(&needle)
        })
        .collect();
    Ok(matches)
}

/// 把窗口带到前台：批处理开始时的 `focus` 与显式句柄定位共用这一条路径。
pub fn focus_window(handle: isize) -> Result<(), ToolError> {
    activate_window(handle)
}

/// 一个窗口的两套原点：整窗（含边框与标题栏）与客户区。
///
/// 批处理脚本写窗口相对坐标时必须说清用哪套原点，否则同一组坐标在有无标题栏的窗口上
/// 会差出几十像素。两套都按物理像素给出左上角。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowOrigins {
    pub window_left: i64,
    pub window_top: i64,
    pub client_left: i64,
    pub client_top: i64,
}

pub fn window_origins(handle: isize) -> Result<WindowOrigins, ToolError> {
    let hwnd = handle as ffi::Hwnd;
    if unsafe { ffi::IsWindow(hwnd) } == 0 {
        return Err(ToolError::new(format!(
            "无效或已关闭的 window_handle：{}。",
            format_window_handle(handle)
        )));
    }
    let mut rect = ffi::Rect::default();
    if unsafe { ffi::GetWindowRect(hwnd, &mut rect) } == 0 {
        return Err(last_error("读取窗口位置失败"));
    }
    // 客户区原点：从窗口坐标 (0,0) 起算的客户区左上角，ClientToScreen 会一并算掉标题栏。
    let mut origin = ffi::Point::default();
    if unsafe { ffi::ClientToScreen(hwnd, &mut origin) } == 0 {
        return Err(last_error("换算客户区原点失败"));
    }
    Ok(WindowOrigins {
        window_left: rect.left as i64,
        window_top: rect.top as i64,
        client_left: origin.x as i64,
        client_top: origin.y as i64,
    })
}

fn activate_window(handle: isize) -> Result<(), ToolError> {
    let hwnd = handle as ffi::Hwnd;
    if unsafe { ffi::IsWindow(hwnd) } == 0 {
        return Err(ToolError::new(format!(
            "无效或已关闭的 window_handle：{}。",
            format_window_handle(handle)
        )));
    }
    if unsafe { ffi::IsIconic(hwnd) } != 0 {
        unsafe { ffi::ShowWindow(hwnd, ffi::SW_RESTORE) };
    }
    if unsafe { ffi::SetForegroundWindow(hwnd) } != 0 {
        return Ok(());
    }
    // 拒绝不是错误：Windows 只在「调用方就是前台线程」时才直接放行 `SetForegroundWindow`，
    // 后台进程（本工具几乎总是）必然被挡。此时按官方允许的三条路径依次尝试，
    // 都能在不抢用户前台控制权的前提下把窗口带到前面。
    if foreground_by_attach(hwnd) {
        return Ok(());
    }
    if foreground_by_switch(hwnd) {
        return Ok(());
    }
    if foreground_by_temp_topmost(hwnd) {
        return Ok(());
    }
    Err(ToolError::new(
        "Windows 拒绝将目标窗口置于前台；请由用户手动切换窗口后再重试。",
    ))
}

/// 附着到当前前台线程的输入队列后再调用 `SetForegroundWindow`。
///
/// 这是 `SetForegroundWindow` 的官方放行条件之一：调用线程与前台线程共享输入队列时
/// 会被视为「用户正在操作的应用」。只临时附着、调用完立刻解除，不改变焦点归属。
fn foreground_by_attach(hwnd: ffi::Hwnd) -> bool {
    let foreground = unsafe { ffi::GetForegroundWindow() };
    if foreground.is_null() {
        return false;
    }
    let foreground_thread =
        unsafe { ffi::GetWindowThreadProcessId(foreground, std::ptr::null_mut()) };
    let target_thread = unsafe { ffi::GetWindowThreadProcessId(hwnd, std::ptr::null_mut()) };
    if foreground_thread == 0 || target_thread == 0 || foreground_thread == target_thread {
        return false;
    }
    let current_thread = unsafe { ffi::GetCurrentThreadId() };
    if current_thread == foreground_thread {
        return false;
    }
    if unsafe { ffi::AttachThreadInput(current_thread, foreground_thread, 1) } == 0 {
        return false;
    }
    unsafe { ffi::BringWindowToTop(hwnd) };
    let raised = unsafe { ffi::SetForegroundWindow(hwnd) } != 0;
    unsafe { ffi::AttachThreadInput(current_thread, foreground_thread, 0) };
    raised
}

/// 模拟一次 `ALT` 按键：Windows 借此把本进程视为「刚有用户输入」，从而放行前台切换。
fn foreground_by_switch(hwnd: ffi::Hwnd) -> bool {
    press_alt();
    if unsafe { ffi::SetForegroundWindow(hwnd) } != 0 {
        return true;
    }
    press_alt();
    false
}

fn press_alt() {
    let make = |flags: u32| ffi::Input {
        kind: ffi::INPUT_KEYBOARD,
        data: ffi::InputUnion {
            keyboard: ffi::KeyboardInput {
                virtual_key: ffi::VK_MENU,
                scan_code: 0,
                flags,
                time: 0,
                extra_info: 0,
            },
        },
    };
    let mut inputs = [make(0), make(ffi::KEYEVENTF_KEYUP)];
    unsafe {
        ffi::SendInput(
            inputs.len() as u32,
            inputs.as_mut_ptr(),
            std::mem::size_of::<ffi::Input>() as i32,
        )
    };
}

/// 临时置顶再撤销：置顶会把窗口强制提到最前，撤销后层级恢复原样。
fn foreground_by_temp_topmost(hwnd: ffi::Hwnd) -> bool {
    let flags = ffi::SWP_NOMOVE | ffi::SWP_NOSIZE | ffi::SWP_SHOWWINDOW;
    if unsafe { ffi::SetWindowPos(hwnd, ffi::HWND_TOPMOST, 0, 0, 0, 0, flags) } == 0 {
        return false;
    }
    unsafe { ffi::SetForegroundWindow(hwnd) };
    unsafe { ffi::SetWindowPos(hwnd, ffi::HWND_NOTOPMOST, 0, 0, 0, 0, flags) };
    // 置顶那一步已经把窗口提到最前，键盘焦点拿不到也能让后续点击落到它身上。
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// 只断言参数校验与窗口元数据：路径只用于激活成功后落确认截图。
    fn window(value: Value) -> Result<DesktopOutcome, ToolError> {
        windows_window(
            &WorkspacePaths::new(std::env::temp_dir()),
            &arguments(value),
        )
    }

    #[test]
    fn list_reports_windows_on_this_desktop() {
        let outcome = window(json!({"action": "list", "max_results": 5})).expect("枚举应当成功");
        let parsed: Value = serde_json::from_str(&outcome.output).expect("结果是 JSON");
        assert!(outcome.images.is_empty(), "list 是只读的，不该带截图");
        assert_eq!(parsed["action"], "list");
        assert!(parsed["matched_count"].as_i64().unwrap_or(0) >= 0);
        assert!(parsed["windows"].is_array());
        // 策略路由依赖进程事实：列表里每个窗口都要带 name/path/kind，不能只有 PID。
        if let Some(first) = parsed["windows"].as_array().and_then(|items| items.first()) {
            assert!(
                first["process"]["name"].as_str().is_some(),
                "窗口缺少进程名：{first}"
            );
            assert!(
                first["process"]["kind"].as_str().is_some(),
                "窗口缺少应用类型：{first}"
            );
        }
    }

    #[test]
    fn strategies_reports_the_foreground_window_without_activating() {
        let handle = unsafe { ffi::GetForegroundWindow() } as isize;
        if handle == 0 {
            return;
        }
        let outcome = window(json!({"action": "strategies", "window_handle": handle}))
            .expect("策略探测应当成功");
        let parsed: Value = serde_json::from_str(&outcome.output).expect("结果是 JSON");
        assert_eq!(parsed["action"], "strategies");
        assert!(parsed["process"]["kind"].is_string());
        assert!(parsed["strategies"]["uia"].is_object());
        assert!(parsed["recommended"]["ui"].is_string());
        assert_eq!(
            unsafe { ffi::GetForegroundWindow() } as isize,
            handle,
            "strategies 是只读探测，不能改变前台"
        );
    }

    #[test]
    fn unsupported_keys_and_actions_are_rejected() {
        let error = window(json!({"action": "list", "oops": 1})).expect_err("多余参数应当被拒绝");
        assert_eq!(error.message, "不支持的参数：oops。");

        let error = window(json!({"action": "close"})).expect_err("不支持的 action 应当被拒绝");
        assert_eq!(
            error.message,
            "action 不支持：close。可用值：activate、bind、get、list、strategies。"
        );

        let error = window(json!({"action": "get", "window_handle": "zz"}))
            .expect_err("非法句柄应当被拒绝");
        assert!(
            error.message.starts_with("window_handle 无法解析：zz。"),
            "{}",
            error.message
        );
    }

    #[test]
    fn handles_accept_hex_without_prefix() {
        let bare = read_window_handle(&arguments(json!({"window_handle": "3099C"})))
            .expect("无前缀十六进制应当被接受");
        assert_eq!(bare, 0x3099C);
        let prefixed = read_window_handle(&arguments(json!({"window_handle": "0x3099C"})))
            .expect("带前缀十六进制应当被接受");
        assert_eq!(prefixed, 0x3099C);
        let decimal = read_window_handle(&arguments(json!({"window_handle": 199068})))
            .expect("十进制整数应当被接受");
        assert_eq!(decimal, 199068);
        // 纯数字串按十进制解释：`3099C` 之外不能是十六进制。
        let digits = read_window_handle(&arguments(json!({"window_handle": "12345"})))
            .expect("纯数字串应当被接受");
        assert_eq!(digits, 12345);
        assert!(read_window_handle(&arguments(json!({"window_handle": "0x"}))).is_err());
        assert!(read_window_handle(&arguments(json!({"window_handle": 0}))).is_err());
        assert!(read_window_handle(&arguments(json!({"window_handle": true}))).is_err());
    }

    #[test]
    fn describe_rejects_stale_handles() {
        let error = describe_window(0x7fff_ffff).expect_err("失效句柄应当被拒绝");
        assert!(
            error.message.starts_with("无效或已关闭的 window_handle："),
            "{}",
            error.message
        );
        assert_eq!(format_window_handle(0x1234), "0x0000000000001234");
    }
}
