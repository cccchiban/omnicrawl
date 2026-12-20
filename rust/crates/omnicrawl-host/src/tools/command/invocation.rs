use super::*;
/// 把工具要求的 Shell 转成可执行调用（与 Python `command_invocation` 同形）。
pub fn invocation(command: &str, shell: Shell) -> Result<Invocation, ToolError> {
    invocation_with(command, shell, &|name| std::env::var(name).ok())
}

pub fn invocation_with(
    command: &str,
    shell: Shell,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Invocation, ToolError> {
    invocation_for(command, shell, env, false)
}

/// 与 [`invocation_with`] 相同，但可以按「是否在沙盒内」选择解释器。
pub fn invocation_for(
    command: &str,
    shell: Shell,
    env: &dyn Fn(&str) -> Option<String>,
    isolated: bool,
) -> Result<Invocation, ToolError> {
    match shell {
        Shell::Bash => {
            // 真隔离下 Git Bash 起不来（MSYS 启动要打开 `/dev/null`），改由自带的
            // `omnicrawl-brush` 解释同一份脚本。参数形状与 Git Bash 逐字相同，因此
            // 调用方无需区分——差别只在「用哪个可执行文件」。
            let executable = if isolated {
                find_sandboxed_bash(env)
            } else {
                find_bash_executable(env)
            }
            .ok_or_else(|| {
                ToolError::new(if isolated {
                    "沙盒内未找到 bash 执行体（omnicrawl-brush）。请确认它与主程序安装在同一目录。"
                } else {
                    "未找到可用的 Git Bash。请安装 Git for Windows，或设置 PATH 后重试。"
                })
            })?;
            Ok(Invocation {
                args: vec![
                    executable.to_string_lossy().to_string(),
                    "-o".to_string(),
                    "pipefail".to_string(),
                    "-lc".to_string(),
                    command.to_string(),
                ],
                label: Shell::Bash.label().to_string(),
            })
        }

        Shell::PowerShell => {
            let executable = if isolated {
                find_sandboxed_powershell(env)
            } else {
                find_powershell_executable(env)
            }
            .ok_or_else(|| ToolError::new("未找到 PowerShell 可执行文件。"))?;
            Ok(powershell_invocation(&executable, command, isolated))
        }
    }
}

/// 沙盒内的调用：解释器由容器实测选出（`pwsh` 7.* 优先，不通则回退 5.1）。
///
/// 与 [`invocation_for`] 的差别只在「谁选了可执行文件」：这里的选择需要容器身份才能验证，
/// 因此由 `Isolation` 在首次使用时探测并缓存。
#[cfg(windows)]
pub fn invocation_for_isolation(
    command: &str,
    shell: Shell,
    env: &dyn Fn(&str) -> Option<String>,
    isolation: &crate::sandbox::Isolation,
) -> Result<Invocation, ToolError> {
    match shell {
        Shell::Bash => {
            // 不加载登录脚本，防止它以 POSIX 分隔符改写 Windows PATH。
            let executable = find_sandboxed_bash(env).ok_or_else(|| {
                ToolError::new(
                    "沙盒内未找到 bash 执行体（omnicrawl-brush）。请确认它与主程序安装在同一目录。",
                )
            })?;
            Ok(Invocation {
                args: vec![
                    executable.to_string_lossy().to_string(),
                    "--noprofile".to_string(),
                    "-o".to_string(),
                    "pipefail".to_string(),
                    "-lc".to_string(),
                    command.to_string(),
                ],
                label: Shell::Bash.label().to_string(),
            })
        }
        Shell::PowerShell => {
            let executable = isolation
                .powershell()
                .ok_or_else(|| ToolError::new("沙盒内未找到可用的 PowerShell。"))?;
            Ok(powershell_invocation(&executable, command, true))
        }
    }
}

/// 组装一次 PowerShell 调用：UTF-8 前缀、沙盒内的代理改写、退出码透传。
fn powershell_invocation(executable: &Path, command: &str, isolated: bool) -> Invocation {
    let utf8_prefix = "$__OmniCrawlUtf8 = [System.Text.UTF8Encoding]::new($false); \
                       [Console]::InputEncoding = $__OmniCrawlUtf8; \
                       [Console]::OutputEncoding = $__OmniCrawlUtf8; \
                       $OutputEncoding = $__OmniCrawlUtf8; ";
    // 沙盒内把 .NET 的默认代理指向 `HTTP_PROXY`。
    //
    // 这是一个真实的绕过口，本设置只能**收窄**不能关闭：.NET 的
    // `HttpWebRequest`/`WebClient` 默认读**用户级 WinINET 设置**
    // （`HKCU\...\Internet Settings\ProxyServer`），那可能是用户自己的代理
    // （本机实测是 `127.0.0.1:10808`）。而我们为了代理可达给容器加了回环豁免，
    // 该豁免按容器粒度、无法限定端口，于是用户代理也随之可达。
    //
    // `DefaultWebProxy` 覆盖走到它的客户端（`HttpClient`/`WebClient`）；但 Windows PowerShell
    // 5.1 的 `Invoke-WebRequest` 取的是 `GetSystemWebProxy()`（读 WinINET），实测仍指向
    // 用户代理——`allowlist` 下 `example.com` 就是这样漏出去的（连续 3 轮复现）。
    // 容器内写不了注册表，宿主侧改 `HKCU` 会动用户自己的浏览器设置，因此这一层
    // 只能做到「应用层代理级」，详见设计文档 §20。
    //
    // 只在沙盒内设置：宿主侧的代理偏好是用户自己的事。
    let proxy_prefix = if isolated {
        "$__OmniCrawlProxy = $env:HTTP_PROXY; \
         if ($__OmniCrawlProxy) { \
             $__OmniCrawlWebProxy = New-Object System.Net.WebProxy($__OmniCrawlProxy); \
             [System.Net.WebRequest]::DefaultWebProxy = $__OmniCrawlWebProxy; \
             [System.Net.ServicePointManager]::SecurityProtocol = \
                 [System.Net.SecurityProtocolType]::Tls12 -bor \
                 [System.Net.SecurityProtocolType]::Tls11 -bor \
                 [System.Net.SecurityProtocolType]::Tls; \
         } else { [System.Net.WebRequest]::DefaultWebProxy = $null }; "
    } else {
        ""
    };
    // 末尾同时看 `$?`：原生命令失败时 `$LASTEXITCODE` 会反映它，但随后成功执行的 cmdlet
    // 会把 `$LASTEXITCODE` 留在旧值而 `$?` 为 true；反之 `$?` 为 false 时 `$LASTEXITCODE`
    // 可能为空或残留上次的值。只用非零 `$LASTEXITCODE` 一锤定音，其余情况 `$?` 为 false
    // 一律当失败（退出码 1），避免 cmdlet 失败被悄悄当成成功。
    let script = format!(
        "$ErrorActionPreference = 'Stop'; {utf8_prefix}{proxy_prefix}$global:__OmniCrawlOk = $true; & {{\n{command}\n\
         $global:__OmniCrawlOk = $?\n}}\n\
         $__OmniCrawlExitCode = $LASTEXITCODE; \
         if ($null -ne $__OmniCrawlExitCode -and $__OmniCrawlExitCode -ne 0) {{ exit $__OmniCrawlExitCode }}; \
         if (-not $global:__OmniCrawlOk) {{ exit 1 }}"
    );
    let mut args = vec![
        executable.to_string_lossy().to_string(),
        "-NoLogo".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
    ];
    if isolated {
        // 只有沙盒内需要显式 Bypass：AppContainer 读不到执行策略注册表
        // （`Get-ExecutionPolicy` 报「不允许所请求的注册表访问权」），策略判定
        // 因此落到 Restricted，把 `npm.cmd` 这类包装脚本挡在 `AuthorizationManager`
        // 之前，报「AuthorizationManager 检查失败」。宿主侧不改执行策略——那是用户
        // 自己的安全设置，不该被工具悄悄放宽。
        args.push("-ExecutionPolicy".to_string());
        args.push("Bypass".to_string());
    }
    args.push("-Command".to_string());
    args.push(script);
    Invocation {
        args,
        label: Shell::PowerShell.label().to_string(),
    }
}

/// Bash：优先 Git 自带的 bash（Windows 上的 `bash.exe` 可能只是 WSL 启动器）。
pub fn find_bash_executable(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(git) = which("git", env) {
        if let Some(git_root) = git.parent().and_then(Path::parent) {
            candidates.push(git_root.join("bin").join("bash.exe"));
            candidates.push(git_root.join("usr").join("bin").join("bash.exe"));
        }
    }
    if cfg!(windows) {
        for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(root) = env(key).filter(|value| !value.trim().is_empty()) {
                let root = PathBuf::from(root);
                candidates.push(root.join("Git").join("bin").join("bash.exe"));
                candidates.push(root.join("Git").join("usr").join("bin").join("bash.exe"));
            }
        }
    } else if let Some(bash) = which("bash", env) {
        candidates.push(bash);
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

/// PowerShell 7（pwsh）优先，其次 Windows PowerShell。
pub fn find_powershell_executable(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    ["pwsh", "powershell"]
        .into_iter()
        .find_map(|name| which(name, env))
}

/// 单文件分发时内嵌在宿主可执行文件里的 `omnicrawl-brush` 字节。
///
/// 目前只有桌面端登记（见 [`install_embedded_sandbox_bash`]）；TUI、npm 包与测试不登记，
/// 查找行为与原来完全一致。
static EMBEDDED_SANDBOX_BASH: OnceLock<&'static [u8]> = OnceLock::new();

/// 登记编译期内嵌的 `omnicrawl-brush` 执行体字节。
///
/// 桌面端是单文件分发：安装目录里只有 `omnicrawl-desktop.exe`、`fonts\` 与 `LICENSE.txt`，
/// 没有 `omnicrawl-brush.exe` 可就近查找。调用后再走 `find_sandboxed_bash`：磁盘上的
/// PATH、同目录、上一级仍优先（npm 包与构建产物保持可替换），只有在全部找不到时才把内嵌
/// 副本释放到本地缓存目录并使用。只登记一次，重复调用忽略。
pub fn install_embedded_sandbox_bash(bytes: &'static [u8]) {
    let _ = EMBEDDED_SANDBOX_BASH.set(bytes);
}

/// 沙盒内的 bash 执行体：自带的 `omnicrawl-brush`。
///
/// 顺序刻意是「PATH 优先，其次可执行文件同目录与它的上一级」：容器里的 PATH 只含
/// 已授权目录，因此 PATH 命中的一定读得到；而 `current_exe` 所在目录未必在容器内可读
/// （cargo 的 `target/` 落在授权范围外时就是这样），直接优先它会把一个读不到的路径
/// 交给容器，报出来的却是「拒绝访问」。同目录仍作为兜底，照顾安装目录未进 PATH 的分发形态。
///
/// 磁盘上都找不到时才退回宿主内嵌的副本（仅桌面端单文件分发会登记）：释放到
/// `%LOCALAPPDATA%\OmniCrawl\runtime\` 后返回该路径；随后 `prepare_sandbox_bash` 会给
/// 这个释放出来的文件授 `READ_EXECUTE` 与祖先遍历权。
///
/// 不按名字 `bash` 去 PATH 上撞：那是 Git Bash（容器里起不来）或 WSL 启动器。
pub fn find_sandboxed_bash(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let current = std::env::current_exe().ok();
    resolve_sandboxed_bash(env, current.as_deref(), embedded_sandbox_bash)
}

/// 宿主 shell 的 `PATH`：把已校验的内置 `rg` 目录前置；没有内置副本时不改动宿主 `PATH`。
#[cfg(windows)]
pub(super) fn host_shell_path(existing: Option<&str>, bundled_rg: Option<&Path>) -> Option<String> {
    bundled_rg.map(|dir| super::super::bundled_rg::prepend_path_entry(existing, dir))
}

/// 被内置 ripgrep 覆盖的宿主 `PATH` 变量名（供环境构造与测试核对）。
#[cfg(windows)]
pub(super) const BUNDLED_RG_PATH_KEY: &str = "PATH";

/// 查找顺序的纯函数版本：磁盘候选（PATH → 同目录 → 上一级）优先，全部缺失才调用
/// `embedded` 取内嵌副本的释放路径。拆出来便于单测覆盖「磁盘优先、缺失退回内嵌」。
pub(super) fn resolve_sandboxed_bash(
    env: &dyn Fn(&str) -> Option<String>,
    current_exe: Option<&Path>,
    embedded: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    disk_sandboxed_bash(env, current_exe).or_else(embedded)
}

/// 磁盘上的 `omnicrawl-brush` 候选：PATH → 可执行文件同目录 → 它的上一级。
fn disk_sandboxed_bash(
    env: &dyn Fn(&str) -> Option<String>,
    current_exe: Option<&Path>,
) -> Option<PathBuf> {
    let file_name = sandboxed_bash_file_name();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(found) = which("omnicrawl-brush", env) {
        candidates.push(found);
    }
    if let Some(current) = current_exe {
        if let Some(directory) = current.parent() {
            candidates.push(directory.join(file_name));
            // cargo 测试/调试布局：可执行文件在 `<profile>/deps/`，产物在 `<profile>/`。
            if let Some(parent) = directory.parent() {
                candidates.push(parent.join(file_name));
            }
        }
    }
    candidates.into_iter().find(|candidate| candidate.is_file())
}

pub(super) fn sandboxed_bash_file_name() -> &'static str {
    if cfg!(windows) {
        "omnicrawl-brush.exe"
    } else {
        "omnicrawl-brush"
    }
}

/// 内嵌副本的释放路径；没有登记过内嵌字节时返回 `None`。
fn embedded_sandbox_bash() -> Option<PathBuf> {
    let bytes = *EMBEDDED_SANDBOX_BASH.get()?;
    if bytes.is_empty() {
        return None;
    }
    let cache = embedded_bash_cache_dir();
    extract_embedded_bash(bytes, &cache)
}

/// 内嵌 `omnicrawl-brush` 的释放目录：与桌面端用户数据同根（`%LOCALAPPDATA%\OmniCrawl\runtime`），
/// 没有 `LOCALAPPDATA` 时退回系统临时目录。
fn embedded_bash_cache_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        Some(root) => PathBuf::from(root).join("OmniCrawl").join("runtime"),
        None => std::env::temp_dir().join("omnicrawl-runtime"),
    }
}

/// 把内嵌字节释放到 `cache_dir` 并返回可执行文件路径。
///
/// 文件名带内容摘要：同一份字节永远落在同一个文件上，可重复使用，也不会覆盖正在被容器进程
/// 执行的旧版本（Windows 上覆盖运行中的 exe 会失败）。已存在且大小一致时直接复用；写入先落
/// 临时文件再原子改名，多个进程同时释放同一份内容也不会读到半截文件。
pub(super) fn extract_embedded_bash(bytes: &[u8], cache_dir: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut tag = String::with_capacity(16);
    for byte in &digest[..8] {
        tag.push_str(&format!("{byte:02x}"));
    }
    let file_name = format!(
        "omnicrawl-brush-{tag}{}",
        if cfg!(windows) { ".exe" } else { "" }
    );
    let destination = cache_dir.join(&file_name);
    let matches = |path: &Path| {
        std::fs::metadata(path)
            .map(|meta| meta.len() as usize == bytes.len())
            .unwrap_or(false)
    };
    if matches(&destination) {
        return Some(destination);
    }
    if let Err(error) = std::fs::create_dir_all(cache_dir) {
        eprintln!(
            "[sandbox] 无法创建内嵌 bash 执行体目录 {}：{error}",
            cache_dir.display()
        );
        return None;
    }
    let temp = cache_dir.join(format!("{file_name}.{}.tmp", std::process::id()));
    if let Err(error) = std::fs::write(&temp, bytes) {
        let _ = std::fs::remove_file(&temp);
        eprintln!(
            "[sandbox] 无法释放内嵌 bash 执行体到 {}：{error}",
            temp.display()
        );
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755));
    }
    if let Err(error) = std::fs::rename(&temp, &destination) {
        // 并发释放同一内容时目标可能已被另一个进程先落盘；目标已完整就直接复用。
        // 目标损坏（大小不符）且删不掉时同样按失败处理，不拿半截文件去 spawn。
        if !matches(&destination) {
            let _ = std::fs::remove_file(&destination);
            if let Err(retry) = std::fs::rename(&temp, &destination) {
                let _ = std::fs::remove_file(&temp);
                eprintln!(
                    "[sandbox] 无法落盘内嵌 bash 执行体 {}：{error}；重试：{retry}",
                    destination.display()
                );
                return None;
            }
        } else {
            let _ = std::fs::remove_file(&temp);
        }
    }
    Some(destination)
}

/// 沙盒内的 PowerShell（无法在容器内实测时的回退口径）：安装目录里最新的 `pwsh`，
/// 没有则用 `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`。
///
/// 真正进沙盒执行时以 `Isolation::powershell` 的容器实测结果为准：
/// PowerShell 7 在 AppContainer 里能否加载 cmdlet 取决于 `PSModulePath` 是否含它自己的
/// 模块目录，只有跑一次才知道，因此探测放在隔离层。
pub fn find_sandboxed_powershell(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    crate::sandbox::runtime::powershell_candidates(env)
        .into_iter()
        .next()
}

/// `shutil.which` 的最小实现：按 PATH 找候选，Windows 上补常见可执行后缀。
fn which(program: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = env("PATH")?;
    let suffixes: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        for suffix in suffixes {
            let candidate = directory.join(format!("{program}{suffix}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
