//! 浏览器 DevTools 适配器：从进程命令行找 `--remote-debugging-port`，用 CDP 操作页面。
//!
//! 浏览器不是 COM 服务器，不能像 Excel 那样 `GetActiveObject`。Chromium 系（Chrome / Edge /
//! WebView2）的统一入口是 DevTools 协议：启动时开一个本地调试端口，`/json/list` 列出页面，
//! 再用 WebSocket 发 `Runtime.evaluate`。没有调试端口时只能退回 UIA，不能假装能连。
//!
//! WebSocket 放在 PowerShell 子进程里：`ClientWebSocket` 随 .NET 提供，宿主不必为一个
//! 适配器引入新的 WS 依赖；一次调用一个子进程，也天然隔离了页面卡死。

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use omnicrawl_controllers::json::python_dumps_compact;
use serde_json::{json, Value};

use super::super::error::ToolError;
use super::target::Target;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PROBE_TIMEOUT_SECONDS: u64 = 4;
const CDP_TIMEOUT_MS: u64 = 8_000;
const SCRIPT: &str = include_str!("data/windows_cdp.ps1");

/// 探测结果：`available=false` 时 `reason` 直接告诉用户缺什么，不返回空数组让模型猜。
pub fn probe(target: &Target) -> Value {
    if target.app_kind() != "browser" {
        return json!({
            "available": false,
            "reason": "目标进程不是浏览器。",
        });
    }
    if !supports_devtools(&target.process_name) {
        return json!({
            "available": false,
            "reason": format!(
                "{} 不是 Chromium 系浏览器，当前适配器只支持 Chrome/Edge/Brave/Opera/Vivaldi/Chromium 的 DevTools。",
                target.process_name
            ),
        });
    }
    match endpoint(target.process_id) {
        Ok(endpoint) => match pages(endpoint.port) {
            Ok(pages) => json!({
                "available": !pages.is_empty(),
                "port": endpoint.port,
                "pages": pages,
                "reason": if pages.is_empty() { Some("调试端口已开，但没有 page 目标。") } else { None },
            }),
            Err(reason) => json!({
                "available": false,
                "port": endpoint.port,
                "reason": reason,
            }),
        },
        Err(reason) => json!({
            "available": false,
            "reason": reason,
            "setup": setup_hint(&target.process_name),
        }),
    }
}

/// 页面列表：`/json/list` 只读，不建立 WebSocket，失败也不会影响浏览器。
pub fn pages(port: u16) -> Result<Vec<Value>, String> {
    let url = format!("http://127.0.0.1:{port}/json/list");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_millis(800)))
        .timeout_recv_response(Some(Duration::from_millis(800)))
        .timeout_recv_body(Some(Duration::from_millis(800)))
        .build()
        .into();
    let response = agent.get(&url).call().map_err(|error| {
        format!("DevTools 端口 {port} 连不上：{error}。浏览器可能已退出，或端口被别的进程占用。")
    })?;
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .read_to_string()
        .map_err(|error| format!("读取 DevTools 页面列表失败：{error}"))?;
    if status >= 400 {
        return Err(format!("DevTools 返回 HTTP {status}：{body}"));
    }
    let raw: Vec<Value> = serde_json::from_str(&body)
        .map_err(|error| format!("DevTools 页面列表不是合法 JSON：{error}"))?;
    Ok(raw
        .into_iter()
        .filter(|page| page.get("type").and_then(Value::as_str) == Some("page"))
        .map(|page| {
            json!({
                "id": page.get("id").cloned().unwrap_or(Value::Null),
                "title": page.get("title").cloned().unwrap_or(Value::Null),
                "url": page.get("url").cloned().unwrap_or(Value::Null),
                "web_socket_debugger_url": page.get("webSocketDebuggerUrl").cloned().unwrap_or(Value::Null),
            })
        })
        .collect())
}

/// 在选定页面里执行一段 JS；返回 `{page, value}`。
pub fn run(
    target: &Target,
    action: &str,
    page_id: Option<&str>,
    url_contains: Option<&str>,
    selector: Option<&str>,
    expression: Option<&str>,
    text: Option<&str>,
    max_chars: i64,
) -> Result<Value, ToolError> {
    if !supports_devtools(&target.process_name) {
        return Err(ToolError::new(format!(
            "needs_setup：{} 不是 Chromium 系浏览器，当前适配器只支持 DevTools；请改用 UIA 或窗口消息。",
            target.process_name
        )));
    }
    let endpoint = endpoint(target.process_id).map_err(|reason| {
        ToolError::new(format!(
            "needs_setup：{reason} {}",
            setup_hint(&target.process_name)
        ))
    })?;
    let pages = pages(endpoint.port).map_err(ToolError::new)?;
    if action == "browser_pages" {
        return Ok(json!({"action": action, "port": endpoint.port, "pages": pages}));
    }
    let page = select_page(&pages, page_id, url_contains)?;
    let ws_url = page
        .get("web_socket_debugger_url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::new("选中的页面没有 WebSocket 调试地址，无法执行 CDP 命令。"))?;

    let expression = build_expression(action, selector, expression, text)?;
    let value = evaluate(ws_url, &expression)?;
    let value = if action == "browser_text" {
        truncate_text(value, max_chars)
    } else {
        value
    };
    Ok(json!({
        "action": action,
        "port": endpoint.port,
        "page": {
            "id": page.get("id").cloned().unwrap_or(Value::Null),
            "title": page.get("title").cloned().unwrap_or(Value::Null),
            "url": page.get("url").cloned().unwrap_or(Value::Null),
        },
        "value": value,
    }))
}

fn build_expression(
    action: &str,
    selector: Option<&str>,
    expression: Option<&str>,
    text: Option<&str>,
) -> Result<String, ToolError> {
    let selector_json =
        selector.map(|value| serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()));
    match action {
        "browser_text" => Ok(match selector_json {
            Some(selector) => format!(
                "(() => {{ const el = document.querySelector({selector}); return el ? (el.innerText || el.textContent || '') : null; }})()"
            ),
            None => "(() => document.body ? document.body.innerText : '')()".to_string(),
        }),
        "browser_eval" => {
            let expression = expression.unwrap_or_default().trim();
            if expression.is_empty() {
                return Err(ToolError::new("browser_eval 需要非空的 expression。"));
            }
            Ok(expression.to_string())
        }
        "browser_click" => {
            let Some(selector) = selector_json else {
                return Err(ToolError::new("browser_click 需要 selector。"));
            };
            Ok(format!(
                "(() => {{ const el = document.querySelector({selector}); if (!el) return {{found:false}}; el.click(); return {{found:true}}; }})()"
            ))
        }
        "browser_type" => {
            let Some(selector) = selector_json else {
                return Err(ToolError::new("browser_type 需要 selector。"));
            };
            let text = text.unwrap_or_default();
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
            Ok(format!(
                "(() => {{ const el = document.querySelector({selector}); if (!el) return {{found:false}}; el.focus(); const v = {text_json}; if ('value' in el) {{ el.value = v; }} else {{ el.textContent = v; }} el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); return {{found:true, value: ('value' in el ? el.value : el.textContent)}}; }})()"
            ))
        }
        other => Err(ToolError::new(format!("不支持的浏览器动作：{other}"))),
    }
}

fn evaluate(ws_url: &str, expression: &str) -> Result<Value, ToolError> {
    let Some(executable) = super::control::find_powershell() else {
        return Err(ToolError::new(
            "未找到 Windows PowerShell，无法建立 DevTools WebSocket。",
        ));
    };
    let request = json!({
        "url": ws_url,
        "expression": expression,
        "timeout_ms": CDP_TIMEOUT_MS,
    });
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(python_dumps_compact(&request).as_bytes());
    let mut child = Command::new(&executable)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            SCRIPT,
        ])
        .env("OMNICRAWL_CDP_REQUEST_B64", encoded)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| ToolError::new(format!("启动 DevTools 桥失败：{error}")))?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > Duration::from_millis(CDP_TIMEOUT_MS + 4_000) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ToolError::new("DevTools 调用超时，已终止子进程。"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(ToolError::new(format!("等待 DevTools 进程失败：{error}"))),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| ToolError::new(format!("读取 DevTools 结果失败：{error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw = stdout.trim().trim_start_matches('\u{feff}');
    let payload: Value = serde_json::from_str(raw).map_err(|_| {
        let detail = if stderr.trim().is_empty() {
            raw
        } else {
            stderr.trim()
        };
        ToolError::new(format!("DevTools 未返回有效 JSON。诊断：{detail}"))
    })?;
    if payload.get("ok").and_then(Value::as_bool) != Some(true) {
        let message = payload
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("未知 DevTools 错误");
        return Err(ToolError::new(format!("DevTools 执行失败：{message}")));
    }
    // 只取 CDP 的 `result.result.value`：外层还有 type/description，直接返回会让
    // browser_text 拿到对象而不是字符串，max_chars 也就无从截断。
    Ok(payload
        .get("result")
        .and_then(|result| result.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

fn select_page(
    pages: &[Value],
    page_id: Option<&str>,
    url_contains: Option<&str>,
) -> Result<Value, ToolError> {
    if let Some(id) = page_id {
        if let Some(page) = pages
            .iter()
            .find(|page| page.get("id").and_then(Value::as_str) == Some(id))
        {
            return Ok(page.clone());
        }
        return Err(ToolError::new(format!(
            "没有 id 为 {id} 的页面；先用 browser_pages 看当前页面列表。"
        )));
    }
    if let Some(needle) = url_contains {
        if let Some(page) = pages.iter().find(|page| {
            page.get("url")
                .and_then(Value::as_str)
                .map(|url| url.contains(needle))
                .unwrap_or(false)
        }) {
            return Ok(page.clone());
        }
        return Err(ToolError::new(format!(
            "没有 URL 包含「{needle}」的页面；先用 browser_pages 看当前页面列表。"
        )));
    }
    pages
        .first()
        .cloned()
        .ok_or_else(|| ToolError::new("浏览器没有可用的 page 目标。"))
}

fn truncate_text(value: Value, max_chars: i64) -> Value {
    let Some(text) = value.as_str() else {
        return value;
    };
    let maximum = max_chars.max(1) as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= maximum {
        return Value::from(text);
    }
    let head: String = chars[..maximum.saturating_sub(1)].iter().collect();
    Value::from(format!("{head}…"))
}

struct Endpoint {
    port: u16,
}

fn endpoint(process_id: u32) -> Result<Endpoint, String> {
    let command_line = process_command_line(process_id)?;
    let port = parse_debug_port(&command_line)
        .ok_or_else(|| "进程命令行里没有可用的 --remote-debugging-port。".to_string())?;
    Ok(Endpoint { port })
}

fn process_command_line(process_id: u32) -> Result<String, String> {
    let Some(executable) = super::control::find_powershell() else {
        return Err("未找到 Windows PowerShell，无法读取浏览器进程命令行。".to_string());
    };
    let script = format!(
        "$p = Get-CimInstance Win32_Process -Filter 'ProcessId={process_id}' -ErrorAction SilentlyContinue; if ($null -ne $p) {{ [Console]::Out.Write([string]$p.CommandLine) }}"
    );
    let mut child = Command::new(&executable)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| format!("读取进程命令行失败：{error}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > Duration::from_secs(PROBE_TIMEOUT_SECONDS) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("读取浏览器命令行超时。".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(format!("等待进程命令行失败：{error}")),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("读取进程命令行输出失败：{error}"))?;
    let text = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_start_matches('\u{feff}')
        .to_string();
    if text.is_empty() {
        return Err("读不到浏览器进程命令行（可能权限不足）。".to_string());
    }
    Ok(text)
}

/// 从命令行里取调试端口。支持 `--remote-debugging-port=9222` 与空格分隔两种写法。
fn parse_debug_port(command_line: &str) -> Option<u16> {
    let tokens: Vec<&str> = command_line
        .split_whitespace()
        .map(|token| token.trim_matches('"').trim_matches('\''))
        .collect();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if token == "--remote-debugging-pipe" {
            return None;
        }
        if let Some(value) = token.strip_prefix("--remote-debugging-port=") {
            return value
                .trim_matches('"')
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0);
        }
        if token == "--remote-debugging-port" {
            if let Some(value) = tokens.get(index + 1) {
                return value.parse::<u16>().ok().filter(|port| *port != 0);
            }
        }
        index += 1;
    }
    None
}

fn supports_devtools(process_name: &str) -> bool {
    matches!(
        process_name.trim().to_ascii_lowercase().as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "brave.exe"
            | "opera.exe"
            | "vivaldi.exe"
            | "chromium.exe"
            | "msedgewebview2.exe"
    )
}

fn setup_hint(process_name: &str) -> String {
    if process_name.eq_ignore_ascii_case("msedgewebview2.exe") {
        "WebView2 需要在宿主应用启动前设置 WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222，重启应用后再试。".to_string()
    } else {
        "请用 --remote-debugging-port=9222 启动 Chrome/Edge；新版 Chrome 还要求同时指定独立的 --user-data-dir。重启浏览器后再试。".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_port_spellings() {
        assert_eq!(
            parse_debug_port("chrome.exe --remote-debugging-port=9222 --user-data-dir=C:\\tmp"),
            Some(9222)
        );
        assert_eq!(
            parse_debug_port("msedge.exe --remote-debugging-port 9333"),
            Some(9333)
        );
        assert_eq!(
            parse_debug_port("chrome.exe --remote-debugging-port=0"),
            None
        );
        assert_eq!(parse_debug_port("chrome.exe --remote-debugging-pipe"), None);
        assert_eq!(parse_debug_port("chrome.exe"), None);
    }

    #[test]
    fn only_chromium_family_supports_devtools() {
        assert!(supports_devtools("chrome.exe"));
        assert!(supports_devtools("msedge.exe"));
        assert!(supports_devtools("msedgewebview2.exe"));
        assert!(!supports_devtools("firefox.exe"));
        assert!(!supports_devtools("iexplore.exe"));
    }

    #[test]
    fn builds_safe_selector_expressions() {
        let expression =
            build_expression("browser_click", Some("button[data-x=\"1\"]"), None, None)
                .expect("表达式应当生成");
        assert!(expression.contains("querySelector"));
        assert!(expression.contains("\\\"1\\\""));
        assert!(build_expression("browser_click", None, None, None).is_err());
        assert!(build_expression("browser_eval", None, Some("1+1"), None).is_ok());
    }
}
