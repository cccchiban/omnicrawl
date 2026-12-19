//! `windows_control`：通过 Windows PowerShell 的 UI Automation 定位与操作控件。
//!
//! 常驻进程与一次性入口共享 UI Automation 实现。
//! `tree` 动作把整个窗口的控件树压成缩进文本返回：语义结构一次到位，比截图省得多，
//! 也比逐节点 JSON 省得多。其余动作在结果里带 `state`（值、勾选态、可用 pattern），
//! 核对效果读它即可，截图改为 `screenshot: true` 显式索取。

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use base64::Engine;
use omnicrawl_controllers::json::{python_dumps, python_dumps_compact};
use serde_json::{json, Map, Value};

use super::super::error::ToolError;
use super::super::paths::WorkspacePaths;
use super::args::{
    ensure_allowed_keys, read_action, read_bool, read_bounded_int, read_optional_bounded_int,
    read_optional_text, read_window_handle,
};
use super::browser;
use super::com;
use super::screenshot::{snapshot_attachments_for, DesktopOutcome};
use super::target::Target;

const MAX_CONTROL_RESULTS: i64 = 100;
const MAX_CONTROL_TEXT_CHARS: i64 = 8_192;
const UI_AUTOMATION_TIMEOUT_SECONDS: u64 = 30;

/// 子进程运行时不新开控制台窗口（本模块整体只在 Windows 编译）。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 控件树的节点上限：默认 200 已能覆盖绝大多数窗口，上限留给大表格/长列表。
const DEFAULT_TREE_NODES: i64 = 200;
const MAX_TREE_NODES: i64 = 1_000;
const DEFAULT_TREE_DEPTH: i64 = 6;
const MAX_TREE_DEPTH: i64 = 20;
/// 单行长度上限：控件名偶尔带整段正文，不截断会把一条树行撑成一篇文字。
const MAX_TREE_LINE_CHARS: usize = 176;
const MAX_TREE_NAME_CHARS: usize = 80;
const MAX_TREE_VALUE_CHARS: usize = 80;

const CONTROL_TYPES: [&str; 39] = [
    "button",
    "checkbox",
    "combobox",
    "edit",
    "hyperlink",
    "list",
    "listitem",
    "menu",
    "menuitem",
    "radiobutton",
    "tab",
    "tabitem",
    "text",
    "tree",
    "treeitem",
    "window",
    "pane",
    "document",
    "custom",
    "group",
    // 以下类型由 `tree` 上报，白名单必须能收下它们，否则模型看得到却定位不了。
    "calendar",
    "image",
    "slider",
    "spinner",
    "progressbar",
    "splitbutton",
    "scrollbar",
    "table",
    "datagrid",
    "dataitem",
    "header",
    "headeritem",
    "menubar",
    "toolbar",
    "statusbar",
    "tooltip",
    "thumb",
    "separator",
    "titlebar",
];

const UIA_SCRIPT: &str = concat!(
    include_str!("data/windows_uia_funcs.ps1"),
    "\n",
    include_str!("data/windows_uia.ps1")
);

const ACTIONS: [&str; 13] = [
    "list",
    "tree",
    "invoke",
    "set_value",
    "get_value",
    "select",
    "toggle",
    "focus",
    "browser_pages",
    "browser_text",
    "browser_eval",
    "browser_click",
    "browser_type",
];

const ALLOWED_KEYS: [&str; 24] = [
    "element_id",
    "tree_rev",
    "diff",
    "settle_ms",
    "action",
    "window_handle",
    "name",
    "automation_id",
    "class_name",
    "control_type",
    "index",
    "value",
    "max_results",
    "max_depth",
    "screenshot",
    // 策略路由：auto 先按应用类型选 UIA/Office/DevTools，再按可用性回退。
    "strategy",
    // Office COM：单元格地址与工作表名。
    "cell",
    "sheet",
    // 浏览器 DevTools：选择器、任意表达式、输入文本、页面选择与读取上限。
    "selector",
    "expression",
    "text",
    "page_id",
    "url_contains",
    "max_chars",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    Auto,
    Uia,
    Office,
    Browser,
}

impl Strategy {
    fn parse(value: Option<&Value>) -> Result<Self, ToolError> {
        let raw = match value {
            None | Some(Value::Null) => return Ok(Self::Auto),
            Some(Value::String(text)) => text.trim().to_ascii_lowercase(),
            Some(_) => return Err(ToolError::new("strategy 必须是字符串。")),
        };
        match raw.as_str() {
            "" | "auto" => Ok(Self::Auto),
            "uia" => Ok(Self::Uia),
            "office" | "excel" | "wps" => Ok(Self::Office),
            "browser" | "devtools" => Ok(Self::Browser),
            other => Err(ToolError::new(format!(
                "strategy 不支持：{other}。可用值：auto、uia、office、browser。"
            ))),
        }
    }
}

pub fn windows_control(
    paths: &WorkspacePaths,
    arguments: &Map<String, Value>,
) -> Result<DesktopOutcome, ToolError> {
    let _dpi = super::ffi::DpiGuard::enter();
    let max = super::observe::settle_ms(arguments)?;
    let (mut payload, want_screenshot) = operation(arguments)?;
    let handle = read_window_handle(arguments)?;
    if matches!(
        payload["action"].as_str(),
        Some(
            "invoke"
                | "toggle"
                | "select"
                | "focus"
                | "set_value"
                | "browser_click"
                | "browser_type"
                | "browser_eval"
        )
    ) {
        let (settled, waited) = if payload["strategy"] == "uia" && super::uia_worker::enabled() {
            super::uia_worker::settle(handle, max)
        } else {
            super::observe::settle_window(Some(handle), max)
        };
        payload["settled"] = json!(settled);
        payload["waited_ms"] = json!(waited);
    }
    // 默认不附图：`tree` 的语义结构、其余动作的 `state` 回读都已足够核对，截图是可选的开销。
    let images = if want_screenshot {
        snapshot_attachments_for(paths, &mut payload, Some(handle))
    } else {
        Vec::new()
    };
    Ok(DesktopOutcome {
        output: python_dumps(&payload, 2),
        images,
    })
}

fn operation(arguments: &Map<String, Value>) -> Result<(Value, bool), ToolError> {
    ensure_allowed_keys(arguments, &ALLOWED_KEYS)?;
    let action = read_action(arguments, &ACTIONS)?;
    let strategy = Strategy::parse(arguments.get("strategy"))?;
    let window_handle = read_window_handle(arguments)?;
    let name = read_optional_text(arguments, "name", 512)?;
    let automation_id = read_optional_text(arguments, "automation_id", 512)?;
    let class_name = read_optional_text(arguments, "class_name", 512)?;
    let control_type = read_control_type(arguments)?;
    let cell = read_optional_text(arguments, "cell", 32)?;
    let sheet = read_optional_text(arguments, "sheet", 128)?;
    let selector = read_optional_text(arguments, "selector", 1_024)?;
    let expression = read_optional_text(arguments, "expression", 8_192)?;
    let text = read_optional_text(arguments, "text", MAX_CONTROL_TEXT_CHARS as usize)?;
    let page_id = read_optional_text(arguments, "page_id", 256)?;
    let url_contains = read_optional_text(arguments, "url_contains", 2_048)?;
    let max_chars = read_bounded_int(arguments, "max_chars", 8_000, 1, 200_000, false)?;

    let is_tree = action == "tree";
    let is_browser = action.starts_with("browser_");
    let is_office = cell.is_some() && matches!(action.as_str(), "get_value" | "set_value");
    let element_id = read_optional_text(arguments, "element_id", 64)?;
    let tree_rev = read_optional_text(arguments, "tree_rev", 64)?;
    let diff = read_bool(arguments, "diff", true)?;
    if provided(arguments, "diff") && !is_tree {
        return Err(ToolError::new("diff 只用于 tree。"));
    }
    if (arguments.get("element_id").is_some_and(|v| !v.is_null()) && element_id.is_none())
        || (arguments.get("tree_rev").is_some_and(|v| !v.is_null()) && tree_rev.is_none())
    {
        return Err(ToolError::new("element_id 和 tree_rev 不能为空。"));
    }
    if (element_id.is_some() || tree_rev.is_some())
        && (is_tree || action == "list" || is_office || is_browser)
    {
        return Err(ToolError::new(
            "element_id 和 tree_rev 仅用于 UIA 控件动作。",
        ));
    }

    // tree 从窗口根开始遍历，定位条件与它无关，给了也只会误导。
    if is_tree {
        for key in [
            "name",
            "automation_id",
            "class_name",
            "control_type",
            "index",
            "value",
            "cell",
            "sheet",
            "selector",
            "expression",
            "text",
            "page_id",
            "url_contains",
        ] {
            if provided(arguments, key) {
                return Err(ToolError::new(
                    "tree 动作遍历整个窗口，不接受定位条件或浏览器/单元格参数。",
                ));
            }
        }
    }

    // browser_pages 只列页面，不接受任何定位/执行参数。
    if action == "browser_pages" {
        for key in [
            "name",
            "automation_id",
            "class_name",
            "control_type",
            "index",
            "value",
            "cell",
            "sheet",
            "selector",
            "expression",
            "text",
            "page_id",
            "url_contains",
            "max_chars",
        ] {
            if provided(arguments, key) {
                return Err(ToolError::new(
                    "browser_pages 只列页面，不接受定位、表达式或输入文本。",
                ));
            }
        }
    }

    if action != "set_value" && provided(arguments, "value") {
        return Err(ToolError::new("只有 set_value 操作支持 value 参数。"));
    }
    if action != "browser_type" && provided(arguments, "text") {
        return Err(ToolError::new("只有 browser_type 操作支持 text 参数。"));
    }
    if action != "browser_eval" && provided(arguments, "expression") {
        return Err(ToolError::new(
            "只有 browser_eval 操作支持 expression 参数。",
        ));
    }
    if action != "get_value" && action != "set_value" && provided(arguments, "cell") {
        return Err(ToolError::new(
            "只有 get_value / set_value 支持 cell 参数。",
        ));
    }
    if provided(arguments, "sheet") && !provided(arguments, "cell") {
        return Err(ToolError::new("sheet 只能和 cell 一起使用。"));
    }
    if !matches!(
        action.as_str(),
        "browser_text" | "browser_click" | "browser_type"
    ) && provided(arguments, "selector")
    {
        return Err(ToolError::new(
            "selector 只用于 browser_text / browser_click / browser_type。",
        ));
    }
    if !is_browser && (provided(arguments, "page_id") || provided(arguments, "url_contains")) {
        return Err(ToolError::new("page_id / url_contains 只用于浏览器动作。"));
    }
    if action != "browser_text" && provided(arguments, "max_chars") {
        return Err(ToolError::new("max_chars 只用于 browser_text。"));
    }

    if action == "get_value"
        && cell.is_none()
        && element_id.is_none()
        && name.is_none()
        && automation_id.is_none()
        && class_name.is_none()
        && control_type.is_none()
    {
        return Err(ToolError::new("get_value 需要 cell（例如 A1）。"));
    }
    if strategy == Strategy::Office && !is_office {
        return Err(ToolError::new(
            "strategy=office 只适用于 Excel/WPS 的 get_value / set_value+cell。",
        ));
    }
    if strategy == Strategy::Browser && !is_browser {
        return Err(ToolError::new("strategy=browser 只适用于 browser_* 动作。"));
    }
    if strategy == Strategy::Uia && is_office {
        return Err(ToolError::new(
            "strategy=uia 不支持 cell；单元格读写请用 strategy=office 或 auto。",
        ));
    }
    if strategy == Strategy::Uia && is_browser {
        return Err(ToolError::new(
            "strategy=uia 不支持 browser_* 动作；网页内容用 strategy=auto/browser，UIA 只用于窗口控件。",
        ));
    }

    let has_selector = element_id.is_some()
        || name.is_some()
        || automation_id.is_some()
        || class_name.is_some()
        || control_type.is_some();
    let needs_uia_selector = matches!(
        action.as_str(),
        "invoke" | "select" | "toggle" | "focus" | "set_value"
    ) && !is_office;
    if needs_uia_selector && !has_selector {
        return Err(ToolError::new(
            "控件操作必须至少提供 name、automation_id、class_name 或 control_type 之一作为定位条件。",
        ));
    }
    if action == "browser_click" && selector.is_none() {
        return Err(ToolError::new("browser_click 需要 selector。"));
    }
    if action == "browser_type" && (selector.is_none() || text.is_none()) {
        return Err(ToolError::new("browser_type 需要 selector 与 text。"));
    }
    if action == "browser_eval" && expression.is_none() {
        return Err(ToolError::new("browser_eval 需要非空的 expression。"));
    }

    let index = if is_tree {
        None
    } else {
        read_optional_bounded_int(arguments, "index", 0, MAX_CONTROL_RESULTS - 1)?
    };
    let (max_results, max_depth) = match action.as_str() {
        "list" => (
            read_bounded_int(arguments, "max_results", 30, 1, MAX_CONTROL_RESULTS, true)?,
            0,
        ),
        "tree" => (
            read_bounded_int(
                arguments,
                "max_results",
                DEFAULT_TREE_NODES,
                1,
                MAX_TREE_NODES,
                true,
            )?,
            read_bounded_int(
                arguments,
                "max_depth",
                DEFAULT_TREE_DEPTH,
                0,
                MAX_TREE_DEPTH,
                true,
            )?,
        ),
        _ => (0, 0),
    };

    let value = if action == "set_value" {
        match arguments.get("value") {
            Some(Value::String(text)) => {
                if text.chars().count() as i64 > MAX_CONTROL_TEXT_CHARS {
                    return Err(ToolError::new(format!(
                        "value 不能超过 {MAX_CONTROL_TEXT_CHARS} 个字符。"
                    )));
                }
                Some(Value::String(text.clone()))
            }
            // 单元格允许数字/布尔：Value2 接受标量，字符串会把 123 写成文本。
            Some(value @ (Value::Number(_) | Value::Bool(_))) if cell.is_some() => {
                Some(value.clone())
            }
            _ => {
                return Err(ToolError::new(
                    "set_value 的 value 必须是字符串；Excel/WPS 单元格也接受数字或布尔。",
                ))
            }
        }
    } else {
        None
    };

    let screenshot = read_bool(arguments, "screenshot", false)?;

    if is_office {
        let target = Target::resolve(window_handle)?;
        if (target.app_kind() != "excel" && target.app_kind() != "wps") || !target.supports_cells()
        {
            return Err(ToolError::new(format!(
                "目标进程 {} 不是 Excel/WPS 表格，无法用单元格接口；改用 UIA 定位控件。",
                target.process_name
            )));
        }
        let mut attempts = Vec::new();
        match office_operation(
            &target,
            &action,
            cell.as_deref().unwrap_or_default(),
            sheet.as_deref(),
            value.as_ref(),
        ) {
            Ok(payload) => return Ok((payload, screenshot)),
            Err(error) => {
                attempts.push(json!({"strategy":"office_com","ok":false,"error":error.message}));
                // 只对 set_value 做 UIA 回退：get_value 没有等价的 UIA 动作。
                if action == "set_value" && has_selector && strategy == Strategy::Auto {
                    match run_ui_automation(json!({
                        "action": "set_value",
                        "window_handle": window_handle,
                        "name": name,
                        "automation_id": automation_id,
                        "class_name": class_name,
                        "control_type": control_type,
                        "index": index,
                        "value": value,
                        "max_results": 0,
                        "max_depth": 0,
                    })) {
                        Ok(result) => {
                            let mut payload = result;
                            mark_strategy(&mut payload, "uia", Some(&target));
                            insert_attempts(&mut payload, attempts);
                            return Ok((payload, screenshot));
                        }
                        Err(uia_error) => {
                            attempts.push(json!({
                                "strategy": "uia",
                                "ok": false,
                                "error": uia_error.message,
                            }));
                        }
                    }
                }
                return Err(ToolError::new(format!(
                    "Office COM 失败，且没有成功的 UIA 回退：{}",
                    attempts_text(&attempts)
                )));
            }
        }
    }

    if is_browser {
        let target = Target::resolve(window_handle)?;
        if target.app_kind() != "browser" {
            return Err(ToolError::new(format!(
                "目标进程 {} 不是浏览器，无法使用 DevTools；先用 windows_window action=strategies 看可用通道。",
                target.process_name
            )));
        }
        let payload = browser::run(
            &target,
            &action,
            page_id.as_deref(),
            url_contains.as_deref(),
            selector.as_deref(),
            expression.as_deref(),
            text.as_deref(),
            max_chars,
        )?;
        let mut payload = payload;
        mark_strategy(&mut payload, "browser_devtools", Some(&target));
        return Ok((payload, screenshot));
    }

    // 到这里只剩 UIA。显式 strategy=office/browser 已在上面排除。
    let result = run_ui_automation(json!({
        "element_id":element_id,"tree_rev":tree_rev,"diff":diff,"explicit_diff":provided(arguments,"diff") && diff,
        "action": action,
        "window_handle": window_handle,
        "name": name,
        "automation_id": automation_id,
        "class_name": class_name,
        "control_type": control_type,
        "index": index,
        "value": value,
        "max_results": max_results,
        "max_depth": max_depth,
    }))?;
    if is_tree {
        let mut payload = result;
        mark_strategy(&mut payload, "uia", None);
        return Ok((payload, false));
    }
    let mut payload = result;
    mark_strategy(&mut payload, "uia", None);
    Ok((payload, screenshot))
}

fn provided(arguments: &Map<String, Value>, key: &str) -> bool {
    match arguments.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(_) => true,
    }
}

fn office_operation(
    target: &Target,
    action: &str,
    cell: &str,
    sheet: Option<&str>,
    value: Option<&Value>,
) -> Result<Value, ToolError> {
    let kind = target.app_kind();
    let detail = match action {
        "get_value" => com::cell_get(kind, sheet, cell)?,
        "set_value" => {
            let Some(value) = value else {
                return Err(ToolError::new("set_value 缺少 value。"));
            };
            com::cell_set(kind, sheet, cell, value)?
        }
        other => return Err(ToolError::new(format!("Office COM 不支持动作：{other}"))),
    };
    let mut payload = detail;
    mark_strategy(&mut payload, "office_com", Some(target));
    Ok(payload)
}

fn mark_strategy(payload: &mut Value, strategy: &str, target: Option<&Target>) {
    if let Value::Object(map) = payload {
        map.insert("strategy".to_string(), Value::from(strategy));
        if let Some(target) = target {
            map.insert(
                "window".to_string(),
                Value::from(super::window::format_window_handle(target.handle)),
            );
            map.insert("process".to_string(), target.process_json());
        }
    }
}

fn insert_attempts(payload: &mut Value, attempts: Vec<Value>) {
    if attempts.is_empty() {
        return;
    }
    if let Value::Object(map) = payload {
        map.insert("attempts".to_string(), Value::Array(attempts));
    }
}

fn attempts_text(attempts: &[Value]) -> String {
    attempts
        .iter()
        .map(|attempt| {
            let strategy = attempt
                .get("strategy")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let error = attempt
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            format!("{strategy}: {error}")
        })
        .collect::<Vec<_>>()
        .join("；")
}

/// 把控件树压成缩进文本：一行一个控件，只留模型定位与判断要用的字段。
///
/// 逐节点 JSON 一组括号就几十字节，一条树行十几字节，同样一屏差一个数量级。
pub(super) fn render_tree(result: Value, window_handle: isize, max_depth: i64) -> Value {
    // PowerShell 5.1 把单元素数组压成裸对象：只剩一个控件时 `nodes` 不是数组。
    let nodes: Vec<Value> = match result.get("nodes") {
        Some(Value::Array(items)) => items.clone(),
        Some(value @ Value::Object(_)) => vec![value.clone()],
        _ => Vec::new(),
    };
    let mut lines: Vec<String> = Vec::with_capacity(nodes.len());
    let mut actionable = 0usize;
    for node in &nodes {
        let line = tree_line(node);
        if line.contains("[invoke]")
            || line.contains("[value]")
            || line.contains("[toggle]")
            || line.contains("[select]")
        {
            actionable += 1;
        }
        lines.push(line);
    }
    let truncated = result
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut text = lines.join("\n");
    if truncated {
        text.push_str("\n...(节点数已达 max_results，树被截断：调小 max_depth 或分段 list)");
    }
    json!({
        "action": "tree",
        "window_handle": format!("{window_handle:#x}"),
        "node_count": lines.len(), "node_count_total":lines.len(),"changed":"full",
        "max_depth": max_depth,
        "truncated": truncated,
        "tree": text,
        "hint": format!(
            "共 {actionable} 个可操作控件（[invoke]/[value]/[select]/[toggle]）。需要坐标时用 list 取 bounds。"
        ),
    })
}

/// 一条树行：`缩进 control_type "name" #automation_id 标记...`。
pub(super) fn tree_line(node: &Value) -> String {
    let depth = node.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
    let control_type = node
        .get("control_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut line = "  ".repeat(depth.min(MAX_TREE_DEPTH as usize));
    if let Some(id) = node["element_id"].as_str() {
        line.push_str(&format!("[{id}] "));
    }
    line.push_str(control_type);

    let name = node
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !name.is_empty() {
        line.push_str(&format!(" {}", quote(&truncate(name, MAX_TREE_NAME_CHARS))));
    }
    let automation_id = node
        .get("automation_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !automation_id.is_empty() {
        line.push_str(&format!(" #{automation_id}"));
    }

    let mut marks: Vec<String> = Vec::new();
    match node.get("patterns") {
        Some(Value::Array(patterns)) => {
            for pattern in patterns.iter().filter_map(Value::as_str) {
                marks.push(format!("[{pattern}]"));
            }
        }
        // PowerShell 5.1 会把单元素数组序列化成裸字符串。
        Some(Value::String(pattern)) => marks.push(format!("[{pattern}]")),
        _ => {}
    }
    if let Some(value) = node.get("value").and_then(Value::as_str) {
        if !value.trim().is_empty() {
            marks.push(format!(
                "={}",
                quote(&truncate(value.trim(), MAX_TREE_VALUE_CHARS))
            ));
        }
    }
    if let Some(checked) = node.get("checked").and_then(Value::as_str) {
        marks.push(format!("checked={checked}"));
    }
    if node.get("is_enabled").and_then(Value::as_bool) == Some(false) {
        marks.push("disabled".to_string());
    }
    if node.get("is_offscreen").and_then(Value::as_bool) == Some(true) {
        marks.push("offscreen".to_string());
    }
    // 多标签浏览器里每个标签页的 document 都会同时出现在 UIA 树里且 offscreen=false；
    // 只有持有键盘焦点的那个才是用户正在看的页面。
    if node.get("has_focus").and_then(Value::as_bool) == Some(true) {
        marks.push("focused".to_string());
    }
    if !marks.is_empty() {
        line.push_str(&format!(" {}", marks.join(" ")));
    }
    truncate(&line.replace(['\r', '\n'], " "), MAX_TREE_LINE_CHARS)
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "'"))
}

fn truncate(text: &str, maximum: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= maximum {
        return text.to_string();
    }
    let head: String = chars[..maximum.saturating_sub(1)].iter().collect();
    format!("{head}…")
}

fn read_control_type(arguments: &Map<String, Value>) -> Result<Option<String>, ToolError> {
    let Some(raw) = read_optional_text(arguments, "control_type", 64)? else {
        return Ok(None);
    };
    // listitem/radiobutton 等名称不含分隔符；兼容模型常见的 list_item 写法。
    let normalized = raw.to_lowercase().replace('_', "");
    if !CONTROL_TYPES.contains(&normalized.as_str()) {
        let mut sorted = CONTROL_TYPES.to_vec();
        sorted.sort_unstable();
        let original = arguments
            .get("control_type")
            .map(|value| super::args::argument_text(Some(value)))
            .unwrap_or_default();
        return Err(ToolError::new(format!(
            "control_type 不支持：{original}。可用值：{}。",
            sorted.join(", ")
        )));
    }
    Ok(Some(normalized))
}

/// 策略探测：只确认「这个窗口有没有可用的 UIA 树」，不定位具体控件。
///
/// 与真正的控件操作共用同一条 PowerShell 通道，避免策略层报告一份、执行层又是另一回事。
pub(super) fn probe(window_handle: isize) -> Result<Value, ToolError> {
    run_ui_automation(json!({
        "action": "probe",
        "window_handle": window_handle,
    }))
}

fn run_ui_automation(request: Value) -> Result<Value, ToolError> {
    super::uia_worker::request(request)
}

pub(super) fn oneshot(request: Value) -> Result<Value, ToolError> {
    let Some(executable) = find_powershell() else {
        return Err(ToolError::new(
            "未找到 Windows PowerShell，无法加载 Windows UI Automation。",
        ));
    };
    let encoded_request =
        base64::engine::general_purpose::STANDARD.encode(python_dumps_compact(&request).as_bytes());

    let child = Command::new(&executable)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            UIA_SCRIPT,
        ])
        .env("OMNICRAWL_UIA_REQUEST_B64", encoded_request)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // PowerShell 是控制台程序：桌面端是 GUI 子系统，不加这个标志每做一次
        // 窗口自动化就弹一个控制台窗口。
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| ToolError::new(format!("启动 Windows UI Automation 失败：{error}")))?;

    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    let output = match receiver.recv_timeout(Duration::from_secs(UI_AUTOMATION_TIMEOUT_SECONDS)) {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return Err(ToolError::new(format!(
                "Windows UI Automation 执行失败：{error}"
            )))
        }
        Err(_) => {
            return Err(ToolError::new(format!(
                "UI Automation 操作超过 {UI_AUTOMATION_TIMEOUT_SECONDS} 秒，已终止。"
            )))
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw_output = stdout.trim().trim_start_matches('\u{feff}');
    let payload: Value = match serde_json::from_str(raw_output) {
        Ok(value) => value,
        Err(_) => {
            let detail = output_preview(if stderr.trim().is_empty() {
                raw_output
            } else {
                &stderr
            });
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(" 诊断：{detail}")
            };
            return Err(ToolError::new(format!(
                "UI Automation 未返回有效 JSON。{suffix}"
            )));
        }
    };
    let Some(payload) = payload.as_object() else {
        return Err(ToolError::new("UI Automation 返回格式无效。"));
    };
    if !payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let message = payload
            .get("error")
            .map(|value| super::args::argument_text(Some(value)))
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "未知 UI Automation 错误。".to_string());
        return Err(ToolError::new(format!("UI 控件操作失败：{message}")));
    }
    if !output.status.success() {
        let detail = output_preview(&stderr);
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" 诊断：{detail}")
        };
        return Err(ToolError::new(format!(
            "UI Automation 进程异常退出。{suffix}"
        )));
    }
    match payload.get("result") {
        Some(Value::Object(map)) => Ok(Value::Object(map.clone())),
        _ => Err(ToolError::new("UI Automation 未返回结构化结果。")),
    }
}

pub(super) fn find_powershell() -> Option<PathBuf> {
    // UIAutomationClient 在 Windows PowerShell 5.1 中长期随系统提供；PowerShell 7 作为回退。
    ["powershell", "pwsh"].iter().find_map(|name| which(name))
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(format!("{name}.exe"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn output_preview(value: &str) -> String {
    const MAXIMUM: usize = 1_000;
    let text = value.trim();
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= MAXIMUM {
        return text.to_string();
    }
    let head: String = chars[..MAXIMUM - 3].iter().collect();
    format!("{head}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// 参数校验一律在启动 UI Automation 之前失败，路径只用于成功时落确认截图。
    fn control(value: Value) -> Result<DesktopOutcome, ToolError> {
        windows_control(
            &WorkspacePaths::new(std::env::temp_dir()),
            &arguments(value),
        )
    }

    #[test]
    fn arguments_are_validated_before_calling_powershell() {
        let error = control(json!({"action": "list"})).expect_err("缺 window_handle 应当被拒绝");
        assert_eq!(
            error.message,
            "window_handle 缺失：先用 windows_window 的 list 取得句柄。"
        );

        let error =
            control(json!({"action": "list", "window_handle": 42, "control_type": "spliter"}))
                .expect_err("不支持的控件类型应当被拒绝");
        assert!(
            error
                .message
                .starts_with("control_type 不支持：spliter。可用值："),
            "{}",
            error.message
        );

        let error = control(json!({"action": "invoke", "window_handle": 42}))
            .expect_err("缺定位条件应当被拒绝");
        assert_eq!(
            error.message,
            "控件操作必须至少提供 name、automation_id、class_name 或 control_type 之一作为定位条件。"
        );

        let error = control(json!({"action": "list", "window_handle": 42, "value": "x"}))
            .expect_err("非 set_value 不支持 value");
        assert_eq!(error.message, "只有 set_value 操作支持 value 参数。");

        let error =
            control(json!({"action": "set_value", "window_handle": 42, "name": "a", "value": 7}))
                .expect_err("非字符串 value 应当被拒绝");
        assert_eq!(
            error.message,
            "set_value 的 value 必须是字符串；Excel/WPS 单元格也接受数字或布尔。"
        );
    }

    /// 策略路由的参数面：单元格、浏览器与通道名必须在启动 PowerShell 之前收口。
    #[test]
    fn strategy_arguments_are_validated_before_calling_powershell() {
        let error = control(json!({"action": "get_value", "window_handle": 42}))
            .expect_err("get_value 缺 cell");
        assert_eq!(error.message, "get_value 需要 cell（例如 A1）。");

        let error = control(json!({
            "action": "invoke",
            "window_handle": 42,
            "name": "确定",
            "strategy": "office"
        }))
        .expect_err("office 策略不能用于 UIA 控件");
        assert!(
            error.message.starts_with("strategy=office 只适用于"),
            "{}",
            error.message
        );

        let error = control(json!({
            "action": "invoke",
            "window_handle": 42,
            "name": "确定",
            "cell": "A1"
        }))
        .expect_err("invoke 不接受 cell");
        assert_eq!(error.message, "只有 get_value / set_value 支持 cell 参数。");

        let error = control(json!({
            "action": "list",
            "window_handle": 42,
            "sheet": "Sheet1"
        }))
        .expect_err("sheet 不能脱离 cell");
        assert_eq!(error.message, "sheet 只能和 cell 一起使用。");

        let error = control(json!({"action": "browser_click", "window_handle": 42}))
            .expect_err("browser_click 缺 selector");
        assert_eq!(error.message, "browser_click 需要 selector。");

        let error = control(json!({
            "action": "browser_pages",
            "window_handle": 42,
            "strategy": "uia"
        }))
        .expect_err("browser 动作不接受 uia 策略");
        assert!(
            error.message.starts_with("strategy=uia 不支持 browser_"),
            "{}",
            error.message
        );

        let error = control(json!({"action": "list", "window_handle": 42, "strategy": "bogus"}))
            .expect_err("未知 strategy 应当被拒绝");
        assert!(
            error.message.starts_with("strategy 不支持：bogus"),
            "{}",
            error.message
        );
    }

    /// tree 走窗口根的整树遍历：定位条件与 value 都会误导，直接拒绝。
    #[test]
    fn tree_rejects_selector_arguments() {
        let error = control(json!({"action": "tree", "window_handle": 42, "name": "确定"}))
            .expect_err("tree 不接受 name");
        assert!(
            error.message.starts_with("tree 动作遍历整个窗口，不接受"),
            "{}",
            error.message
        );

        let error = control(json!({"action": "tree", "window_handle": 42, "index": 0}))
            .expect_err("tree 不接受 index");
        assert!(
            error.message.starts_with("tree 动作遍历整个窗口"),
            "{}",
            error.message
        );
    }

    /// 一条树行要同时表达层级、类型、名称、自动化 ID 与可操作 pattern。
    #[test]
    fn tree_lines_carry_structure_and_patterns() {
        let node = json!({"element_id":"e12",
            "depth": 2,
            "control_type": "button",
            "name": "保存",
            "automation_id": "btnSave",
            "patterns": ["invoke"],
            "is_enabled": true,
            "is_offscreen": false,
        });
        assert_eq!(
            tree_line(&node),
            "    [e12] button \"保存\" #btnSave [invoke]"
        );
    }

    /// 值、勾选态、禁用与离屏都要在行内可见：这是「不截图也能核对」的基础。
    #[test]
    fn tree_lines_reveal_state_marks() {
        let node = json!({
            "depth": 0,
            "control_type": "edit",
            "name": "地址栏",
            "value": "https://example.com",
            "checked": "on",
            "is_enabled": false,
            "is_offscreen": true,
        });
        let line = tree_line(&node);
        assert!(line.starts_with("edit \"地址栏\""), "{line}");
        assert!(line.contains("=\"https://example.com\""), "{line}");
        assert!(line.contains("checked=on"), "{line}");
        assert!(line.contains("disabled"), "{line}");
        assert!(line.contains("offscreen"), "{line}");
    }

    /// 多标签浏览器里每个标签页的 document 都在树里且都不是离屏，只有持有键盘焦点
    /// 的那一个才是当前可见的页面；树行必须标出 `focused`，否则模型分不清该读哪个。
    #[test]
    fn tree_lines_mark_the_focused_document() {
        let focused = json!({
            "depth": 1,
            "control_type": "document",
            "name": "哔哩哔哩",
            "has_focus": true,
            "is_offscreen": false,
        });
        assert!(
            tree_line(&focused).contains("focused"),
            "{}",
            tree_line(&focused)
        );
        let background = json!({
            "depth": 1,
            "control_type": "document",
            "name": "动态",
            "has_focus": false,
            "is_offscreen": false,
        });
        assert!(!tree_line(&background).contains("focused"));
    }

    /// 长控件名与整段正文会撑爆一行；截断必须按字符算，不能切出半个汉字。
    #[test]
    fn tree_lines_are_truncated_by_characters() {
        assert_eq!(
            tree_line(&json!({"name":"first\r\nsecond"}))
                .lines()
                .count(),
            1
        );
        let long_name = "保存".repeat(100);
        let node = json!({"depth": 0, "control_type": "text", "name": long_name});
        let line = tree_line(&node);
        assert!(line.chars().count() <= MAX_TREE_LINE_CHARS, "{line}");
        assert!(line.contains('…'), "{line}");
        // 名称部分按 MAX_TREE_NAME_CHARS 收口，中文字符没有被切半。
        assert_eq!(line.matches('"').count(), 2, "{line}");

        // 名称本身不长、但值很长时，值按 MAX_TREE_VALUE_CHARS 收口。
        let node = json!({
            "depth": 0,
            "control_type": "edit",
            "name": "输入框",
            "value": "x".repeat(200),
            "checked": "on",
            "is_enabled": false,
            "is_offscreen": true,
        });
        let line = tree_line(&node);
        assert!(line.chars().count() <= MAX_TREE_LINE_CHARS, "{line}");
        assert!(line.contains('…'), "{line}");
        assert!(line.ends_with("checked=on disabled offscreen"), "{line}");
    }

    /// 树结果给模型的是文本而不是逐节点 JSON：字段名只出现一次。
    #[test]
    fn tree_result_is_a_compact_text_block() {
        let result = json!({
            "action": "tree",
            "truncated": false,
            "nodes": [
                {"depth": 0, "control_type": "window", "name": "记事本"},
                {"depth": 1, "control_type": "edit", "name": "文本编辑器", "patterns": ["value"]},
                {"depth": 1, "control_type": "button", "name": "关闭", "patterns": ["invoke"]},
            ],
        });
        let rendered = render_tree(result, 0x1234, 6);
        assert_eq!(rendered["action"], "tree");
        assert_eq!(rendered["node_count"], 3);
        assert_eq!(rendered["window_handle"], "0x1234");
        let tree = rendered["tree"].as_str().expect("tree 文本");
        assert_eq!(
            tree,
            "window \"记事本\"\n  edit \"文本编辑器\" [value]\n  button \"关闭\" [invoke]"
        );
        assert!(rendered["hint"]
            .as_str()
            .expect("hint")
            .starts_with("共 2 个可操作控件"));
    }

    /// PowerShell 5.1 会把单元素数组序列化成裸对象/裸字符串：树只剩一个节点时也要能读。
    #[test]
    fn tree_result_tolerates_single_element_arrays() {
        let result = json!({
            "action": "tree",
            "truncated": false,
            "nodes": {"depth": 0, "control_type": "window", "name": "弹窗", "patterns": "invoke"},
        });
        let rendered = render_tree(result, 0x10, 6);
        assert_eq!(rendered["node_count"], 1);
        assert_eq!(
            rendered["tree"].as_str().expect("tree 文本"),
            "window \"弹窗\" [invoke]"
        );
    }

    #[test]
    fn tree_depth_is_bounded() {
        let error = control(json!({"action": "tree", "window_handle": 42, "max_depth": 99}))
            .expect_err("超深遍历应当被拒绝");
        assert_eq!(
            error.message,
            format!("max_depth 必须在 0 到 {MAX_TREE_DEPTH} 之间。")
        );

        let error = control(json!({"action": "tree", "window_handle": 42, "screenshot": "yes"}))
            .expect_err("screenshot 必须是布尔值");
        assert_eq!(error.message, "screenshot 必须是布尔值。");
    }

    #[test]
    fn control_types_are_normalised_without_separators() {
        let normalized = read_control_type(&arguments(json!({"control_type": "list_item"})))
            .expect("下划线写法应当被接受");
        assert_eq!(normalized.as_deref(), Some("listitem"));
        assert!(read_control_type(&arguments(json!({"control_type": ""})))
            .expect("空串视为未提供")
            .is_none());
    }

    #[test]
    fn output_preview_truncates_long_diagnostics() {
        let long = "x".repeat(1_200);
        let preview = output_preview(&long);
        assert_eq!(preview.chars().count(), 1_000);
        assert!(preview.ends_with("..."));
    }
}
