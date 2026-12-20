use super::path_rules::split_target;
use super::*;
/// 从命令文本里识别需要宿主工具链/缓存或系统管理权限的常见命令。
///
/// 只覆盖能够明确判断的情况；未知命令返回空（保持隔离）。解析是启发式的：按 shell
/// 分隔符切成多条命令、处理引号与常见 shell 包装器（`bash -c` / `powershell -Command` /
/// `cmd /c` / `env`），但不会把普通命令的字符串参数误当成新的可执行命令。
pub(super) fn external_toolchain_reasons(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    classify_external_command(command, 0, &mut out);
    out
}

fn classify_external_command(command: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 4 {
        return;
    }
    for segment in split_shell_segments(command) {
        let tokens = command_tokens(&segment);
        classify_command_tokens(&tokens, depth, out);
    }
}

pub(super) fn split_shell_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            current.push(c);
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                current.push(c);
            }
            ';' | '|' | '&' | '\n' | '\r' | '(' | ')' | '{' | '}' => {
                if !current.trim().is_empty() {
                    segments.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(c),
        }
        i += 1;
    }
    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}

pub(super) fn command_tokens(segment: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in segment.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            c if c.is_whitespace() || c == '>' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                if c == '>' {
                    tokens.push(c.to_string());
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_assignment_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("$env:") || lower.starts_with('$') {
        return token.contains('=');
    }
    if let Some((name, _)) = token.split_once('=') {
        let mut chars = name.chars();
        return matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
            && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    }
    false
}

pub(super) fn command_stem(token: &str) -> String {
    let trimmed = token.trim_matches(|c| matches!(c, '"' | '\''));
    let file = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stripped) = file.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    file
}

fn is_shell_wrapper(stem: &str) -> bool {
    matches!(
        stem,
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "fish" | "powershell" | "pwsh" | "cmd"
    )
}

fn extract_wrapped_command(stem: &str, args: &[String]) -> Option<String> {
    if stem == "cmd" {
        let mut i = 0;
        while i < args.len() {
            let lower = args[i].to_ascii_lowercase();
            if lower == "/c" || lower == "/k" {
                let inner = args[i + 1..].join(" ");
                return if inner.trim().is_empty() {
                    None
                } else {
                    Some(inner)
                };
            }
            i += 1;
        }
        return None;
    }
    if stem == "powershell" || stem == "pwsh" {
        let mut i = 0;
        while i < args.len() {
            let lower = args[i].to_ascii_lowercase();
            if lower == "-command" || lower == "-c" || lower == "/command" || lower == "/c" {
                let inner = args[i + 1..].join(" ");
                return if inner.trim().is_empty() {
                    None
                } else {
                    Some(inner)
                };
            }
            // 编码命令无法静态判断，不触发宿主执行。
            if lower == "-encodedcommand" || lower == "-e" || lower == "-ec" {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let mut i = 0;
    while i < args.len() {
        let lower = args[i].to_ascii_lowercase();
        let is_command_flag = lower == "-c"
            || lower == "--command"
            || (lower.starts_with('-')
                && !lower.starts_with("--")
                && lower.len() > 1
                && lower[1..].contains('c'));
        if is_command_flag {
            let inner = args[i + 1..].join(" ");
            return if inner.trim().is_empty() {
                None
            } else {
                Some(inner)
            };
        }
        i += 1;
    }
    None
}

fn is_version_or_help_query(stem: &str, args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    let has_nonflag = args
        .iter()
        .any(|arg| !arg.starts_with('-') && !arg.starts_with('/'));
    if has_nonflag {
        return false;
    }
    args.iter().any(|arg| {
        let lower = arg.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "--version"
                | "-version"
                | "-v"
                | "-V"
                | "--help"
                | "-help"
                | "-h"
                | "-?"
                | "/?"
                | "--info"
                | "--list-sdks"
                | "--list-runtimes"
        ) || (stem == "go" && lower == "version")
    })
}

fn first_subcommand(args: &[String], value_flags: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.starts_with('+') {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            let takes_value = !arg.contains('=')
                && value_flags
                    .iter()
                    .any(|flag| arg.eq_ignore_ascii_case(flag));
            i += if takes_value { 2 } else { 1 };
            continue;
        }
        if arg.starts_with('/') {
            i += 1;
            continue;
        }
        return Some(arg.to_ascii_lowercase());
    }
    None
}

fn classify_command_tokens(tokens: &[String], depth: usize, out: &mut Vec<String>) {
    let mut index = 0;
    loop {
        if index >= tokens.len() {
            return;
        }
        let token = &tokens[index];
        let lower = token.to_ascii_lowercase();
        if token.is_empty()
            || token == "&"
            || token == "!"
            || token == "@"
            || is_assignment_token(token)
            || matches!(
                lower.as_str(),
                "if" | "then"
                    | "else"
                    | "elif"
                    | "do"
                    | "while"
                    | "until"
                    | "for"
                    | "foreach"
                    | "try"
                    | "catch"
                    | "finally"
                    | "time"
                    | "nohup"
                    | "command"
                    | "builtin"
                    | "exec"
                    | "export"
                    | "local"
                    | "declare"
                    | "typeset"
            )
        {
            index += 1;
            continue;
        }
        if lower == "env" {
            index += 1;
            while index < tokens.len()
                && (tokens[index].starts_with('-') || is_assignment_token(&tokens[index]))
            {
                index += 1;
            }
            continue;
        }
        break;
    }
    let raw = &tokens[index];
    let stem = command_stem(raw);
    if stem.is_empty() {
        return;
    }
    let args = &tokens[index + 1..];

    if args
        .iter()
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "--version" | "-h"))
    {
        return;
    }
    if is_shell_wrapper(&stem) {
        if let Some(inner) = extract_wrapped_command(&stem, args) {
            classify_external_command(&inner, depth + 1, out);
        }
        return;
    }

    let mut push_reason = |reason: String| {
        if !out.contains(&reason) {
            out.push(reason);
        }
    };

    if matches!(
        stem.as_str(),
        "sudo"
            | "su"
            | "doas"
            | "runas"
            | "systemctl"
            | "service"
            | "launchctl"
            | "sc"
            | "net"
            | "schtasks"
            | "reg"
            | "diskpart"
            | "wmic"
            | "icacls"
            | "takeown"
            | "mount"
            | "umount"
            | "shutdown"
            | "reboot"
            | "poweroff"
            | "setx"
    ) {
        if !is_version_or_help_query(&stem, args) {
            push_reason(format!("命令 {stem} 属于系统管理操作，需要以宿主身份执行"));
        }
        return;
    }

    if matches!(
        stem.as_str(),
        "apt"
            | "apt-get"
            | "yum"
            | "dnf"
            | "pacman"
            | "apk"
            | "brew"
            | "choco"
            | "winget"
            | "scoop"
            | "port"
    ) {
        if !is_version_or_help_query(&stem, args) {
            push_reason(format!("命令 {stem} 需要宿主软件包环境与系统目录"));
        }
        return;
    }

    let build_reason = |display: &str| format!("命令 {display} 需要访问沙盒外的工具链或缓存目录");

    match stem.as_str() {
        "cargo" => {
            if let Some(sub) = first_subcommand(
                args,
                &[
                    "--config",
                    "-z",
                    "--color",
                    "--manifest-path",
                    "--target-dir",
                    "-c",
                ],
            ) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "check"
                        | "test"
                        | "run"
                        | "bench"
                        | "doc"
                        | "clippy"
                        | "install"
                        | "update"
                        | "fetch"
                        | "publish"
                        | "package"
                        | "clean"
                        | "vendor"
                        | "fix"
                        | "fmt"
                        | "rustc"
                        | "rustdoc"
                ) {
                    push_reason(build_reason(&format!("cargo {sub}")));
                }
            }
        }
        "rustc" => {
            if !is_version_or_help_query(&stem, args)
                && !args.is_empty()
                && !args.iter().any(|arg| {
                    let lower = arg.to_ascii_lowercase();
                    lower == "--print" || lower == "--explain"
                })
            {
                push_reason(build_reason("rustc"));
            }
        }
        "rustup" => {
            if let Some(sub) = first_subcommand(args, &["--toolchain"]) {
                if matches!(
                    sub.as_str(),
                    "run"
                        | "install"
                        | "update"
                        | "toolchain"
                        | "target"
                        | "component"
                        | "default"
                        | "override"
                        | "self"
                        | "which"
                ) {
                    push_reason(build_reason(&format!("rustup {sub}")));
                }
            }
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            if let Some(sub) = first_subcommand(
                args,
                &["--prefix", "--cache", "--registry", "--cwd", "--filter"],
            ) {
                if matches!(
                    sub.as_str(),
                    "install"
                        | "i"
                        | "ci"
                        | "add"
                        | "remove"
                        | "rm"
                        | "uninstall"
                        | "rebuild"
                        | "run"
                        | "run-script"
                        | "test"
                        | "t"
                        | "start"
                        | "stop"
                        | "restart"
                        | "build"
                        | "pack"
                        | "publish"
                        | "update"
                        | "upgrade"
                        | "up"
                        | "dedupe"
                        | "prune"
                        | "exec"
                        | "dlx"
                        | "link"
                        | "create"
                        | "init"
                        | "x"
                ) {
                    push_reason(build_reason(&format!("{stem} {sub}")));
                }
            }
        }
        "npx" | "bunx" => {
            if !is_version_or_help_query(&stem, args) && !args.is_empty() {
                push_reason(build_reason(&stem));
            }
        }
        "pip" | "pip3" => {
            if let Some(sub) =
                first_subcommand(args, &["--cache-dir", "--target", "-r", "--python"])
            {
                if matches!(sub.as_str(), "install" | "uninstall" | "download" | "wheel") {
                    push_reason(build_reason(&format!("pip {sub}")));
                }
            }
        }
        "python" | "python3" | "py" => {
            if let Some(module_at) = args.iter().position(|arg| arg == "-m") {
                if let Some(module) = args.get(module_at + 1) {
                    let module = module.to_ascii_lowercase();
                    let rest = &args[module_at + 2..];
                    match module.as_str() {
                        "pip" => {
                            if let Some(sub) = first_subcommand(rest, &["--cache-dir", "--target"])
                            {
                                if matches!(
                                    sub.as_str(),
                                    "install" | "uninstall" | "download" | "wheel"
                                ) {
                                    push_reason(build_reason(&format!("python -m pip {sub}")));
                                }
                            }
                        }
                        "build" | "tox" | "nox" | "hatch" => {
                            push_reason(build_reason(&format!("python -m {module}")));
                        }
                        _ => {}
                    }
                }
            } else if args
                .first()
                .is_some_and(|arg| arg.eq_ignore_ascii_case("setup.py"))
            {
                push_reason(build_reason("python setup.py"));
            }
        }
        "uv" | "poetry" | "pipenv" | "hatch" | "tox" | "nox" | "maturin" => {
            if !is_version_or_help_query(&stem, args) {
                if let Some(sub) = first_subcommand(args, &["--directory", "-C", "--project"]) {
                    if matches!(
                        sub.as_str(),
                        "install"
                            | "sync"
                            | "add"
                            | "remove"
                            | "update"
                            | "lock"
                            | "export"
                            | "build"
                            | "run"
                            | "test"
                            | "venv"
                            | "shell"
                            | "env"
                            | "uninstall"
                            | "develop"
                    ) {
                        push_reason(build_reason(&format!("{stem} {sub}")));
                    }
                } else if matches!(stem.as_str(), "hatch" | "tox" | "nox" | "maturin") {
                    push_reason(build_reason(&stem));
                }
            }
        }
        "gradle" | "gradlew" | "mvn" | "mvnw" | "sbt" | "mill" | "lein" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        "dotnet" => {
            if let Some(sub) = first_subcommand(args, &["--project", "--solution", "-p"]) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "test"
                        | "run"
                        | "restore"
                        | "publish"
                        | "pack"
                        | "clean"
                        | "msbuild"
                        | "vstest"
                        | "workload"
                        | "tool"
                        | "new"
                        | "add"
                ) {
                    push_reason(build_reason(&format!("dotnet {sub}")));
                }
            }
        }
        "go" => {
            if let Some(sub) = first_subcommand(args, &["-C", "-o", "-ldflags"]) {
                if matches!(
                    sub.as_str(),
                    "build"
                        | "test"
                        | "run"
                        | "install"
                        | "mod"
                        | "get"
                        | "generate"
                        | "bench"
                        | "vet"
                        | "fmt"
                ) {
                    push_reason(build_reason(&format!("go {sub}")));
                }
            }
        }
        "make" | "gmake" | "nmake" | "mingw32-make" | "cmake" | "ninja" | "meson" | "bazel"
        | "bazelisk" | "buck" | "buck2" | "pants" | "msbuild" | "xcodebuild" | "scons" | "ant"
        | "gradletool" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        "zig" => {
            if let Some(sub) = first_subcommand(args, &["--prefix", "-p", "--cache-dir"]) {
                if matches!(
                    sub.as_str(),
                    "build" | "test" | "cc" | "c++" | "run" | "fetch" | "init"
                ) {
                    push_reason(build_reason(&format!("zig {sub}")));
                }
            }
        }
        "swift" => {
            if let Some(sub) = first_subcommand(args, &["--package-path", "-C"]) {
                if matches!(sub.as_str(), "build" | "test" | "run" | "package") {
                    push_reason(build_reason(&format!("swift {sub}")));
                }
            }
        }
        "javac" | "kotlinc" | "scalac" | "clang" | "clang++" | "gcc" | "g++" | "cc" | "c++"
        | "cl" | "ld" | "gfortran" | "ghc" | "ocamlc" | "ocamlopt" | "dune" | "mix" | "crystal"
        | "dub" => {
            if !is_version_or_help_query(&stem, args) && !args.is_empty() {
                push_reason(build_reason(&stem));
            }
        }
        "tsc" | "vite" | "webpack" | "rollup" | "esbuild" | "parcel" | "next" | "nuxt"
        | "turbo" | "nx" => {
            if !is_version_or_help_query(&stem, args) {
                push_reason(build_reason(&stem));
            }
        }
        _ => {}
    }
}

/// 从命令文本里粗取"看起来像路径"的片段。
///
/// 这是**启发式**，不解析 shell 语法：dry-run 的目的是让用户提前看到"大概会拦什么"，
/// 漏报一些、多报一些都能接受（不漏报关键路径即可）。P1 之后真正的边界由 ACL 保证，
/// 不依赖这里的准确性。
pub(super) fn command_paths(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let separator = |value: char| {
        value.is_whitespace()
            || matches!(
                value,
                '"' | '\'' | '|' | '&' | ';' | '(' | ')' | '<' | '>' | ','
            )
    };
    let mut rest = command.trim_start_matches(separator);
    while !rest.is_empty() {
        let (token, tail) = rest.split_at(rest.find(separator).unwrap_or(rest.len()));
        rest = tail.trim_start_matches(separator);
        let env_name = |text: &str| {
            text.get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("$env:"))
                && is_env_name(&text[5..])
        };
        // 赋值左侧不读取宿主旧值，右侧的变量引用仍需解析。
        if env_name(token) && tail.trim_start().starts_with('=') {
            continue;
        }
        if let Some((name, value)) = token.split_once('=') {
            if env_name(name) || is_env_name(name) {
                collect_env_paths(value, &mut out);
                if looks_like_path(value) {
                    out.push(value.to_string());
                }
                continue;
            }
        }
        collect_env_paths(token, &mut out);
        if token.len() < 3 {
            continue;
        }
        if !looks_like_path(token) {
            continue;
        }
        out.push(token.to_string());
    }
    out
}

/// 从 token 中抽取 `$env:NAME` 与 `%NAME%` 引用；宿主环境变量值是绝对路径时一并列出。
pub(super) fn collect_env_paths(token: &str, out: &mut Vec<String>) {
    let lower = token.to_ascii_lowercase();
    let mut search = 0;
    while let Some(offset) = lower[search..].find("$env:") {
        let start = search + offset + 5;
        let name: String = token[start..]
            .chars()
            .take_while(|value| value.is_ascii_alphanumeric() || *value == '_')
            .collect();
        if is_env_name(&name) {
            push_env_path(&name, out);
        }
        search = start;
        if search >= token.len() {
            break;
        }
    }
    let mut rest = token;
    while let Some(open) = rest.find('%') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('%') else {
            break;
        };
        let name = &after[..close];
        if is_env_name(name) {
            push_env_path(name, out);
        }
        rest = &after[close + 1..];
    }
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|value| value.is_ascii_alphanumeric() || value == '_')
}

fn push_env_path(name: &str, out: &mut Vec<String>) {
    let Ok(value) = std::env::var(name) else {
        return;
    };
    let value = value.trim().trim_matches('"');
    // 形如 PATH 的多条目值不是单个路径，不做猜测。
    if value.is_empty() || value.contains(';') || value.contains('\n') {
        return;
    }
    if Path::new(value).is_absolute() {
        out.push(value.to_string());
    }
}

/// 是否像一个文件路径（绝对路径、盘符、或带分隔符的相对路径）。
pub(super) fn looks_like_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    // 盘符式：`C:\...`、`D:/...`
    if bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/') {
        let letter = bytes[0];
        if letter.is_ascii_alphabetic() {
            return true;
        }
    }
    // UNC：`\\server\share`
    if token.starts_with(r"\\") {
        return true;
    }
    // 其余只在明显带分隔符时才算路径，避免把 `--flag=value` 之类全当路径。
    token.contains('\\') || token.contains('/')
}

/// 从命令文本里粗取网络目标（`host:port` 或裸域名形式的 URL）。
pub(super) fn command_targets(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in command.split_whitespace() {
        let token =
            token.trim_matches(|value: char| matches!(value, '"' | '\'' | '(' | ')' | ',' | ';'));
        if token.is_empty() {
            continue;
        }
        if let Some(target) = target_of_url(token) {
            out.push(target);
            continue;
        }
        // 形如 `host:port`（带数字端口）也当成网络目标。
        let (host, port) = split_target(token);
        if port.is_some() && !host.is_empty() && !looks_like_path(token) {
            out.push(token.to_string());
        }
    }
    out
}

/// 从 URL 取 `host:port`；非 http(s)/ws(s) 一律 `None`。
pub(super) fn target_of_url(token: &str) -> Option<String> {
    let rest = ["https://", "http://", "wss://", "ws://"]
        .iter()
        .find_map(|prefix| token.strip_prefix(prefix))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() {
        return None;
    }
    let has_port = split_target(authority).1.is_some();
    Some(if has_port {
        authority.to_string()
    } else {
        format!("{authority}:443")
    })
}
