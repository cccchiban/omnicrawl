//! Excel / WPS 的 COM 适配器。
//!
//! 目标应用已经打开时，`Marshal.GetActiveObject(ProgID)` 能从运行对象表（ROT）里拿到
//! 正在运行的实例，之后直接调 `Range.Value2`，不依赖窗口坐标、不抢前台。
//!
//! 放在 PowerShell 子进程里而不是本进程内，原因和 UIA 一样：COM 的 STA 线程模型、
//! `GetActiveObject` 的 .NET Framework 依赖、以及 provider 卡死时的超时回收，都更适合
//! 放在一次性子进程里处理；宿主进程只需要解析 JSON。

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use omnicrawl_controllers::json::python_dumps_compact;
use serde_json::{json, Value};

use super::super::error::ToolError;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const COM_TIMEOUT_SECONDS: u64 = 20;
const SCRIPT: &str = include_str!("data/windows_com.ps1");

/// 不同 Office 实现的 ProgID。顺序即探测顺序：先表格，再兼容旧版 WPS。
fn progids(kind: &str) -> Vec<&'static str> {
    match kind {
        "excel" => vec!["Excel.Application"],
        "wps" => vec![
            "KET.Application",
            "WPS.Application",
            "KWPS.Application",
            "KWPP.Application",
        ],
        _ => Vec::new(),
    }
}

/// 探测正在运行的实例；失败也返回结构化结果，策略层不需要区分「不可用」和「探测失败」。
pub fn probe(kind: &str) -> Value {
    if progids(kind).is_empty() {
        return json!({
            "available": false,
            "reason": format!("应用类型 {kind} 没有 Office COM 适配器。"),
        });
    }
    match run(json!({
        "kind": kind,
        "progids": progids(kind),
        "action": "probe",
    })) {
        Ok(detail) => {
            // 有实例不等于能读写：Excel 开着但没工作簿时，单元格动作仍然会失败。
            let has_workbook = detail
                .get("active_workbook")
                .and_then(Value::as_str)
                .map(|name| !name.is_empty())
                .unwrap_or(false);
            json!({
                "available": has_workbook,
                "detail": detail,
                "reason": if has_workbook {
                    None
                } else {
                    Some("Office 实例已找到，但没有活动工作簿；先打开目标工作簿再读写单元格。")
                },
            })
        }
        Err(error) => json!({"available": false, "reason": error.message}),
    }
}

pub fn cell_get(kind: &str, sheet: Option<&str>, cell: &str) -> Result<Value, ToolError> {
    run(json!({
        "kind": kind,
        "progids": progids(kind),
        "action": "get_cell",
        "sheet": sheet,
        "cell": cell,
    }))
}

pub fn cell_set(
    kind: &str,
    sheet: Option<&str>,
    cell: &str,
    value: &Value,
) -> Result<Value, ToolError> {
    run(json!({
        "kind": kind,
        "progids": progids(kind),
        "action": "set_cell",
        "sheet": sheet,
        "cell": cell,
        "value": value,
    }))
}

fn run(request: Value) -> Result<Value, ToolError> {
    let Some(executable) = super::control::find_powershell() else {
        return Err(ToolError::new(
            "未找到 Windows PowerShell，无法调用 Excel/WPS 的 COM 接口。",
        ));
    };
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(python_dumps_compact(&request).as_bytes());

    let first = run_with(&executable, &encoded);
    let error = match first {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    // 32 位 Office 的 COM 对象对 64 位 PowerShell 不可见：第一次 GetActiveObject
    // 会报「没有找到正在运行的实例」。此时换 SysWOW64 的 32 位 PowerShell 再试一次。
    if !should_retry_x86(&error.message) {
        return Err(error);
    }
    let Some(x86) = find_powershell_x86() else {
        return Err(error);
    };
    match run_with(&x86, &encoded) {
        Ok(value) => Ok(value),
        Err(second) => Err(ToolError::new(format!(
            "{}；32 位 PowerShell 也失败：{}",
            error.message, second.message
        ))),
    }
}

fn run_with(executable: &Path, encoded: &str) -> Result<Value, ToolError> {
    let mut child = Command::new(executable)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            // Excel/WPS 的自动化对象要求 STA；Windows PowerShell 5.1 默认就是 STA，
            // 这里显式写出来，避免宿主换 PowerShell 7 时行为漂移。
            "-STA",
            "-Command",
            SCRIPT,
        ])
        .env("OMNICRAWL_COM_REQUEST_B64", encoded)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| ToolError::new(format!("启动 Office COM 桥失败：{error}")))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(COM_TIMEOUT_SECONDS) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ToolError::new(format!(
                        "Office COM 操作超过 {COM_TIMEOUT_SECONDS} 秒，已终止子进程。"
                    )));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                return Err(ToolError::new(format!("等待 Office COM 进程失败：{error}")));
            }
        }
    }

    let output = child
        .wait_with_output()
        .map_err(|error| ToolError::new(format!("读取 Office COM 结果失败：{error}")))?;
    parse_output(&output)
}

fn find_powershell_x86() -> Option<PathBuf> {
    let windir = std::env::var_os("WINDIR")?;
    let path = PathBuf::from(windir)
        .join("SysWOW64")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    path.is_file().then_some(path)
}

fn should_retry_x86(message: &str) -> bool {
    [
        "没有找到正在运行的",
        "80040154",
        "没有注册类",
        "Class not registered",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn parse_output(output: &std::process::Output) -> Result<Value, ToolError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw = stdout.trim().trim_start_matches('\u{feff}');
    let payload: Value = serde_json::from_str(raw).map_err(|_| {
        let detail = if stderr.trim().is_empty() {
            raw
        } else {
            stderr.trim()
        };
        ToolError::new(format!("Office COM 未返回有效 JSON。诊断：{detail}"))
    })?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("未知 Office COM 错误");
        return Err(ToolError::new(format!("Office COM 操作失败：{message}")));
    }
    match payload.get("result") {
        Some(Value::Object(map)) => Ok(Value::Object(map.clone())),
        _ => Err(ToolError::new("Office COM 未返回结构化结果。")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_apps_have_progids() {
        assert_eq!(progids("excel"), vec!["Excel.Application"]);
        assert!(progids("wps").contains(&"KET.Application"));
        assert!(progids("generic").is_empty());
    }

    #[test]
    fn x86_retry_is_limited_to_missing_com_instances() {
        assert!(should_retry_x86("没有找到正在运行的 excel 实例"));
        assert!(should_retry_x86("Class not registered (80040154)"));
        assert!(!should_retry_x86("没有活动工作簿"));
        assert!(!should_retry_x86("单元格地址不能为空"));
    }

    #[test]
    fn unknown_app_probe_is_unavailable() {
        let value = probe("generic");
        assert_eq!(value["available"], false);
    }
}
