//! 内核自持的 `computer_use` 工具：把桌面操作交给专职子代理。
//!
//! 与 `subagent` 同类（子回合需要模型运行时，因此由内核自持、宿主只声明工具名），
//! 但有四点不同：
//!
//! - **并发恒为 1**：桌面是独占资源，两个子回合并发会互抢前台窗口与焦点。
//! - **按时间收敛**：不设步数上限，靠 `timeout_seconds` 兜底，超时按已完成进度收尾。
//! - **可主动停下**：子代理判定受阻时经 `stop_check` 正常结束，状态为 `blocked`。
//! - **免审**：本工具进宿主自持白名单，子代理内部批次同样不经人工确认。
//!
//! 默认还会把父代理的对话作为背景带进子回合（`[computer_use] inherit_context`，单次调用
//! 可用 `inherit_context=false` 关掉）：桌面任务的目标往往在上下文里，让子代理重述一遍
//! 既费 Token 又容易丢条件。
//!
//! 专职子代理不进 `subagent` 的角色枚举（见 `is_reserved_role`），模型只能经本工具驱动它。

use std::sync::{Mutex, MutexGuard, OnceLock};

use omnicrawl_config::core::runtime::ConfigEnvironment;
use omnicrawl_config::features::computer_use::{load_computer_use_config, ComputerUseConfig};
use omnicrawl_controllers::subagents::coordinator::is_reserved_role;
use omnicrawl_controllers::subagents::definitions::{AgentDefinition, AgentDefinitionRegistry};
use omnicrawl_controllers::tool_catalog::windows_tool_specs;
use omnicrawl_controllers::tool_declarations;
use serde_json::{json, Map, Value};

/// 工具名：与工具目录里的 `computer_use` 一致。
pub const COMPUTER_USE_TOOL_NAME: &str = "computer_use";
/// 专职子代理的角色名（定义文件 `assets/templates/subagents/computer-use.md`）。
pub const COMPUTER_USE_ROLE: &str = "computer-use";
/// 子代理允许使用的工具：桌面四件套加看图与只读排错。
const CHILD_TOOLS: [&str; 7] = [
    "windows_window",
    "windows_screenshot",
    "windows_input",
    "windows_control",
    "windows_batch",
    "read_image",
    "read",
];

/// 桌面操作的全局互斥：进程内同时只允许一个 Computer Use 子回合。
///
/// 用 `Mutex` 而不是让第二次调用失败——排队更符合「主代理连着做两步」的用法，
/// 排队等待的时间计入时间预算。
fn desktop_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 取得桌面独占权；锁中毒只会让后续调用一直失败，因此忽略毒化继续用。
pub fn acquire_desktop() -> MutexGuard<'static, ()> {
    desktop_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 装入内核对 Computer Use 的运行期视图。
pub struct ComputerUseRuntime {
    pub config: ComputerUseConfig,
    pub definition: AgentDefinition,
}

impl ComputerUseRuntime {
    /// 从进程环境读数：开关与预算来自 `config.toml` 的 `[computer_use]`。
    pub fn load() -> Result<Self, String> {
        let env = ConfigEnvironment::from_process();
        let config = load_computer_use_config(&env, None)
            .map_err(|error| error.message().to_string())?
            .normalize()
            .map_err(|error| error.message().to_string())?;
        if !config.active() {
            return Err(disabled_text());
        }
        let definition = load_definition(&env)?;
        Ok(Self { config, definition })
    }

    /// 校验并读取 `prompt`，顺带取出可选的 `timeout_seconds`。
    ///
    /// 返回 `(prompt, timeout_seconds)`；没有给超时就用配置里的默认值。
    pub fn read_prompt(&self, arguments: &Map<String, Value>) -> Result<(String, f64), String> {
        let prompt = match arguments.get("prompt") {
            Some(Value::String(text)) => text.trim().to_string(),
            _ => return Err(invalid_argument("prompt 必须是非空字符串。")),
        };
        if prompt.is_empty() {
            return Err(invalid_argument("prompt 必须是非空字符串。"));
        }
        let timeout = match arguments.get("timeout_seconds") {
            None | Some(Value::Null) => self.config.timeout_seconds,
            Some(Value::Number(number)) => number
                .as_f64()
                .ok_or_else(|| invalid_argument("timeout_seconds 必须是数字。"))?,
            Some(_) => return Err(invalid_argument("timeout_seconds 必须是数字。")),
        };
        if timeout <= 0.0 || timeout > 3_600.0 {
            return Err(invalid_argument(
                "timeout_seconds 必须在 0 到 3600 秒之间。",
            ));
        }
        Ok((prompt, timeout))
    }

    /// 本次调用是否继承父代理对话：配置是总开关，参数只能在此基础上关闭。
    pub fn read_inherit_context(&self, arguments: &Map<String, Value>) -> Result<bool, String> {
        resolve_inherit_context(
            self.config.inherit_context,
            arguments.get("inherit_context"),
        )
    }

    /// 子回合的结果投影：状态 + 摘要 + 截图路径，不含图片本身。
    pub fn result_payload(
        &self,
        status: &str,
        summary: &str,
        obstacle: &str,
        screenshots: &[String],
        model_turns: usize,
        tool_calls: usize,
    ) -> Value {
        json!({
            "status": status,
            "summary": summary,
            "obstacle": obstacle,
            "screenshots": screenshots,
            "usage": {
                "model_turns": model_turns,
                "tool_calls": tool_calls,
            },
        })
    }
}

/// 读取专职子代理定义；缺失或工具白名单被改坏时给出可诊断的错误。
fn load_definition(env: &ConfigEnvironment) -> Result<AgentDefinition, String> {
    let home = env.home().to_path_buf();
    let mut registry = AgentDefinitionRegistry::with_located_builtin(Some(home));
    let workspace = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    registry.discover(&workspace);
    if registry.get(COMPUTER_USE_ROLE).is_none() || !is_reserved_role(COMPUTER_USE_ROLE) {
        return Err(disabled_text());
    }
    // 走 `get` 而不是 `list_all`：专属角色靠 `is_reserved_role` 才被排除在枚举之外，
    // 但定义本身仍在索引里，这里要拿到的就是它。
    registry
        .get(COMPUTER_USE_ROLE)
        .cloned()
        .ok_or_else(disabled_text)
}

/// 子代理实际可用的工具：白名单直供，不再要求它出现在父工具表里。
///
/// 桌面操作由这个专职子代理全权负责，主代理因此**不再声明** `windows_*`；如果这里仍按
/// 「必须真的在父工具表里」过滤，子代理会一个桌面工具都拿不到，整个 Computer Use 直接失效。
/// 白名单本身就是能力边界：桌面四件套加看图与只读排错，不多不少。
///
/// 与 `select_profile_tools` 的区别：那条路按权限 profile 过滤，`windows_*` 不在任何
/// profile 的白名单里，因此专职子代理必须走这份独立选择。
pub fn child_tool_names() -> Vec<String> {
    let mut names: Vec<String> = CHILD_TOOLS.iter().map(|name| (*name).to_string()).collect();
    names.sort();
    names.dedup();
    names
}

/// 子代理的工具声明（provider 形状：`type` + `function{name,description,parameters}`）。
///
/// 与 [`child_tool_names`] 配对：**白名单里的每一项都必须有一条声明**。不能像普通子代理
/// 那样从父工具表取交集——主代理不声明 `windows_*`，那样过滤出来是空表，模型连桌面工具
/// 叫什么都不知道，Computer Use 等于没有能力。
///
/// 父表里恰好也有的（`read` / `read_image`）沿用父表那份：宿主已经把它收敛成
/// 各网关都认的形状，重建一遍只会引入差异。缺的按内置目录现造，用的是与宿主同一个
/// [`tool_declarations::declaration`]——示例式契约怎么推断成 Schema 只该有一处说法。
pub fn child_tool_declarations(parent: &[Value], tool_names: &[String]) -> Vec<Value> {
    let mut declarations: Vec<Value> = Vec::new();
    for name in tool_names {
        if let Some(found) = parent
            .iter()
            .find(|item| declaration_name(item) == Some(name.as_str()))
        {
            declarations.push(found.clone());
            continue;
        }
        if let Some(spec) = windows_tool_specs()
            .into_iter()
            .find(|spec| &spec.name == name)
        {
            declarations.push(tool_declarations::declaration(&spec));
        }
    }
    declarations
}

/// 一条声明里的工具名。
fn declaration_name(item: &Value) -> Option<&str> {
    item.pointer("/function/name").and_then(Value::as_str)
}

/// 从子代理收尾文本里取结构化回报；解析不出时退化为纯文本摘要。
///
/// 子代理被要求以 JSON 收尾（见角色定义），但它不一定照做，因此这里必须容错：
/// 找不到 JSON 就把整段文本当 `summary`，状态按 `completed` 处理。
pub fn parse_child_report(text: &str) -> (String, String, String, Vec<String>) {
    let trimmed = text.trim();
    let candidate = extract_json_object(trimmed);
    if let Some(object) = candidate {
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("completed")
            .to_lowercase();
        let status = if status == "blocked" {
            "blocked"
        } else {
            "completed"
        };
        let summary = object
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let obstacle = object
            .get("obstacle")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let screenshots: Vec<String> = object
            .get("screenshots")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !summary.is_empty() || status == "blocked" {
            return (status.to_string(), summary, obstacle, screenshots);
        }
    }
    (
        "completed".to_string(),
        trimmed.to_string(),
        String::new(),
        Vec::new(),
    )
}

/// 从文本里挑出最后一个完整的 JSON 对象：子代理常在 JSON 前后夹带说明。
fn extract_json_object(text: &str) -> Option<Map<String, Value>> {
    let bytes = text.as_bytes();
    let mut starts: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut start: Option<usize> = None;
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start = Some(index);
                }
                depth += 1;
            }
            b'}' => {
                if depth == 0 {
                    continue;
                }
                depth -= 1;
                if depth == 0 {
                    if let Some(begin) = start.take() {
                        starts.push(begin);
                    }
                }
            }
            _ => {}
        }
    }
    // 倒序取：真正的回报是收尾那段，前面的示例 JSON 可能更早出现。
    for begin in starts.into_iter().rev() {
        let mut end = text.len();
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        for (offset, byte) in text[begin..].bytes().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = begin + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&text[begin..end]) {
            return Some(object);
        }
    }
    None
}

/// 从子代理的工具调用记录里收集截图路径。
///
/// `windows_screenshot` 把路径放在顶层 `path`；`windows_input` / `windows_control` /
/// `windows_window` 的确认截图放在 `screenshot.path`；`windows_batch` 的 `shot` 步骤
/// 各有一张，放在 `shots[].path`。子代理不一定把路径写进收尾 JSON，这里补一份以防它漏掉，
/// 去重后按时间顺序返回。
pub fn collect_screenshots(observations: &[String]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for output in observations {
        let Ok(value) = serde_json::from_str::<Value>(output) else {
            continue;
        };
        let mut candidates: Vec<&str> = Vec::new();
        if let Some(path) = value.get("path").and_then(Value::as_str) {
            candidates.push(path);
        }
        if let Some(path) = value
            .pointer("/before/screenshot/path")
            .and_then(Value::as_str)
        {
            candidates.push(path);
        }
        if let Some(items) = value.get("shots").and_then(Value::as_array) {
            for item in items {
                if let Some(path) = item.get("path").and_then(Value::as_str) {
                    candidates.push(path);
                }
            }
        }
        if let Some(path) = value.pointer("/screenshot/path").and_then(Value::as_str) {
            candidates.push(path);
        }
        for path in candidates {
            let path = path.trim();
            if path.is_empty() || paths.iter().any(|item| item == path) {
                continue;
            }
            paths.push(path.to_string());
        }
    }
    // 只留最后几张：父代理关心的是最终画面，不是每一步。
    let keep = 3usize;
    if paths.len() > keep {
        paths.drain(0..paths.len() - keep);
    }
    paths
}

/// 把截图路径收敛成父代理能直接读取的形式，并去重。
///
/// 子代理回传的路径可能来自它自己的拼接：`C:\Users\...\.omnicrawl\...` 这种路径并不存在
/// （真实文件在工作区的 `.omnicrawl` 目录下），也常与工作区相对路径同时出现。父代理按
/// 这些路径调 `read_image` 会失败，因此这里按真实文件位置归一：工作区内的绝对路径转相对，
/// 不存在的路径按 `.omnicrawl/` 后缀找回工作区内的那一份，并按大小写不敏感口径去重。
pub fn normalize_screenshot_paths(
    paths: &[String],
    workspace: Option<&std::path::Path>,
) -> Vec<String> {
    let mut normalized: Vec<String> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in paths {
        let candidate = normalize_screenshot_path(raw, workspace);
        if candidate.is_empty() {
            continue;
        }
        let key = candidate.replace('/', "\\").to_lowercase();
        if seen.iter().any(|item| item == &key) {
            continue;
        }
        seen.push(key);
        normalized.push(candidate);
    }
    normalized
}

fn normalize_screenshot_path(raw: &str, workspace: Option<&std::path::Path>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let slash = trimmed.replace('/', "\\");
    let Some(workspace) = workspace else {
        return slash;
    };
    let native = slash.replace('\\', std::path::MAIN_SEPARATOR_STR);
    let path = std::path::Path::new(&native);
    let windows_drive = slash.as_bytes().get(1..3) == Some(b":\\");
    if path.is_absolute() || windows_drive {
        if path.is_file() {
            return match path.strip_prefix(workspace) {
                Ok(relative) => relative.to_string_lossy().to_string(),
                Err(_) => native,
            };
        }
        // 绝对路径不存在：按 `.omnicrawl` 后缀在工作区里找同一份文件。
        let lower = slash.to_ascii_lowercase();
        if let Some(index) = lower.find("\\.omnicrawl\\") {
            let relative = &native[index + 1..];
            if workspace.join(relative).is_file() {
                return relative.to_string();
            }
        }
    }
    native
}

/// 一次桌面子回合的结果：线程里产出，主线程据此投影给模型。
#[derive(Debug, Clone, Default)]
pub struct ComputerUseOutcome {
    /// `completed` / `blocked` / `timeout` / `cancelled` / `failed`。
    pub status: String,
    pub summary: String,
    /// 只在该子代理判定受阻时非空。
    pub obstacle: String,
    /// 子代理自己回报的截图路径。
    pub screenshots: Vec<String>,
    pub model_turns: usize,
    pub tool_calls: usize,
    /// 子回合里所有工具结果的原文：截图路径漏报时从这里补。
    pub tool_outputs: Vec<String>,
}

/// 子代理的初始消息：继承时以父代理对话开头（只作背景），末尾才是任务指令。
pub fn initial_messages(prompt: &str, history: &[Value], inherit: bool) -> Vec<Value> {
    let inherited = inherit && !history.is_empty();
    let mut messages = if inherited {
        history.to_vec()
    } else {
        Vec::new()
    };
    messages.push(task_message(prompt, inherited));
    messages
}

/// 子代理的任务消息：系统提示走角色定义，这里只放指令。
///
/// 带历史时补一句边界说明：子代理看到的是父代理的对话，不是它自己刚做过的操作，
/// 不写清楚它会重做一遍已经完成的步骤。
pub fn task_message(prompt: &str, inherited: bool) -> Value {
    let note = if inherited {
        "以上是父代理的对话历史，只作背景：不要重做其中已经完成的操作。\n"
    } else {
        ""
    };
    json!({
        "role": "user",
        "content": format!("<computer_use_task>\n{note}任务：\n{prompt}\n</computer_use_task>"),
    })
}

/// 从父请求快照里剥掉宿主上下文（项目规范、Skill、运行环境）。
///
/// 子回合会用自己的那份重新插一遍，重复发送只会白烧 Token；前缀对不上说明快照来自
/// 另一套上下文（回合中途改过设置），这时宁可整段不用，也不发一份可能重复的历史。
pub fn strip_context<'a>(live: &'a [Value], context: &[Value]) -> &'a [Value] {
    match live.strip_prefix(context) {
        Some(rest) if !rest.is_empty() => rest,
        _ => &[],
    }
}

/// 继承开关的解析：配置是总开关，调用参数只能把它关掉，不能反向打开。
///
/// 参数缺省按「要继承」处理：默认行为必须与配置默认值一致，否则设置页写着默认开、
/// 实际却要靠每次调用显式传参才生效。
pub fn resolve_inherit_context(configured: bool, argument: Option<&Value>) -> Result<bool, String> {
    let requested = match argument {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(invalid_argument("inherit_context 必须是布尔值。")),
    };
    Ok(configured && requested)
}

pub fn disabled_text() -> String {
    json!({
        "error": {
            "code": "COMPUTER_USE_DISABLED",
            "message": "Computer Use 未启用。请在配置中设置 computer_use.enabled=true。",
        }
    })
    .to_string()
}

fn invalid_argument(message: &str) -> String {
    json!({
        "error": {
            "code": "INVALID_ARGUMENTS",
            "message": message,
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_role_never_enters_enumeration() {
        assert!(is_reserved_role("computer-use"));
        assert!(is_reserved_role(" Computer-Use "));
        assert!(!is_reserved_role("explore"));
    }

    #[test]
    fn report_json_is_parsed_from_surrounding_text() {
        let text = "我先查看了窗口。\n{\"status\": \"blocked\", \"summary\": \"找不到保存按钮\", \
                    \"obstacle\": \"窗口高度不足\", \"screenshots\": [\"a.png\"]}\n以上。";
        let (status, summary, obstacle, screenshots) = parse_child_report(text);
        assert_eq!(status, "blocked");
        assert_eq!(summary, "找不到保存按钮");
        assert_eq!(obstacle, "窗口高度不足");
        assert_eq!(screenshots, vec!["a.png".to_string()]);
    }

    #[test]
    fn plain_text_falls_back_to_completed_summary() {
        let (status, summary, obstacle, screenshots) = parse_child_report("  已经点完了  ");
        assert_eq!(status, "completed");
        assert_eq!(summary, "已经点完了");
        assert!(obstacle.is_empty());
        assert!(screenshots.is_empty());
    }

    #[test]
    fn unknown_status_is_normalised_to_completed() {
        let text = "{\"status\": \"whatever\", \"summary\": \"完成\"}";
        let (status, summary, _, _) = parse_child_report(text);
        assert_eq!(status, "completed");
        assert_eq!(summary, "完成");
    }

    /// 继承开启：父对话在前，任务指令收尾，并带「只作背景」的边界说明。
    #[test]
    fn inherited_history_comes_before_the_task_message() {
        let history = vec![
            json!({"role": "user", "content": "把这份表格填好"}),
            json!({"role": "assistant", "content": "已打开表格"}),
        ];
        let messages = initial_messages("点保存", &history, true);
        assert_eq!(messages.len(), 3, "父对话两条 + 任务一条：{messages:?}");
        assert_eq!(messages[0], history[0]);
        assert_eq!(messages[1], history[1]);
        let task = messages[2]["content"].as_str().expect("任务消息要有正文");
        assert!(task.contains("只作背景"), "带历史时要有边界说明：{task}");
        assert!(task.contains("点保存"), "{task}");
    }

    /// 关闭继承或历史为空：只剩一条任务消息，边界说明也不该出现。
    #[test]
    fn fresh_child_sees_only_the_task() {
        let history = vec![json!({"role": "user", "content": "旧对话"})];
        for messages in [
            initial_messages("点保存", &history, false),
            initial_messages("点保存", &[], true),
        ] {
            assert_eq!(messages.len(), 1, "{messages:?}");
            let task = messages[0]["content"].as_str().expect("任务消息要有正文");
            assert!(!task.contains("只作背景"), "{task}");
            assert!(task.contains("点保存"), "{task}");
        }
    }

    /// 宿主上下文要从父快照里剥掉；前缀对不上就整段不继承，避免重复发送。
    #[test]
    fn context_messages_are_stripped_before_inheritance() {
        let context = vec![json!({"role": "user", "content": "项目规范"})];
        let history = vec![json!({"role": "user", "content": "打开记事本"})];
        let live: Vec<Value> = context.iter().chain(history.iter()).cloned().collect();
        assert_eq!(strip_context(&live, &context), history.as_slice());

        let other = vec![json!({"role": "user", "content": "另一套规范"})];
        let mismatched: Vec<Value> = other.iter().chain(history.iter()).cloned().collect();
        assert!(
            strip_context(&mismatched, &context).is_empty(),
            "前缀不符时不继承"
        );
    }

    /// 配置是总开关：参数能把继承关掉，但打不开已经关掉的总开关。
    #[test]
    fn inherit_switch_is_config_gated() {
        assert!(resolve_inherit_context(true, None).unwrap_or(false));
        assert!(resolve_inherit_context(true, Some(&json!(true))).unwrap_or(false));
        assert!(!resolve_inherit_context(true, Some(&json!(false))).unwrap_or(true));
        assert!(!resolve_inherit_context(false, None).unwrap_or(true));
        assert!(
            !resolve_inherit_context(false, Some(&json!(true))).unwrap_or(true),
            "配置关掉后参数不能反向打开"
        );
        assert!(resolve_inherit_context(true, Some(&json!("false"))).is_err());
    }

    /// 白名单直供：主代理不再声明 `windows_*`，子代理的工具也不能因此清空。
    #[test]
    fn child_tools_come_from_the_whitelist() {
        let names = child_tool_names();
        for expected in [
            "windows_window",
            "windows_screenshot",
            "windows_input",
            "windows_control",
            "windows_batch",
            "read_image",
            "read",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "缺少 {expected}：{names:?}"
            );
        }
        assert_eq!(
            names.len(),
            CHILD_TOOLS.len(),
            "白名单之外的不得混入：{names:?}"
        );
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "顺序稳定：{names:?}");
    }

    /// 白名单里的每一项都必须有声明：父表没有 `windows_*`（主代理不声明它们），
    /// 子代理必须自己补齐，否则模型一个桌面工具都看不到。
    #[test]
    fn child_declarations_cover_the_whole_whitelist() {
        // 父表只给白名单里的非桌面项：这正是主代理真实的声明形状。
        let parent = vec![
            json!({"type": "function", "function": {"name": "read"}}),
            json!({"type": "function", "function": {"name": "read_image"}}),
            // 父表里的其它工具不该混进子代理。
            json!({"type": "function", "function": {"name": "powershell"}}),
        ];
        let declarations = child_tool_declarations(&parent, &child_tool_names());
        let names: Vec<&str> = declarations
            .iter()
            .filter_map(|item| item.pointer("/function/name").and_then(Value::as_str))
            .collect();
        for expected in [
            "windows_window",
            "windows_screenshot",
            "windows_input",
            "windows_control",
            "windows_batch",
            "read_image",
            "read",
        ] {
            assert!(
                names.contains(&expected),
                "子代理缺少 {expected}：{names:?}"
            );
        }
        assert_eq!(
            names.len(),
            CHILD_TOOLS.len(),
            "白名单之外不得混入：{names:?}"
        );
        assert!(
            !names.contains(&"powershell"),
            "父表里的非白名单工具不得混入：{names:?}"
        );
    }

    /// 现场补出来的桌面声明要能直接用：示例式契约要被推断成真 JSON Schema。
    #[test]
    fn generated_desktop_declarations_carry_a_usable_schema() {
        let declarations = child_tool_declarations(&[], &["windows_control".to_string()]);
        assert_eq!(declarations.len(), 1);
        let item = &declarations[0];
        assert_eq!(item["type"], "function");
        assert_eq!(item["function"]["name"], "windows_control");
        let parameters = &item["function"]["parameters"];
        assert_eq!(
            parameters["type"], "object",
            "参数契约要是对象：{parameters}"
        );
        let properties = parameters["properties"]
            .as_object()
            .expect("参数契约要带 properties");
        // 示例式契约里的键要真的被推断出来，否则模型不知道能传什么。
        assert!(
            properties.contains_key("action") && properties.contains_key("window_handle"),
            "应当推断出示例里的键：{:?}",
            properties.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            properties["action"]["type"], "string",
            "示例里的字符串要推断成 string：{}",
            properties["action"]
        );
        assert!(
            !item["function"]["description"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "声明必须带说明，否则模型不知道这个工具做什么"
        );
    }

    #[test]
    fn desktop_observation_and_address_parameters_are_declared() {
        for (tool, keys) in [
            (
                "windows_control",
                &["element_id", "tree_rev", "diff", "settle_ms"][..],
            ),
            ("windows_batch", &["frame_id", "observe", "settle_ms"]),
            ("windows_input", &["frame_id", "observe", "settle_ms"]),
            ("windows_window", &["observe", "settle_ms"]),
        ] {
            let declarations = child_tool_declarations(&[], &[tool.to_string()]);
            let props = &declarations[0]["function"]["parameters"]["properties"];
            for key in keys {
                assert!(props.get(*key).is_some(), "{tool} {key}");
            }
            if tool == "windows_batch" {
                assert_eq!(
                    props["steps"]["items"]["properties"]["element_id"]["type"],
                    "string"
                );
            }
        }
    }

    #[test]
    fn screenshots_are_deduplicated_and_bounded() {
        let observations = vec![
            json!({"path": "a.png"}).to_string(),
            json!({"path": "b.png"}).to_string(),
            json!({"path": "a.png"}).to_string(),
            json!({"path": "c.png"}).to_string(),
            json!({"path": "d.png"}).to_string(),
        ];
        let paths = collect_screenshots(&observations);
        assert_eq!(paths, vec!["b.png", "c.png", "d.png"]);
    }

    #[test]
    fn operation_snapshots_count_as_screenshots() {
        // 输入类工具把确认截图放在 `screenshot.path`，漏了它父代理就只剩空列表。
        let observations = vec![
            json!({"action": "click", "screenshot": {"path": "click.png"}}).to_string(),
            json!({"action": "list", "controls": []}).to_string(),
        ];
        assert_eq!(collect_screenshots(&observations), vec!["click.png"]);
    }

    #[test]
    fn batch_shot_steps_count_as_screenshots() {
        let ordered = json!({"before":{"screenshot":{"path":"first.png"}},"shots":[{"path":"middle.png"}],"screenshot":{"path":"last.png"}});
        assert_eq!(
            collect_screenshots(&[ordered.to_string()]),
            vec!["first.png", "middle.png", "last.png"]
        );
        let observations = vec![json!({
            "action": "batch",
            "before":{"screenshot":{"path":"first.png"}},"screenshot":{"path":"last.png"},
            "shots": [
                {"label": "after_scroll_1", "path": ".omnicrawl/.agent_tmp/images/a.png"},
                {"label": "after_scroll_2", "path": ".omnicrawl/.agent_tmp/images/b.png"},
            ]
        })
        .to_string()];
        assert_eq!(
            collect_screenshots(&observations),
            vec![
                ".omnicrawl/.agent_tmp/images/a.png",
                ".omnicrawl/.agent_tmp/images/b.png",
                "last.png"
            ]
        );
    }

    /// 子代理回报的绝对路径可能根本不存在（真实文件在工作区 `.omnicrawl` 下），
    /// 归一后应只剩工作区相对路径，且与已有的相对写法去重。
    #[test]
    fn screenshot_paths_are_normalized_to_workspace_relative() {
        let workspace =
            std::env::temp_dir().join(format!("omnicrawl-shot-normalize-{}", std::process::id()));
        let image = workspace
            .join(".omnicrawl")
            .join(".agent_tmp")
            .join("images")
            .join("shot.png");
        std::fs::create_dir_all(image.parent().expect("图片目录")).expect("建图片目录");
        std::fs::write(&image, b"png").expect("写图片");

        let bogus = "C:\\Users\\Administrator\\.omnicrawl\\.agent_tmp\\images\\shot.png";
        let relative = ".omnicrawl\\.agent_tmp\\images\\shot.png";
        let paths = vec![bogus.to_string(), relative.to_string()];
        let normalized = normalize_screenshot_paths(&paths, Some(&workspace));
        assert_eq!(normalized, vec![image.strip_prefix(&workspace).unwrap().to_string_lossy()]);
        assert!(
            workspace.join(&normalized[0]).is_file(),
            "归一后的路径必须真的是父代理能读到的文件"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn screenshot_paths_dedupe_case_insensitively() {
        let paths = vec![
            "a\\shot.png".to_string(),
            "A\\SHOT.PNG".to_string(),
            "b\\shot.png".to_string(),
        ];
        assert_eq!(
            normalize_screenshot_paths(&paths, None),
            vec!["a\\shot.png", "b\\shot.png"]
        );
    }
}
