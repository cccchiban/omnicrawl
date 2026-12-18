//! `agent/subagents/read_only_commands.py` 的判定构件。
//!
//! 只读子代理只能跑一小撮可审计的命令；这里收的是与 shell 解析无关的那一层：
//! 可执行名归一化、命令链分段、curl 与浏览器 CLI 的写入判定。
//! 依赖 `shlex` 的「按 token 判定」与主入口 `read_only_command_denial_reason` 仍在宿主。

/// 受只读策略保护的命令工具名。
pub const READ_ONLY_COMMAND_TOOL_NAMES: [&str; 3] = ["bash", "powershell", "monitor"];

pub const BASH_COMMANDS: [&str; 30] = [
    "agent-browser-cli",
    "basename",
    "cat",
    "curl",
    "date",
    "dirname",
    "du",
    "echo",
    "file",
    "find",
    "git",
    "grep",
    "head",
    "jq",
    "ls",
    "nl",
    "printf",
    "pwd",
    "rg",
    "sed",
    "sort",
    "stat",
    "tail",
    "tr",
    "tree",
    "uname",
    "uniq",
    "wc",
    "which",
    "whoami",
];

pub const POWERSHELL_COMMANDS: [&str; 24] = [
    "agent-browser-cli",
    "curl",
    "curl.exe",
    "format-list",
    "format-table",
    "get-childitem",
    "get-command",
    "get-content",
    "get-date",
    "get-item",
    "get-location",
    "get-process",
    "get-service",
    "git",
    "invoke-restmethod",
    "invoke-webrequest",
    "measure-object",
    "resolve-path",
    "rg",
    "select-object",
    "select-string",
    "sort-object",
    "test-path",
    "where.exe",
];

pub const BROWSER_COMMANDS: [&str; 22] = [
    "click",
    "close",
    "console",
    "doctor",
    "exec",
    "fill",
    "logs",
    "lookup",
    "mouse-click",
    "network",
    "open",
    "profile-label",
    "restart",
    "save-pdf",
    "scan",
    "screenshot",
    "send-keys",
    "snapshot",
    "status",
    "stop",
    "tabs",
    "tabtree",
];

/// curl 里会写本地文件的选项。
pub const CURL_FILE_FLAGS: [&str; 8] = [
    "--cookie-jar",
    "--dump-header",
    "--output",
    "--output-dir",
    "--remote-header-name",
    "--remote-name",
    "--trace",
    "--trace-ascii",
];

/// curl 里可能修改远端状态的选项。
pub const CURL_REMOTE_WRITE_FLAGS: [&str; 8] = [
    "--data",
    "--data-ascii",
    "--data-binary",
    "--data-raw",
    "--form",
    "--form-string",
    "--json",
    "--upload-file",
];

/// 会被判成「可能修改远端」的 HTTP 方法。
pub const CURL_REMOTE_WRITE_METHODS: [&str; 4] = ["delete", "patch", "post", "put"];

/// find 里会写文件或执行外部命令的动作。
pub const FIND_WRITE_ACTIONS: [&str; 8] = [
    "-delete", "-exec", "-execdir", "-fls", "-fprint", "-fprintf", "-ok", "-okdir",
];

/// 命令首个 token 归一化成可执行名：去引号、取末段路径、去 Windows 扩展名。
///
/// `curl.exe` 与 `where.exe` 保留扩展名——它们本身就是白名单里的独立条目。
pub fn normalized_executable(token: &str) -> String {
    let normalized = token
        .trim()
        .trim_matches(|ch| ch == '"' || ch == '\'')
        .replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let lowered = base.to_lowercase();
    for suffix in [".exe", ".cmd", ".bat"] {
        if lowered.ends_with(suffix) && !matches!(lowered.as_str(), "curl.exe" | "where.exe") {
            return lowered[..lowered.len() - suffix.len()].to_string();
        }
    }
    lowered
}

/// 把简单命令链拆成片段；任何重定向、空片段、未闭合引号都直接拒绝。
pub fn split_shell_segments(command: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current: Vec<char> = Vec::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if escaped {
            current.push(ch);
            escaped = false;
            index += 1;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            current.push(ch);
            escaped = true;
            index += 1;
            continue;
        }
        if let Some(active) = quote {
            current.push(ch);
            if ch == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            current.push(ch);
            index += 1;
            continue;
        }
        if ch == '>' || ch == '<' {
            return Err("不允许输入或输出重定向。".to_string());
        }
        if matches!(ch, ';' | '\n' | '|' | '&') {
            let segment = collect_segment(&current);
            if segment.is_empty() {
                return Err("命令链包含空片段。".to_string());
            }
            segments.push(segment);
            current.clear();
            if index + 1 < chars.len() && chars[index + 1] == ch {
                index += 1;
            }
            index += 1;
            continue;
        }
        current.push(ch);
        index += 1;
    }
    if quote.is_some() {
        return Err("命令包含未闭合引号。".to_string());
    }
    let segment = collect_segment(&current);
    if segment.is_empty() {
        return Err("命令为空。".to_string());
    }
    segments.push(segment);
    Ok(segments)
}

fn collect_segment(chars: &[char]) -> String {
    chars.iter().collect::<String>().trim().to_string()
}

/// curl 参数里的写入判定；返回空串表示看着只读。
pub fn curl_denial_reason(arguments: &[String]) -> Option<String> {
    for (index, token) in arguments.iter().enumerate() {
        let lowered = token.to_lowercase();
        let option = lowered
            .split_once('=')
            .map_or(lowered.as_str(), |(head, _)| head)
            .to_string();
        if CURL_REMOTE_WRITE_FLAGS.contains(&option.as_str())
            || token.starts_with("-d")
            || token.starts_with("-F")
            || token.starts_with("-T")
        {
            return Some(format!("curl {option} 可能修改远端状态。"));
        }
        if option == "--request" || token.starts_with("-X") {
            let method = if lowered.contains('=') {
                lowered
                    .split_once('=')
                    .map(|(_, tail)| tail)
                    .unwrap_or_default()
                    .to_string()
            } else if token.starts_with("-X") && token.chars().count() > 2 {
                token[2..].to_lowercase()
            } else if index + 1 < arguments.len() {
                arguments[index + 1].to_lowercase()
            } else {
                String::new()
            };
            if CURL_REMOTE_WRITE_METHODS.contains(&method.as_str()) {
                return Some(format!("curl {} 可能修改远端状态。", method.to_uppercase()));
            }
        }
        if CURL_FILE_FLAGS.contains(&option.as_str()) {
            return Some(format!("curl {option} 会写入本地文件。"));
        }
        if token.starts_with('-') && !token.starts_with("--") {
            let flags = &token[1..];
            if flags.chars().any(|ch| matches!(ch, 'o' | 'O' | 'D' | 'c')) {
                return Some(format!("curl {token} 可能写入本地文件。"));
            }
        }
    }
    None
}

/// 浏览器 CLI 子命令与 `--out`/`--file` 的判定；返回空串表示看着只读。
pub fn browser_cli_denial_reason(arguments: &[String]) -> Option<String> {
    let Some(first) = arguments.first() else {
        return Some("agent-browser-cli 缺少子命令。".to_string());
    };
    let subcommand = first.to_lowercase();
    if subcommand.starts_with('-') {
        return if subcommand == "--help" || subcommand == "--version" {
            None
        } else {
            Some("未知浏览器 CLI 选项。".to_string())
        };
    }
    if !BROWSER_COMMANDS.contains(&subcommand.as_str()) {
        return Some(format!("agent-browser-cli {first} 不在运行期允许列表中。"));
    }
    for (index, token) in arguments.iter().enumerate() {
        if token == "--out" || token.starts_with("--out=") {
            return Some("显式 --out 可能覆盖工作区文件；请使用 CLI 默认临时目录。".to_string());
        }
        if token == "--file" && index + 1 >= arguments.len() {
            return Some("--file 缺少输入路径。".to_string());
        }
    }
    None
}

use serde_json::{Map, Value};

use crate::shared::{python_str, python_truthy};

/// 命令文本的只读判定：长度、命令替换、PowerShell 脚本块，再逐段交给 `segment_check`。
///
/// 逐 token 判定要按 shell 语法切词（依赖 `shlex`），所以由宿主注入：返回首个拒绝原因，
/// `None` 表示该段看着只读。
pub fn command_text_denial_reason<F>(command: &str, shell: &str, segment_check: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if command.chars().count() > 8_000 {
        return "命令超过 8000 字符，无法可靠审查。".to_string();
    }
    if command.contains('`') || command.contains("$(") {
        return "不允许命令替换或反引号执行。".to_string();
    }
    if shell == "powershell" && (command.contains('{') || command.contains('}')) {
        return "PowerShell 脚本块无法证明只读。".to_string();
    }
    let segments = match split_shell_segments(command) {
        Ok(segments) => segments,
        Err(error) => return error,
    };
    for segment in segments {
        if let Some(reason) = segment_check(&segment) {
            return reason;
        }
    }
    String::new()
}

/// 只读命令策略主入口：返回空串表示这条调用可以通过。
///
/// `monitor` 只放行 start/list/get/poll/stop（其余动作直接拒绝）；`bash`/`powershell`
/// 以工具名当 shell；其它工具名一律拒绝。`diagnostic_command` 可选，但同样要过只读判定。
pub fn read_only_command_denial_reason<F>(
    tool_name: &str,
    arguments: &Map<String, Value>,
    segment_check: F,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let shell = if tool_name == "monitor" {
        let action = raw_text(arguments.get("action")).trim().to_lowercase();
        if matches!(action.as_str(), "list" | "get" | "poll" | "stop") {
            return String::new();
        }
        if action != "start" {
            return "monitor 只允许 start/list/get/poll/stop。".to_string();
        }
        let shell = raw_text(arguments.get("shell")).trim().to_lowercase();
        if shell.is_empty() {
            "powershell".to_string()
        } else {
            shell
        }
    } else if tool_name == "bash" || tool_name == "powershell" {
        tool_name.to_string()
    } else {
        return format!("不支持的命令工具：{tool_name}。");
    };

    let command = match arguments.get("command") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
        _ => return "缺少非空 command。".to_string(),
    };
    let reason = command_text_denial_reason(&command, &shell, &segment_check);
    if !reason.is_empty() {
        return reason;
    }

    match arguments.get("diagnostic_command") {
        None | Some(Value::Null) => String::new(),
        Some(value) => {
            let Some(text) = value.as_str() else {
                return "diagnostic_command 必须是字符串。".to_string();
            };
            if text.trim().is_empty() {
                return String::new();
            }
            let reason = command_text_denial_reason(text, &shell, &segment_check);
            if reason.is_empty() {
                String::new()
            } else {
                format!("diagnostic_command 不符合只读策略：{reason}")
            }
        }
    }
}

/// Python `str(value or "")`：falsy 一律成空串。
fn raw_text(value: Option<&Value>) -> String {
    match value {
        Some(item) if python_truthy(item) => python_str(item),
        _ => String::new(),
    }
}

/// `shlex.split` 的可用子集：`posix` 决定是否剥离引号并解释反斜杠转义。
///
/// bash 段走 posix（剥引号、`\x` 转义、双引号内只转义引号与反斜杠），powershell 段走
/// 非 posix（**保留**引号、反斜杠当普通字符）——与 Python
/// `shlex.split(segment, posix=shell != "powershell")` 对齐。`#` 不是注释符。
pub fn shlex_split(segment: &str, posix: bool) -> Result<Vec<String>, String> {
    let chars: Vec<char> = segment.chars().collect();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut pending = false;
    let mut quote: Option<char> = None;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(active) = quote {
            if ch == active {
                quote = None;
                if !posix {
                    current.push(ch);
                }
                index += 1;
                continue;
            }
            if posix && active == '"' && ch == '\\' {
                if let Some(next) = chars.get(index + 1).filter(|c| **c == '"' || **c == '\\') {
                    current.push(*next);
                    index += 2;
                    continue;
                }
            }
            current.push(ch);
            index += 1;
            continue;
        }
        if ch.is_whitespace() {
            if pending || !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
                pending = false;
            }
            index += 1;
            continue;
        }
        if posix && ch == '\\' {
            let Some(next) = chars.get(index + 1) else {
                return Err("No escaped character".to_string());
            };
            current.push(*next);
            pending = true;
            index += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            pending = true;
            if !posix {
                current.push(ch);
            }
            index += 1;
            continue;
        }
        current.push(ch);
        pending = true;
        index += 1;
    }
    if quote.is_some() {
        return Err("No closing quotation".to_string());
    }
    if pending || !current.is_empty() {
        tokens.push(current);
    }
    Ok(tokens)
}

/// 单个命令片段的只读判定；返回首个拒绝原因，`None` 表示看着只读。
///
/// 按 shell 选白名单（powershell 与 bash 各一张），再对 git/curl/sed/find/浏览器 CLI/
/// PowerShell Web 请求做专项检查。
pub fn segment_denial_reason(segment: &str, shell: &str) -> Option<String> {
    let tokens = match shlex_split(segment, shell != "powershell") {
        Ok(tokens) => tokens,
        Err(_) => return Some("命令参数无法可靠解析。".to_string()),
    };
    if tokens.is_empty() {
        return Some("命令片段为空。".to_string());
    }

    let executable = normalized_executable(&tokens[0]);
    let allowed: &[&str] = if shell == "powershell" {
        &POWERSHELL_COMMANDS
    } else {
        &BASH_COMMANDS
    };
    if !allowed.contains(&executable.as_str()) {
        return Some(format!("命令 {} 不在只读允许列表中。", tokens[0]));
    }

    let lowered: Vec<String> = tokens[1..]
        .iter()
        .map(|token| token.to_lowercase())
        .collect();
    if executable == "rg"
        && lowered
            .iter()
            .any(|arg| arg == "--pre" || arg.starts_with("--pre="))
    {
        return Some("只读检索不允许执行外部预处理命令。".to_string());
    }
    if executable == "git" && crate::approval::command_has_git_mutation_intent(segment) {
        return Some("Git 子命令会修改工作树、索引、引用、配置或远端。".to_string());
    }
    if executable == "curl" || executable == "curl.exe" {
        if let Some(reason) = curl_denial_reason(&tokens[1..]) {
            return Some(reason);
        }
    }
    if executable == "sed"
        && lowered
            .iter()
            .any(|token| token == "--in-place" || token.starts_with("-i"))
    {
        return Some("sed --in-place/-i 会修改文件。".to_string());
    }
    if executable == "find"
        && lowered
            .iter()
            .any(|token| FIND_WRITE_ACTIONS.contains(&token.as_str()))
    {
        return Some("find 的写入、删除或 exec 动作不允许。".to_string());
    }
    if executable == "agent-browser-cli" {
        return browser_cli_denial_reason(&tokens[1..]);
    }
    if executable == "invoke-webrequest" || executable == "invoke-restmethod" {
        if lowered
            .iter()
            .any(|token| token == "-outfile" || token == "-out-file")
        {
            return Some("PowerShell Web 请求的 -OutFile 会写入本地文件。".to_string());
        }
        for (index, token) in lowered.iter().enumerate() {
            if token != "-method" {
                continue;
            }
            if let Some(method) = lowered.get(index + 1) {
                if CURL_REMOTE_WRITE_METHODS.contains(&method.as_str()) {
                    return Some("PowerShell Web 请求方法可能修改远端状态。".to_string());
                }
            }
        }
    }
    None
}
