//! `omnicrawl/agent/toolkit/tools.py` 与 `host_tools.py` 的参数层。
//!
//! 每次工具调用都要经过这一层：工具名/参数名归一化 → 参数投影（进 Session、确认页、
//! SSE 的可见形状）→ 紧凑 Schema → Schema 二次校验 → 结果信封。这里收的是全部判定与
//! 格式；真正的工具执行、MCP 调用与目录快照仍是宿主的活。

use crate::json::{python_dumps, python_number_text, python_repr};
use crate::types::ToolResult;
use serde_json::{Map, Value};

pub const TODO_TOOL_NAME: &str = "update_todos";

pub const ASK_USER_TOOL_NAME: &str = "ask_user";

pub const PAUSE_WORK_TOOL_NAME: &str = "pause_work";

pub const ADVISOR_TOOL_NAME: &str = "advisor";

/// 模型主动查看/清理当前会话上下文的工具（内核自持，只在会话由内核持有时声明）。
pub const SESSION_CONTEXT_TOOL_NAME: &str = "session_context";

pub const INVOKE_TOOL_NAME: &str = "invoke_tool";

/// 模型常见误写的工具名 → 真实工具名。
pub const TOOL_NAME_ALIASES: [(&str, &str); 5] = [
    ("bashcommand", "bash"),
    ("monitorcommand", "monitor"),
    ("powershellcommand", "powershell"),
    ("readimage", "read_image"),
    ("writefile", "write_file"),
];

/// 模型常见误写的参数名 → 真实参数名（`startline` / `maxLines` / `tabId` 这类）。
pub const ARGUMENT_NAME_ALIASES: [(&str, &str); 117] = [
    ("cmd", "command"),
    ("caseSensitive", "case_sensitive"),
    ("casesensitive", "case_sensitive"),
    ("maxLines", "max_lines"),
    ("maxlines", "max_lines"),
    ("maxResults", "max_results"),
    ("maxresults", "max_results"),
    ("newText", "new_text"),
    ("newtext", "new_text"),
    ("oldText", "old_text"),
    ("oldtext", "old_text"),
    ("startLine", "start_line"),
    ("startline", "start_line"),
    ("function", "function_name"),
    ("functionName", "function_name"),
    ("functionname", "function_name"),
    ("textSnippet", "text"),
    ("textsnippet", "text"),
    ("contextLines", "context_lines"),
    ("contextlines", "context_lines"),
    ("context", "context_lines"),
    ("beforeContext", "before_context"),
    ("beforecontext", "before_context"),
    ("afterContext", "after_context"),
    ("aftercontext", "after_context"),
    ("contextSeparator", "context_separator"),
    ("contextseparator", "context_separator"),
    ("maxCount", "max_count"),
    ("maxcount", "max_count"),
    ("countMatches", "count_matches"),
    ("countmatches", "count_matches"),
    ("onlyMatching", "only_matching"),
    ("onlymatching", "only_matching"),
    ("invertMatch", "invert_match"),
    ("invertmatch", "invert_match"),
    ("wordRegexp", "word_regexp"),
    ("wordregexp", "word_regexp"),
    ("lineRegexp", "line_regexp"),
    ("lineregexp", "line_regexp"),
    ("fixedStrings", "fixed_strings"),
    ("fixedstrings", "fixed_strings"),
    ("smartCase", "smart_case"),
    ("smartcase", "smart_case"),
    ("ignoreCase", "ignore_case"),
    ("ignorecase", "ignore_case"),
    ("maxColumns", "max_columns"),
    ("maxcolumns", "max_columns"),
    ("multilineDotall", "multiline_dotall"),
    ("multilinedotall", "multiline_dotall"),
    ("maxDepth", "max_depth"),
    ("maxdepth", "max_depth"),
    ("maxFilesize", "max_filesize"),
    ("maxfilesize", "max_filesize"),
    ("followLinks", "follow_links"),
    ("followlinks", "follow_links"),
    ("noIgnore", "no_ignore"),
    ("noignore", "no_ignore"),
    ("noIgnoreVcs", "no_ignore_vcs"),
    ("noignorevcs", "no_ignore_vcs"),
    ("matchAllWhenEmpty", "match_all_when_empty"),
    ("matchallwhenempty", "match_all_when_empty"),
    ("fullPath", "full_path"),
    ("fullpath", "full_path"),
    ("typeNot", "type_not"),
    ("typenot", "type_not"),
    ("extensions", "extension"),
    ("ext", "extension"),
    ("excludes", "exclude"),
    ("absolutePath", "absolute_path"),
    ("absolutepath", "absolute_path"),
    ("showDetails", "show_details"),
    ("showdetails", "show_details"),
    ("minDepth", "min_depth"),
    ("mindepth", "min_depth"),
    ("exactDepth", "exact_depth"),
    ("exactdepth", "exact_depth"),
    ("changedWithin", "changed_within"),
    ("changedwithin", "changed_within"),
    ("changedBefore", "changed_before"),
    ("changedbefore", "changed_before"),
    ("ignore", "no_ignore"),
    ("excludeGlob", "exclude"),
    ("excludeglob", "exclude"),
    ("includeGlob", "include"),
    ("includeglob", "include"),
    ("fileType", "type"),
    ("filetype", "type"),
    ("monitorId", "monitor_id"),
    ("monitorid", "monitor_id"),
    ("maxEvents", "max_events"),
    ("maxevents", "max_events"),
    ("waitSeconds", "wait_seconds"),
    ("waitseconds", "wait_seconds"),
    ("tabId", "tab"),
    ("tabid", "tab"),
    ("timeoutSeconds", "timeout_seconds"),
    ("timeoutseconds", "timeout_seconds"),
    ("windowHandle", "window_handle"),
    ("windowhandle", "window_handle"),
    ("titleContains", "title_contains"),
    ("titlecontains", "title_contains"),
    ("className", "class_name"),
    ("classname", "class_name"),
    ("classNameContains", "class_name_contains"),
    ("classnamecontains", "class_name_contains"),
    ("visibleOnly", "visible_only"),
    ("visibleonly", "visible_only"),
    ("includeUntitled", "include_untitled"),
    ("includeuntitled", "include_untitled"),
    ("automationId", "automation_id"),
    ("automationid", "automation_id"),
    ("controlType", "control_type"),
    ("controltype", "control_type"),
    ("wheelDelta", "wheel_delta"),
    ("wheeldelta", "wheel_delta"),
    ("maxDimension", "max_dimension"),
    ("maxdimension", "max_dimension"),
];

pub fn tool_name_alias(name: &str) -> Option<&'static str> {
    TOOL_NAME_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, target)| *target)
}

pub fn argument_name_alias(name: &str) -> Option<&'static str> {
    ARGUMENT_NAME_ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, target)| *target)
}

/// `re.sub(r"[\s_-]+", "", value).lower()`：比较工具名/参数名时忽略空白、下划线与连字符。
pub fn normalize_identifier(value: &str) -> String {
    value
        .chars()
        .filter(|item| !item.is_whitespace() && *item != '_' && *item != '-')
        .flat_map(|item| item.to_lowercase())
        .collect()
}

/// 把 `bashcommand` / `readimage` 这类误写映射为当前工具表里的真实名字。
pub fn normalize_tool_name(raw_name: &str, tool_names: &[&str]) -> String {
    let name: String = raw_name
        .trim()
        .chars()
        .filter(|item| !item.is_whitespace())
        .collect();
    if tool_names.contains(&name.as_str()) {
        return name;
    }
    if let Some(alias) = tool_name_alias(&name) {
        return alias.to_string();
    }
    let normalized = normalize_identifier(&name);
    if let Some(alias) = tool_name_alias(&normalized) {
        return alias.to_string();
    }
    if !tool_names.is_empty() {
        let matches: Vec<&&str> = tool_names
            .iter()
            .filter(|tool_name| normalize_identifier(tool_name) == normalized)
            .collect();
        if matches.len() == 1 {
            return matches[0].to_string();
        }
    }
    name
}

fn schema_of<'a>(tool_name: &str, tools: &'a [(&'a str, &'a str)]) -> Option<&'a str> {
    tools
        .iter()
        .find(|(name, _)| *name == tool_name)
        .map(|(_, schema)| *schema)
}

fn parse_schema(schema: &str) -> Option<Value> {
    serde_json::from_str::<Value>(schema)
        .ok()
        .filter(Value::is_object)
}

/// Schema 里声明的参数名集合（`properties` 的键；无 `properties` 时退化为顶层键）。
pub fn tool_argument_keys(tool_name: &str, tools: &[(&str, &str)]) -> Vec<String> {
    let Some(raw) = schema_of(tool_name, tools) else {
        return Vec::new();
    };
    let Some(schema) = parse_schema(raw) else {
        return Vec::new();
    };
    match schema.get("properties") {
        Some(Value::Object(properties)) => properties.keys().cloned().collect(),
        _ => schema
            .as_object()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default(),
    }
}

/// 非必填、且 schema 显式声明 `minLength >= 1` 的字符串字段。
///
/// 这类字段「提供就必须非空」，因此空串与未提供等价；未声明 `minLength` 的可选字段
/// （如替换文本）保留原值，避免改变行为。
pub fn optional_blank_ignored_keys(tool_name: &str, tools: &[(&str, &str)]) -> Vec<String> {
    let Some(raw) = schema_of(tool_name, tools) else {
        return Vec::new();
    };
    let Some(schema) = parse_schema(raw) else {
        return Vec::new();
    };
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return Vec::new();
    };
    let required: Vec<String> = match schema.get("required") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    properties
        .iter()
        .filter(|(key, child)| {
            if required.contains(key) {
                return false;
            }
            let Some(child) = child.as_object() else {
                return false;
            };
            if child.get("type").and_then(Value::as_str) != Some("string") {
                return false;
            }
            child
                .get("minLength")
                .and_then(Value::as_i64)
                .is_some_and(|value| value >= 1)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// 按工具 schema 归一化参数名，并丢弃「可选 + 显式空串」的字段。
pub fn normalize_tool_arguments(
    tool_name: &str,
    arguments: &Map<String, Value>,
    tools: &[(&str, &str)],
) -> Map<String, Value> {
    let canonical_keys = tool_argument_keys(tool_name, tools);
    let optional_blank = optional_blank_ignored_keys(tool_name, tools);
    let mut normalized = Map::new();
    for (key, value) in arguments {
        let normalized_key = normalize_identifier(key);
        let canonical_key = match argument_name_alias(key)
            .filter(|alias| canonical_keys.contains(&alias.to_string()))
        {
            Some(alias) => alias.to_string(),
            None => match argument_name_alias(&normalized_key)
                .filter(|alias| canonical_keys.contains(&alias.to_string()))
            {
                Some(alias) => alias.to_string(),
                None => canonical_keys
                    .iter()
                    .find(|candidate| normalize_identifier(candidate) == normalized_key)
                    .cloned()
                    .unwrap_or_else(|| key.clone()),
            },
        };
        if optional_blank.contains(&canonical_key)
            && matches!(value, Value::String(text) if text.trim().is_empty())
        {
            continue;
        }
        normalized.insert(canonical_key, value.clone());
    }
    normalized
}

/// 执行前的工具调用归一化：先修工具名，再按该工具的 schema 修参数名。
pub fn normalize_tool_call(
    raw_name: &str,
    arguments: &Map<String, Value>,
    tools: &[(&str, &str)],
) -> (String, Map<String, Value>) {
    let tool_names: Vec<&str> = tools.iter().map(|(name, _)| *name).collect();
    let name = normalize_tool_name(raw_name, &tool_names);
    let normalized = normalize_tool_arguments(&name, arguments, tools);
    (name, normalized)
}

/// 可进入 Session、确认页与 SSE 的工具参数投影。
pub fn public_tool_arguments(tool_name: &str, arguments: &Map<String, Value>) -> Value {
    if tool_name == INVOKE_TOOL_NAME {
        let target = truncate_chars(
            &arguments
                .get("tool_name")
                .map(python_text)
                .unwrap_or_default(),
            200,
        );
        let mut public = Map::new();
        public.insert("tool_name".to_string(), Value::from(target));
        match arguments.get("arguments") {
            Some(Value::Object(inner)) => {
                let mut keys: Vec<String> = inner
                    .keys()
                    .map(|key| truncate_chars(&python_text(&Value::from(key.clone())), 100))
                    .collect();
                keys.sort();
                keys.truncate(50);
                public.insert(
                    "argument_keys".to_string(),
                    Value::Array(keys.into_iter().map(Value::from).collect()),
                );
                public.insert("argument_count".to_string(), Value::from(inner.len()));
            }
            _ => {
                public.insert("arguments_valid".to_string(), Value::from(false));
            }
        }
        return Value::Object(public);
    }

    if matches!(
        tool_name,
        "windows_window"
            | "windows_control"
            | "windows_input"
            | "windows_clipboard"
            | "windows_screenshot"
    ) {
        return public_windows_desktop_arguments(tool_name, arguments);
    }

    if tool_name == FORUM_TOOL_NAME {
        return public_forum_arguments(arguments);
    }

    if !is_subagent_tool(tool_name) {
        return Value::Object(arguments.clone());
    }

    let action = arguments
        .get("action")
        .map(python_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    // worktree 控制面：只暴露定位键与两种布尔开关，分支名照样过脱敏与截断。
    if matches!(
        action.as_str(),
        "apply_worktree" | "discard_worktree"
    ) {
        let mut public = Map::new();
        if !action.is_empty() {
            public.insert("action".to_string(), Value::from(action));
        }
        for key in ["task_id", "batch_id", "branch", "strategy"] {
            let Some(value) = arguments.get(key) else {
                continue;
            };
            let raw = python_text(value);
            let text = omnicrawl_session::redaction::redact_sensitive_text(raw.trim());
            if !text.is_empty() {
                public.insert(key.to_string(), Value::from(truncate_chars(&text, 200)));
            }
        }
        for key in ["cleanup", "force", "remove_branch"] {
            if arguments.contains_key(key) {
                public.insert(
                    key.to_string(),
                    Value::from(python_bool(arguments.get(key))),
                );
            }
        }
        return Value::Object(public);
    }

    // 任务投影：`run` 暴露目标与角色；等待、查询与取消只暴露定位键。
    let mut public = Map::new();
    if !action.is_empty() {
        public.insert("action".to_string(), Value::from(action));
    }
    for key in ["task_id", "batch_id"] {
        let Some(value) = arguments.get(key) else {
            continue;
        };
        let raw = python_text(value);
        let text = omnicrawl_session::redaction::redact_sensitive_text(raw.trim());
        if !text.is_empty() {
            public.insert(key.to_string(), Value::from(truncate_chars(&text, 200)));
        }
    }
    if let Some(background) = arguments.get("background").and_then(Value::as_bool) {
        public.insert("background".to_string(), Value::Bool(background));
    }
    if let Some(tasks) = arguments.get("tasks").and_then(Value::as_array) {
        public.insert("task_count".to_string(), Value::from(tasks.len()));
        // 单任务才展开角色与目标：多任务的每一项都会挤占同一行摘要。
        if let Some(task) = tasks.first().and_then(Value::as_object) {
            let raw_description = task.get("description").map(python_text).unwrap_or_default();
            let description =
                omnicrawl_session::redaction::redact_sensitive_text(raw_description.trim());
            if !description.is_empty() {
                public.insert(
                    "description".to_string(),
                    Value::from(truncate_chars(&description, 120)),
                );
            }
            let raw_agent_type = task
                .get("subagent_type")
                .map(python_text)
                .unwrap_or_default();
            let agent_type =
                omnicrawl_session::redaction::redact_sensitive_text(raw_agent_type.trim());
            if !agent_type.is_empty() {
                public.insert(
                    "agent_type".to_string(),
                    Value::from(truncate_chars(&agent_type, 120)),
                );
            }
        }
    }
    Value::Object(public)
}

/// 合并后的 SubAgent 工具名：公开参数投影与角色枚举注入都按它判定。
pub const SUBAGENT_TOOL_NAMES: [&str; 1] = ["subagent"];

/// 是否为 SubAgent 家族的工具名。
pub fn is_subagent_tool(name: &str) -> bool {
    SUBAGENT_TOOL_NAMES.contains(&name)
}

/// 论坛工具名：主代理用它开 Thread、指派、审单与关单。
pub const FORUM_TOOL_NAME: &str = "forum";

/// 是否为内核自持的协作工具（SubAgent 家族 + 论坛）。
pub fn is_kernel_subagent_tool(name: &str) -> bool {
    is_subagent_tool(name) || name == FORUM_TOOL_NAME
}

/// 论坛参数投影：只暴露动作与定位键，标题、正文、理由与关单依据只留长度。
///
/// 论坛正文会带代码片段与命令输出，原样进事件日志等于绕过脱敏。
fn public_forum_arguments(arguments: &Map<String, Value>) -> Value {
    let mut public = Map::new();
    let action = arguments
        .get("action")
        .map(python_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    public.insert("action".to_string(), Value::from(action));
    for key in ["thread_id", "issue_id", "assignee", "verdict"] {
        let Some(value) = arguments.get(key) else {
            continue;
        };
        let raw = python_text(value);
        let text = omnicrawl_session::redaction::redact_sensitive_text(raw.trim());
        if !text.is_empty() {
            public.insert(key.to_string(), Value::from(truncate_chars(&text, 200)));
        }
    }
    if let Some(ids) = arguments.get("issue_ids").and_then(Value::as_array) {
        public.insert("issue_count".to_string(), Value::from(ids.len()));
    }
    if let Some(checked) = arguments.get("checked").and_then(Value::as_array) {
        public.insert("checked_count".to_string(), Value::from(checked.len()));
    }
    for key in ["title", "body", "reason", "resolution"] {
        if let Some(text) = arguments.get(key).and_then(Value::as_str) {
            public.insert(
                format!("{key}_chars"),
                Value::from(text.chars().count()),
            );
        }
    }
    Value::Object(public)
}

/// 桌面自动化参数投影：输入文本与剪贴板内容只暴露长度。
fn public_windows_desktop_arguments(tool_name: &str, arguments: &Map<String, Value>) -> Value {
    let action = arguments
        .get("action")
        .map(python_text)
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut public = Map::new();
    public.insert("action".to_string(), Value::from(action));
    const KEYS: [&str; 39] = [
        "window_handle",
        "title_contains",
        "class_name_contains",
        "process_name_contains",
        "process_id",
        "visible_only",
        "include_untitled",
        "max_results",
        "max_depth",
        "screenshot",
        "name",
        "automation_id",
        "class_name",
        "control_type",
        "index",
        "x",
        "y",
        "button",
        "clicks",
        "wheel_delta",
        "key",
        "keys",
        "presses",
        "max_chars",
        "target",
        "width",
        "height",
        "max_dimension",
        // 后台模式：目标窗口、执行通道、坐标原点、取帧方式与动作后校验。
        "mode",
        "coord",
        "verify",
        "method",
        // 策略路由：auto/uia/office/browser，以及 Excel/WPS 单元格与浏览器表达式。
        "strategy",
        "cell",
        "sheet",
        "selector",
        "expression",
        "page_id",
        "url_contains",
    ];
    for key in KEYS {
        if let Some(value) = arguments.get(key) {
            public.insert(key.to_string(), value.clone());
        }
    }
    if let Some(Value::Array(actions)) = arguments.get("actions") {
        // 顺序动作的每一步都要过同样的投影：元素里的 text 可能含凭据。
        public.insert("action_count".to_string(), Value::from(actions.len()));
        public.insert(
            "actions".to_string(),
            Value::Array(actions.iter().map(public_input_action).collect()),
        );
    }
    if tool_name == "windows_control" {
        if let Some(Value::String(text)) = arguments.get("value") {
            public.insert(
                "value_length".to_string(),
                Value::from(text.chars().count()),
            );
        }
        // browser_type 的输入文本同样只暴露长度，避免把凭据写进工具记录。
        if let Some(Value::String(text)) = arguments.get("text") {
            public.insert("text_length".to_string(), Value::from(text.chars().count()));
        }
    }
    if matches!(tool_name, "windows_input" | "windows_clipboard") {
        if let Some(Value::String(text)) = arguments.get("text") {
            public.insert("text_length".to_string(), Value::from(text.chars().count()));
        }
    }
    Value::Object(public)
}

/// `windows_input` 的一个顺序动作：只保留结构字段，文本只给长度。
fn public_input_action(value: &Value) -> Value {
    const KEYS: [&str; 9] = [
        "x",
        "y",
        "button",
        "clicks",
        "hold_ms",
        "wheel_delta",
        "key",
        "keys",
        "presses",
    ];
    let Some(action) = value.as_object() else {
        return Value::Object(Map::new());
    };
    let mut public = Map::new();
    public.insert(
        "action".to_string(),
        Value::from(
            action
                .get("action")
                .map(python_text)
                .unwrap_or_default()
                .trim()
                .to_string(),
        ),
    );
    for key in KEYS {
        if let Some(value) = action.get(key) {
            public.insert(key.to_string(), value.clone());
        }
    }
    if let Some(Value::String(text)) = action.get("text") {
        public.insert("text_length".to_string(), Value::from(text.chars().count()));
    }
    Value::Object(public)
}

fn python_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

fn python_bool(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|item| item != 0.0),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        _ => false,
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ------------------------------------------------------------------ Schema 压缩与校验

const COMPACT_SCHEMA_KEYS: [&str; 19] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "const",
    "oneOf",
    "anyOf",
    "allOf",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "pattern",
];

/// 折叠工具说明里的空白（多行拼接的换行与缩进归并为单空格）。
pub fn compact_tool_description(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 删除长描述与默认值，只保留模型填写参数所需的 Schema 信息。
///
/// 列表字段（`enum`/`required`/`oneOf`…）不做长度截断：它们要么是语义契约、要么是
/// 单元素描述，截断任何一项都可能改变契约语义。入参是工具的 `argument_schema` 原文；
/// 解析失败或不是对象时回落成空对象 schema（与 Python 的 `tool_parameters_schema` 一致）。
pub fn compact_tool_schema(argument_schema: &str) -> Value {
    compact_schema_node(&parse_schema_or_default(argument_schema), 0)
}

fn parse_schema_or_default(argument_schema: &str) -> Value {
    serde_json::from_str::<Value>(argument_schema)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}))
}

/// 压缩递归的最大深度。
///
/// MCP 的可复用结构原本藏在 `$defs` 里、嵌套很浅；展开 `$ref` 之后同一棵树会变成
/// 10 层以上（例如 concat 的 `edit_apply.command`）。上限要足够深，截断也不能改变
/// 节点的**类型**——见下面空 Schema 的说明。
const MAX_COMPACT_DEPTH: usize = 32;

fn compact_schema_node(value: &Value, depth: usize) -> Value {
    match value {
        Value::Object(map) => {
            // 超过深度上限时给空 Schema（任意值）：它在属性、`items`、`anyOf` 分支
            // 里都合法。绝不能返回 `{"type": "object"}`——`required` 期待字符串数组、
            // `type` 期待字符串，填一个对象会让整份工具定义被判非法（11129）。
            if depth > MAX_COMPACT_DEPTH {
                return Value::Object(Map::new());
            }
            let mut compacted = Map::new();
            for (key, child) in map {
                if !COMPACT_SCHEMA_KEYS.contains(&key.as_str()) {
                    continue;
                }
                if key == "enum" || key == "const" {
                    // 取值集合与常量原样保留：它们不是 Schema，递归会改写契约。
                    compacted.insert(key.clone(), child.clone());
                } else if key == "properties" {
                    match child {
                        Value::Object(properties) => {
                            let mut next = Map::new();
                            for (name, property) in properties {
                                next.insert(name.clone(), compact_schema_node(property, depth + 1));
                            }
                            compacted.insert(key.clone(), Value::Object(next));
                        }
                        other => {
                            compacted.insert(key.clone(), other.clone());
                        }
                    }
                } else {
                    compacted.insert(key.clone(), compact_schema_node(child, depth + 1));
                }
            }
            Value::Object(compacted)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| compact_schema_node(item, depth + 1))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// 参数校验问题：`path` 是出错位置，`message` 是与 Python 逐字一致的中文说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolIssue {
    pub path: String,
    pub message: String,
}

impl ToolIssue {
    fn new(path: &str, message: String) -> Self {
        Self {
            path: path.to_string(),
            message,
        }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("path".to_string(), Value::from(self.path.clone()));
        map.insert("message".to_string(), Value::from(self.message.clone()));
        Value::Object(map)
    }
}

/// 按压缩后的 Schema 校验参数，返回全部问题（空表示通过）。
pub fn validate_tool_arguments(argument_schema: &str, arguments: &Value) -> Vec<ToolIssue> {
    let compacted = compact_tool_schema(argument_schema);
    let mut issues = Vec::new();
    validate_schema_node(arguments, &compacted, "arguments", &mut issues);
    issues
}

fn validate_schema_node(value: &Value, schema: &Value, path: &str, issues: &mut Vec<ToolIssue>) {
    let Some(schema_map) = schema.as_object() else {
        return;
    };

    if let Some(Value::Array(enum_values)) = schema_map.get("enum") {
        if !enum_values.contains(value) {
            issues.push(ToolIssue::new(
                path,
                format!(
                    "必须是以下值之一：{}",
                    python_repr(&Value::Array(enum_values.clone()))
                ),
            ));
            return;
        }
    }
    if let Some(expected) = schema_map.get("const") {
        if value != expected {
            issues.push(ToolIssue::new(
                path,
                format!("必须等于 {}", python_repr(expected)),
            ));
            return;
        }
    }

    let alternatives = schema_map
        .get("oneOf")
        .or_else(|| schema_map.get("anyOf"))
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty());
    if let Some(alternatives) = alternatives {
        let valid = alternatives.iter().any(|alternative| {
            let mut candidate = Vec::new();
            validate_schema_node(value, alternative, path, &mut candidate);
            candidate.is_empty()
        });
        if !valid {
            issues.push(ToolIssue::new(
                path,
                "不符合任一允许的参数结构。".to_string(),
            ));
        }
        return;
    }

    match schema_map.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(value_map) = value.as_object() else {
                issues.push(ToolIssue::new(path, "必须是 object。".to_string()));
                return;
            };
            let empty = Map::new();
            let properties = schema_map
                .get("properties")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            if let Some(Value::Array(required)) = schema_map.get("required") {
                for key in required.iter().filter_map(Value::as_str) {
                    if !value_map.contains_key(key) {
                        issues.push(ToolIssue::new(
                            &format!("{path}.{key}"),
                            "缺少必填字段。".to_string(),
                        ));
                    }
                }
            }
            if schema_map.get("additionalProperties") == Some(&Value::Bool(false)) {
                for key in value_map.keys() {
                    if !properties.contains_key(key) {
                        issues.push(ToolIssue::new(
                            &format!("{path}.{key}"),
                            "不是声明的字段。".to_string(),
                        ));
                    }
                }
            }
            validate_number_bound(
                value,
                schema_map,
                path,
                issues,
                "minProperties",
                "属性至少为",
            );
            validate_number_bound(
                value,
                schema_map,
                path,
                issues,
                "maxProperties",
                "属性最多为",
            );
            for (key, child_schema) in properties {
                if let Some(child_value) = value_map.get(key) {
                    validate_schema_node(
                        child_value,
                        child_schema,
                        &format!("{path}.{key}"),
                        issues,
                    );
                }
            }
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                issues.push(ToolIssue::new(path, "必须是 array。".to_string()));
                return;
            };
            validate_number_bound(value, schema_map, path, issues, "minItems", "至少包含");
            validate_number_bound(value, schema_map, path, issues, "maxItems", "最多包含");
            if let Some(item_schema) = schema_map.get("items") {
                if item_schema.is_object() {
                    for (index, item) in items.iter().enumerate() {
                        validate_schema_node(
                            item,
                            item_schema,
                            &format!("{path}[{index}]"),
                            issues,
                        );
                    }
                }
            }
        }
        Some("string") => {
            let Some(text) = value.as_str() else {
                issues.push(ToolIssue::new(path, "必须是 string。".to_string()));
                return;
            };
            validate_number_bound(value, schema_map, path, issues, "minLength", "长度至少为");
            validate_number_bound(value, schema_map, path, issues, "maxLength", "长度最多为");
            if let Some(pattern) = schema_map.get("pattern").and_then(Value::as_str) {
                if !pattern_is_literal(pattern) {
                    // 正则子集未搬：当前工具 Schema 未使用 pattern（见 crate README）。
                } else if !text.contains(pattern) {
                    issues.push(ToolIssue::new(path, "不符合字段格式要求。".to_string()));
                }
            }
        }
        Some("integer") => {
            if !matches!(value, Value::Number(number) if number.is_i64() || number.is_u64()) {
                issues.push(ToolIssue::new(path, "必须是 integer。".to_string()));
                return;
            }
            validate_number_bound(value, schema_map, path, issues, "minimum", "不能小于");
            validate_number_bound(value, schema_map, path, issues, "maximum", "不能大于");
        }
        Some("number") => {
            if !value.is_number() {
                issues.push(ToolIssue::new(path, "必须是 number。".to_string()));
                return;
            }
            validate_number_bound(value, schema_map, path, issues, "minimum", "不能小于");
            validate_number_bound(value, schema_map, path, issues, "maximum", "不能大于");
        }
        Some("boolean") => {
            if !value.is_boolean() {
                issues.push(ToolIssue::new(path, "必须是 boolean。".to_string()));
            }
        }
        Some("null") if !value.is_null() => {
            issues.push(ToolIssue::new(path, "必须是 null。".to_string()));
        }
        _ => {}
    }
}

fn pattern_is_literal(pattern: &str) -> bool {
    !pattern.is_empty()
        && pattern
            .chars()
            .all(|item| item.is_alphanumeric() || item == '_' || item == '-')
}

fn validate_number_bound(
    value: &Value,
    schema: &Map<String, Value>,
    path: &str,
    issues: &mut Vec<ToolIssue>,
    key: &str,
    message_prefix: &str,
) {
    let Some(bound) = schema.get(key).filter(|item| item.is_number()) else {
        return;
    };
    let comparable = match key {
        "minLength" | "maxLength" => match value.as_str() {
            Some(text) => text.chars().count() as f64,
            None => return,
        },
        "minItems" | "maxItems" => match value.as_array() {
            Some(items) => items.len() as f64,
            None => return,
        },
        "minProperties" | "maxProperties" => match value.as_object() {
            Some(map) => map.len() as f64,
            None => return,
        },
        _ => match value.as_f64() {
            Some(number) => number,
            None => return,
        },
    };
    let target = bound.as_f64().unwrap_or_default();
    let violated = if key.starts_with("min") {
        comparable < target
    } else if key.starts_with("max") {
        comparable > target
    } else if key == "minimum" {
        comparable < target
    } else if key == "maximum" {
        comparable > target
    } else {
        false
    };
    if violated {
        issues.push(ToolIssue::new(
            path,
            format!("{message_prefix} {}。", python_number_text(bound)),
        ));
    }
}

/// 目录检索用的有界整数：只认真正的整数（布尔与非整数一律回落默认值）。
pub fn bounded_int(value: Option<&Value>, default: i64, minimum: i64, maximum: i64) -> i64 {
    let Some(value) = value else {
        return default;
    };
    let Some(parsed) = value.as_i64() else {
        return default;
    };
    parsed.clamp(minimum, maximum)
}

// --------------------------------------------------------------------- 结果信封

/// 结构化错误信封：`schema_version` + `error{code,message,retryable}`。
pub fn error_result(
    code: &str,
    message: &str,
    tool_name: &str,
    retryable: bool,
    extra: Option<&Map<String, Value>>,
) -> ToolResult {
    let mut error = Map::new();
    error.insert("code".to_string(), Value::from(code));
    error.insert("message".to_string(), Value::from(message));
    error.insert("retryable".to_string(), Value::from(retryable));
    if let Some(extra) = extra {
        for (key, value) in extra {
            error.insert(key.clone(), value.clone());
        }
    }
    let mut payload = Map::new();
    payload.insert("schema_version".to_string(), Value::from(1));
    payload.insert("ok".to_string(), Value::from(false));
    payload.insert("error".to_string(), Value::Object(error));
    if !tool_name.is_empty() {
        payload.insert("tool_name".to_string(), Value::from(tool_name));
    }
    let text = python_dumps(&Value::Object(payload), 2);
    ToolResult {
        ok: false,
        output: text.clone(),
        full_output: text,
        ..ToolResult::default()
    }
}

/// 把 Host 二次校验失败转换成可供模型修正的结构化结果。
pub fn tool_validation_error_result(
    tool_name: &str,
    argument_schema: &str,
    issues: &[ToolIssue],
) -> ToolResult {
    let mut extra = Map::new();
    extra.insert(
        "issues".to_string(),
        Value::Array(issues.iter().map(ToolIssue::to_value).collect()),
    );
    extra.insert("contract".to_string(), compact_tool_schema(argument_schema));
    error_result(
        "invalid_arguments",
        &format!("工具 {tool_name} 的参数未通过 Schema 校验。"),
        tool_name,
        true,
        Some(&extra),
    )
}

/// `json.dumps(data, ensure_ascii=False, indent=2)` 形态的成功结果。
pub fn json_tool_result(data: &Value) -> ToolResult {
    ToolResult {
        ok: true,
        output: python_dumps(data, 2),
        ..ToolResult::default()
    }
}

pub fn mcp_prompt_arguments_error() -> ToolResult {
    ToolResult {
        ok: false,
        output: "arguments 必须是 JSON 对象。".to_string(),
        ..ToolResult::default()
    }
}

/// MCP 调用结果的可见字段（对应 `MCPToolResult` 等）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpResultFields {
    pub ok: bool,
    pub server_name: String,
    pub item_name: String,
    pub audit_id: String,
    pub duration_ms: i64,
    pub error_code: String,
    pub retryable: bool,
    pub output: String,
    pub full_output: String,
}

/// 组装 MCP 结果字段（供宿主与对照测试使用；不涉及任何网络调用）。
#[allow(clippy::too_many_arguments)]
pub fn mcp_fields(
    ok: bool,
    server_name: &str,
    item_name: &str,
    audit_id: &str,
    duration_ms: i64,
    error_code: &str,
    retryable: bool,
    output: &str,
    full_output: &str,
) -> McpResultFields {
    McpResultFields {
        ok,
        server_name: server_name.to_string(),
        item_name: item_name.to_string(),
        audit_id: audit_id.to_string(),
        duration_ms,
        error_code: error_code.to_string(),
        retryable,
        output: output.to_string(),
        full_output: full_output.to_string(),
    }
}

/// MCP 结果文本拼接：返回 (可见输出, 完整输出)，两者相同时复用同一字符串。
pub fn join_mcp_output(
    header_parts: &[String],
    output: &str,
    full_output: &str,
) -> (String, String) {
    let text = format!("{}\n输出：\n{output}", header_parts.join("\n"));
    if full_output.is_empty() || full_output == output {
        return (text.clone(), text);
    }
    let full_text = format!("{}\n输出：\n{full_output}", header_parts.join("\n"));
    (text, full_text)
}

fn mcp_result(fields: McpResultFields, kind: &str) -> ToolResult {
    let label = match kind {
        "tool" => format!("MCP Tool：{}.{}", fields.server_name, fields.item_name),
        "resource" => format!("MCP Resource：{}:{}", fields.server_name, fields.item_name),
        _ => format!("MCP Prompt：{}.{}", fields.server_name, fields.item_name),
    };
    let mut parts = vec![label];
    if kind == "tool" {
        parts.push(format!("审计 ID：{}", fields.audit_id));
    }
    parts.push(format!("耗时：{} ms", fields.duration_ms));
    if !fields.error_code.is_empty() {
        parts.push(format!("错误码：{}", fields.error_code));
    }
    if fields.retryable {
        parts.push("可重试：是".to_string());
    }
    let (text, full_text) = join_mcp_output(&parts, &fields.output, &fields.full_output);
    ToolResult {
        ok: fields.ok,
        output: text,
        full_output: full_text,
        ..ToolResult::default()
    }
}

pub fn mcp_tool_result(fields: McpResultFields) -> ToolResult {
    mcp_result(fields, "tool")
}

pub fn mcp_resource_result(fields: McpResultFields) -> ToolResult {
    mcp_result(fields, "resource")
}

pub fn mcp_prompt_result(fields: McpResultFields) -> ToolResult {
    mcp_result(fields, "prompt")
}

/// 必填字符串列表：非列表或空项一律丢弃，逐项 `strip()`。
pub fn read_required_string_list(arguments: &Map<String, Value>, key: &str) -> Vec<String> {
    let Some(Value::Array(items)) = arguments.get(key) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .collect()
}

/// 可选字符串列表：缺省或非列表返回 `None`，其余与必填同规则。
pub fn read_optional_string_list(arguments: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    match arguments.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::Array(_)) => Some(read_required_string_list(arguments, key)),
        _ => None,
    }
}

/// 工具参数里的有界整数：`int(value)` 语义（字符串可解析、浮点截断），
/// 布尔与不可解析值回落默认值，其余夹到 `[1, maximum]`。
pub fn read_limited_int(
    arguments: &Map<String, Value>,
    key: &str,
    default: i64,
    maximum: i64,
) -> i64 {
    let Some(value) = arguments.get(key) else {
        return default;
    };
    let parsed = match value {
        Value::Bool(_) => return default,
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|item| item.trunc() as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed
        .map(|item| item.clamp(1, std::cmp::max(1, maximum)))
        .unwrap_or(default)
}

#[cfg(test)]
mod compact_schema_tests {
    use super::*;
    use serde_json::json;

    /// 深嵌套（展开 `$ref` 后的真实形状）不得把 `required`/`type` 截断成对象。
    ///
    /// 旧实现在深度 >6 时一律返回 `{"type": "object"}`：`required` 会从字符串数组
    /// 变成对象、`type` 会从字符串变成对象，整份工具定义被严格网关判成
    /// `invalid_function_parameters`（CodeBuddy 11129）。
    #[test]
    fn deep_nodes_keep_required_and_type_shapes() {
        let mut leaf = json!({
            "type": "object",
            "properties": {"index": {"type": "integer"}},
            "required": ["index"]
        });
        // 在 leaf 外面套 10 层 properties，模拟展开 $defs 之后的嵌套。
        for _ in 0..10 {
            leaf = json!({"type": "object", "properties": {"child": leaf}});
        }
        let compacted = compact_tool_schema(&leaf.to_string());
        let mut required_shapes: Vec<&Value> = Vec::new();
        let mut type_shapes: Vec<&Value> = Vec::new();
        fn walk<'a>(node: &'a Value, required: &mut Vec<&'a Value>, types: &mut Vec<&'a Value>) {
            match node {
                Value::Object(map) => {
                    if let Some(value) = map.get("required") {
                        required.push(value);
                    }
                    if let Some(value) = map.get("type") {
                        types.push(value);
                    }
                    for child in map.values() {
                        walk(child, required, types);
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        walk(item, required, types);
                    }
                }
                _ => {}
            }
        }
        walk(&compacted, &mut required_shapes, &mut type_shapes);
        assert!(!required_shapes.is_empty(), "深层 required 被整个丢了：{compacted}");
        for value in required_shapes {
            assert!(value.is_array(), "required 必须是数组：{value}");
        }
        for value in type_shapes {
            assert!(value.is_string(), "type 必须是字符串：{value}");
        }
    }

    /// 超过压缩深度上限时退成空 Schema（任意值），不能伪造 `type: object`。
    #[test]
    fn beyond_depth_limit_falls_back_to_empty_schema() {
        let mut node = json!({"type": "string"});
        for _ in 0..40 {
            node = json!({"type": "object", "properties": {"child": node}});
        }
        let compacted = compact_tool_schema(&node.to_string());
        let mut tail = &compacted;
        let mut depth = 0;
        while let Some(child) = tail.get("properties").and_then(|props| props.get("child")) {
            tail = child;
            depth += 1;
        }
        assert!(depth > 25, "递归链被截得太早：{depth}");
        assert_eq!(
            tail.as_object().map(serde_json::Map::len),
            Some(0),
            "深度回退必须是空 Schema：{tail}"
        );
    }
}
