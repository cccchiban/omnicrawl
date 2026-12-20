//! `bash` / `powershell` 工具：显式解释器执行、超时回收与输出采样。
//!
//! 语义基准是 `omnicrawl/workspace/tools.py` 的 `run_shell_command` /
//! `command_invocation` / `_run_command_invocation`：命令必须通过明确的 Bash 或
//! PowerShell 可执行文件启动（不回退默认 Shell），Windows 上 Bash 优先 Git Bash；
//! 输出按「退出码 + 解释器 + stdout/stderr」组织，单段超长时头尾采样并把完整输出
//! 落到 `.omnicrawl/.agent_tmp/files/`。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::error::{ToolError, ToolOutcome};
use super::sample::{command_output_path, sample_command_output};
use super::timing::{
    deadline_after_seconds, explicit_timeout_seconds, DEFAULT_SHELL_TIMEOUT_SECONDS,
};
use crate::process_control::{
    configure_process_group, kill_process_tree_by_pid, terminate_process_tree, CommandOutputBuffer,
    KillOnCloseJob,
};
use crate::sandbox::escape::EscapeRequest;
use crate::sandbox::gate::{IsolationGate, Plan};
use crate::sandbox::Sandbox;
use omnicrawl_controllers::shared::TIMEOUT_ADVICE;
mod invocation;

#[cfg(windows)]
pub use invocation::invocation_for_isolation;
pub use invocation::{
    find_bash_executable, find_powershell_executable, find_sandboxed_bash,
    find_sandboxed_powershell, install_embedded_sandbox_bash, invocation, invocation_for,
    invocation_with,
};

#[cfg(windows)]
use invocation::{host_shell_path, BUNDLED_RG_PATH_KEY};

#[cfg(test)]
use invocation::{extract_embedded_bash, resolve_sandboxed_bash, sandboxed_bash_file_name};
pub const DEFAULT_COMMAND_TIMEOUT_SECONDS: i64 = DEFAULT_SHELL_TIMEOUT_SECONDS;
/// 与 Python `workspace/temp.py` 的默认 Agent 临时目录一致。
pub const AGENT_TEMP_DIRECTORY: &str = ".omnicrawl/.agent_tmp";
/// 未识别参数时的提示前缀（与 Python 同文案）。
const UNSUPPORTED_KEYS_PREFIX: &str = "显式命令工具不支持参数：";
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 读线程收尾上限：主进程退出并释放 Job 后通常立刻 EOF，拿不到 Job 时也不能永久卡住。
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const READER_JOIN_POLL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    PowerShell,
}

impl Shell {
    fn label(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
            Self::PowerShell => "PowerShell",
        }
    }

    fn tool_name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::PowerShell => "powershell",
        }
    }
}

/// 已解析的命令执行方式：可执行文件与参数，外加展示用标签。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub args: Vec<String>,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub ok: bool,
    pub output: String,
}

/// 取消令牌：置位后终止已登记的进程树，用于 `Esc` 取消回合。
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelState>,
}

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    children: Mutex<Vec<u32>>,
    /// 按调用派生的子令牌：整回合取消时递归置位并回收各自登记的子进程树。
    forks: Mutex<Vec<Weak<CancelState>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// 派生一个按调用使用的子令牌；父令牌取消会级联取消所有存活的子令牌。
    pub fn fork(&self) -> Self {
        let child = Self::new();
        {
            let mut forks = self
                .inner
                .forks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            forks.retain(|weak| weak.strong_count() > 0);
            if self.is_cancelled() {
                child.inner.cancelled.store(true, Ordering::SeqCst);
            }
            forks.push(Arc::downgrade(&child.inner));
        }
        child
    }

    /// 置位并立即回收正在运行的子进程树（包括按调用派生的子令牌）。
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        let children: Vec<u32> = self
            .inner
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        for pid in children {
            kill_process_tree_by_pid(pid);
        }
        let forks: Vec<Weak<CancelState>> = {
            let mut forks = self
                .inner
                .forks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            forks.retain(|weak| weak.strong_count() > 0);
            forks.clone()
        };
        for weak in forks {
            if let Some(state) = weak.upgrade() {
                Self { inner: state }.cancel();
            }
        }
    }

    /// 新回合开始：清掉上一回合的取消标记，让本回合的命令能真正执行。
    ///
    /// 令牌随工具表长期存活（registry 重建与工作区切换都刻意沿用同一份，见
    /// `RegistryOptions::cancel`），所以「取消一个回合」不能把令牌永久置位——否则用户
    /// 按 Esc 之后继续对话，每个 `bash` 都会在生成进程的瞬间被判定为已取消。
    ///
    /// 只清标记、**不动已登记的子进程**：正在收尾的旧回合进程由各自的调用路径注销，
    /// `cancel` 之外还有 kill-on-close Job 兜底（宿主退出时由操作系统递归回收）；在这里
    /// 清空列表反而会让那些进程从账上消失，之后再也回收不掉。
    pub fn reset(&self) {
        self.inner.cancelled.store(false, Ordering::SeqCst);
    }

    fn register(&self, pid: u32) {
        self.inner
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(pid);
    }

    fn unregister(&self, pid: u32) {
        let mut children = self
            .inner
            .children
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        children.retain(|candidate| *candidate != pid);
    }
}

/// 命令执行器：工作区根、默认超时与沙盒策略之外无状态。
pub struct CommandRunner {
    root: PathBuf,
    timeout_seconds: i64,
    gate: IsolationGate,
}

impl CommandRunner {
    pub fn new(root: impl Into<PathBuf>, timeout_seconds: i64) -> Self {
        let root = root.into();
        // 没有注入策略时按关闭处理：`CommandRunner::new` 的调用方（测试、`monitor`）
        // 不该因为沙盒而改变行为。
        let sandbox = Arc::new(Sandbox::disabled(
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        Self::with_sandbox(root, timeout_seconds, sandbox)
    }

    /// 带上沙盒策略构造。`mode = appcontainer` 时命令以 AppContainer 身份执行。
    pub fn with_sandbox(
        root: impl Into<PathBuf>,
        timeout_seconds: i64,
        sandbox: Arc<Sandbox>,
    ) -> Self {
        Self {
            root: root.into(),
            timeout_seconds: timeout_seconds.max(1),
            gate: IsolationGate::new(sandbox),
        }
    }

    /// 执行 `bash` / `powershell` 工具的一次调用。
    pub fn run_shell(
        &self,
        arguments: &Map<String, Value>,
        shell: Shell,
        cancel: &CancelToken,
    ) -> Result<CommandOutcome, ToolError> {
        let unsupported: Vec<String> = arguments
            .keys()
            .filter(|key| {
                !matches!(
                    key.as_str(),
                    "command" | "diagnostic_command" | "timeout_seconds"
                )
            })
            .cloned()
            .collect();
        if arguments.contains_key("unsandboxed") {
            return Err(ToolError::new(
                "不再支持参数 unsandboxed：模型不能自行请求跳出沙盒执行；需要访问沙盒外资源的受支持命令\
                 会在执行前由代码判定并交由用户决定是否以宿主身份执行，本次命令未执行。",
            ));
        }
        if !unsupported.is_empty() {
            let mut names = unsupported;
            names.sort();
            return Err(ToolError::new(format!(
                "{UNSUPPORTED_KEYS_PREFIX}{}。",
                names.join("、")
            )));
        }

        let command = match arguments.get("command") {
            Some(Value::String(text)) => text.trim().to_string(),
            _ => String::new(),
        };
        if command.is_empty() {
            return Err(ToolError::new("command 不能为空。"));
        }
        let diagnostic_command = match arguments.get("diagnostic_command") {
            None => String::new(),
            Some(Value::String(text)) => text.trim().to_string(),
            Some(_) => {
                return Err(ToolError::new("diagnostic_command 必须是字符串。"));
            }
        };
        // 正整数显式时限原样生效；缺失/非法时用命令默认值（内置 120 秒，可被用户配置覆盖）。
        let timeout = explicit_timeout_seconds(arguments).unwrap_or(self.timeout_seconds.max(1));

        // 主命令与 diagnostic_command 分别判定：只有确实需要访问边界外资源的那一条才申请
        // 宿主执行授权，绝不能因为同次调用里另一条命令需要授权就把整次调用都扩大到宿主。
        let isolate_enabled = self.gate.isolates();
        let primary_reason = if isolate_enabled {
            self.gate.sandbox().escape_reason_for_command(&command)
        } else {
            None
        };
        let diagnostic_reason = if isolate_enabled && !diagnostic_command.is_empty() {
            self.gate
                .sandbox()
                .escape_reason_for_command(&diagnostic_command)
        } else {
            None
        };
        let mut host_primary = false;
        let mut host_diagnostic = false;
        if primary_reason.is_some() || diagnostic_reason.is_some() {
            if cancel.is_cancelled() {
                return Ok(cancelled_outcome());
            }
            let mut reasons: Vec<String> = Vec::new();
            if let Some(reason) = &primary_reason {
                reasons.push(format!("主命令：{reason}"));
            }
            if let Some(reason) = &diagnostic_reason {
                reasons.push(format!("诊断命令：{reason}"));
            }
            // 授权键用完整命令（主命令 + 诊断命令组合）、Shell、工作区与会话，绝不用截断预览。
            let request = EscapeRequest::new(
                reasons.join("；"),
                shell.tool_name(),
                command.clone(),
                diagnostic_command.clone(),
            );
            let outcome = self
                .gate
                .sandbox()
                .escape()
                .authorize_request_cancellable(&request, || cancel.is_cancelled());
            if !outcome.is_approved() {
                return Err(ToolError::coded(
                    format!(
                        "未获授权以宿主身份执行（{}）：命令未执行。\
                         只有用户在“允许一次 / 总是允许 / 不允许”中明确选择允许后才可宿主执行；\
                         拒绝、无可用审批界面、等待超时或取消均不会执行，auto/review 审批模式也不会自动同意。\
                         若只需访问少量工作区外目录，可把具体目录加入配置 `[sandbox.fs] readable`（只读）或 \
                         `[sandbox.fs] writable`（可写）后重试。",
                        outcome.reason()
                    ),
                    "SANDBOX_ESCAPE_DENIED",
                    false,
                ));
            }
            if cancel.is_cancelled() {
                return Ok(cancelled_outcome());
            }
            host_primary = primary_reason.is_some();
            host_diagnostic = diagnostic_reason.is_some();
        }

        let primary = self.run_invocation(&command, shell, timeout, cancel, host_primary)?;
        if diagnostic_command.is_empty() {
            return Ok(primary);
        }
        if cancel.is_cancelled() {
            return Ok(cancelled_outcome());
        }
        let diagnostic =
            self.run_invocation(&diagnostic_command, shell, timeout, cancel, host_diagnostic)?;
        Ok(CommandOutcome {
            ok: primary.ok && diagnostic.ok,
            output: format!(
                "主命令结果：\n{}\n\n诊断命令结果：\n{}",
                primary.output, diagnostic.output
            ),
        })
    }

    fn run_invocation(
        &self,
        text: &str,
        shell: Shell,
        timeout_seconds: i64,
        cancel: &CancelToken,
        host_execution: bool,
    ) -> Result<CommandOutcome, ToolError> {
        if cancel.is_cancelled() {
            // 进入执行前已被中断/取消：不再 spawn 进程，避免迟发执行。
            return Ok(cancelled_outcome());
        }
        // 只有用户在授权站明确批准（或命中本会话总是允许）的那条命令才走宿主路径。
        let plan = if host_execution {
            Plan::Host
        } else {
            self.gate.plan().map_err(|error| {
                // 沙盒准备失败时**不放行到宿主身份**：能跑但没隔离，比跑不了危险得多。
                sandbox_error(
                    format!("沙盒无法启用，命令未执行（不会自动回退到宿主身份）：{error}"),
                    "SANDBOX_UNAVAILABLE",
                )
            })?
        };
        #[cfg(windows)]
        let invocation = match &plan {
            Plan::Isolated(isolation) => {
                invocation_for_isolation(text, shell, &|name| std::env::var(name).ok(), isolation)
                    .map_err(|error| {
                    sandbox_error(
                        format!("沙盒内解释器不可用，命令未执行：{}", error.message),
                        "SANDBOX_UNAVAILABLE",
                    )
                })?
            }
            Plan::Host => invocation_for(text, shell, &|name| std::env::var(name).ok(), false)?,
        };
        // `Plan::Landlock` 只在 Linux 目标存在，因此这里必须按目标精确匹配：
        // 用 `not(windows)` 会在 macOS 上引用一个不存在的变体。
        #[cfg(target_os = "linux")]
        let invocation = match &plan {
            Plan::Host => invocation_for(text, shell, &|name| std::env::var(name).ok(), false),
            // Linux 的 `bash` 在沙盒内照常可用，解释器选择与宿主路径一致。
            Plan::Landlock(_) => {
                invocation_for(text, shell, &|name| std::env::var(name).ok(), false)
            }
        }?;
        #[cfg(not(any(windows, target_os = "linux")))]
        let invocation = match &plan {
            Plan::Host => invocation_for(text, shell, &|name| std::env::var(name).ok(), false),
        }?;
        #[cfg(windows)]
        if let Plan::Isolated(isolation) = &plan {
            return self.run_isolated(
                &invocation,
                text,
                timeout_seconds,
                cancel,
                isolation.as_ref(),
            );
        }
        // Linux：真实命令经 `sandbox-exec` 包装，其余（超时、取消、输出组织）与宿主路径共享。
        #[cfg(target_os = "linux")]
        let (args, policy) = match &plan {
            Plan::Landlock(isolation) => (
                isolation.wrap(&invocation.args),
                Some(isolation.policy_text().to_string()),
            ),
            Plan::Host => (invocation.args.clone(), None),
        };
        #[cfg(not(target_os = "linux"))]
        let (args, policy) = (invocation.args.clone(), None::<String>);
        let mut command = Command::new(&args[0]);
        command
            .args(&args[1..])
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Linux 沙盒：先清空宿主环境并按白名单继承，再注入宿主回环代理。
        // 必须在下方固定 UTF-8 变量之前调用，避免 `env_clear` 把它们一并清掉。
        #[cfg(target_os = "linux")]
        if let Plan::Landlock(isolation) = &plan {
            isolation.apply_environment(&mut command);
        }
        #[cfg(windows)]
        {
            let existing_path = std::env::var("PATH").ok();
            let bundled_rg = super::bundled_rg::bundled_rg_dir();
            if let Some(path) = host_shell_path(existing_path.as_deref(), bundled_rg.as_deref()) {
                command.env(BUNDLED_RG_PATH_KEY, path);
            }
        }
        command
            .env("LANG", "C.UTF-8")
            .env("LC_ALL", "C.UTF-8")
            .env("PYTHONIOENCODING", "utf-8");
        // Unix 下让命令自成进程组：取消 / 超时按组回收时，`bash -c '… & …'`
        // 拉起的后代也一起被终止，不止直接子进程。
        configure_process_group(&mut command);
        if cancel.is_cancelled() {
            return Ok(cancelled_outcome());
        }
        let mut child = command
            .spawn()
            .map_err(|error| ToolError::new(format!("命令执行失败：{error}")))?;
        // 沙盒 launcher 在读策略：写完立刻关掉，否则命令会阻塞在等 stdin EOF 上。
        // 非沙盒路径的 stdin 是空管道，等同原来的 `Stdio::null()`。
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(text) = policy {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
                let _ = stdin.flush();
            }
        }

        // 命令树纳入 kill-on-close Job：宿主退出（含崩溃）时由操作系统递归回收，
        // 不依赖按 PID 重新查找，也不受受限桌面会话下的 `taskkill` 权限限制。
        let mut job = KillOnCloseJob::assign(&child);
        let pid = child.id();
        cancel.register(pid);
        let stdout = child.stdout.take().map(spawn_reader);
        let stderr = child.stderr.take().map(spawn_reader);

        let deadline = deadline_after(timeout_seconds);
        let mut cancelled = false;
        let status = loop {
            if let Ok(Some(status)) = child.try_wait() {
                break Some(status);
            }
            if cancel.is_cancelled() {
                kill_process_tree(&mut child, job.take());
                cancelled = true;
                break None;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                kill_process_tree(&mut child, job.take());
                cancel.unregister(pid);
                return Err(ToolError::new(format!(
                    "命令执行超过 {timeout_seconds} 秒，已终止。{}",
                    TIMEOUT_ADVICE
                )));
            }
            thread::sleep(POLL_INTERVAL);
        };
        cancel.unregister(pid);
        // 主进程已结束（或已按取消终止）：先关闭 kill-on-close Job，
        // 终止继承了 stdout/stderr 写端的后代，读线程才能看到 EOF 收尾。
        if let Some(job) = job.take() {
            job.close();
        }
        let _ = child.wait();
        let stdout_bytes = join_bytes_reader(stdout, cancel);
        let stderr_bytes = join_bytes_reader(stderr, cancel);
        if cancelled {
            return Ok(cancelled_outcome());
        }
        let return_code = status
            .and_then(|status| status.code())
            .map(i64::from)
            .unwrap_or(-1);
        Ok(self.finish(
            &invocation,
            text,
            return_code,
            String::from_utf8_lossy(&stdout_bytes).to_string(),
            String::from_utf8_lossy(&stderr_bytes).to_string(),
            plan.is_isolated(),
            host_execution,
        ))
    }

    /// 沙盒路径：以 AppContainer 身份执行同一条命令。
    ///
    /// 与宿主路径刻意保持同一套「退出码 + 解释器 + stdout/stderr」组织方式，
    /// 只在开头多一行 `[sandbox:appcontainer]` 标记，让人一眼看出这条命令在隔离内跑。
    #[cfg(windows)]
    fn run_isolated(
        &self,
        invocation: &Invocation,
        command: &str,
        timeout_seconds: i64,
        cancel: &CancelToken,
        isolation: &crate::sandbox::Isolation,
    ) -> Result<CommandOutcome, ToolError> {
        if cancel.is_cancelled() {
            return Ok(cancelled_outcome());
        }
        let mut spawned = isolation.spawn(&invocation.args).map_err(|error| {
            sandbox_error(
                format!("沙盒内命令启动失败，命令未执行（不会自动回退到宿主身份）：{error}"),
                "SANDBOX_SPAWN_FAILED",
            )
        })?;
        let pid = spawned.child.id();
        cancel.register(pid);

        let deadline = deadline_after(timeout_seconds);
        let mut cancelled = false;
        let exit_code = loop {
            if let Some(code) = spawned.child.try_wait() {
                break Some(code);
            }
            if cancel.is_cancelled() {
                spawned.child.kill();
                cancelled = true;
                break None;
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                spawned.child.kill();
                cancel.unregister(pid);
                return Err(ToolError::new(format!(
                    "命令执行超过 {timeout_seconds} 秒，已终止。{}",
                    TIMEOUT_ADVICE
                )));
            }
            thread::sleep(POLL_INTERVAL);
        };
        cancel.unregister(pid);
        // 释放 Windows 隔离子进程持有的 Job/进程句柄：Job 为 kill-on-close，
        // 关闭后残留后代（可能继承了 stdout/stderr）一起终止，读线程才能收尾。
        let crate::sandbox::Spawned {
            child,
            stdout,
            stderr,
        } = spawned;
        drop(child);
        let stdout_bytes = join_bytes_reader(Some(stdout), cancel);
        let stderr_bytes = join_bytes_reader(Some(stderr), cancel);
        if cancelled {
            return Ok(cancelled_outcome());
        }
        let return_code = exit_code.map(i64::from).unwrap_or(-1);
        Ok(self.finish(
            invocation,
            command,
            return_code,
            decode_console_bytes(&stdout_bytes),
            decode_console_bytes(&stderr_bytes),
            true,
            false,
        ))
    }

    /// 两条执行路径共用的结果组织。
    fn finish(
        &self,
        invocation: &Invocation,
        command: &str,
        return_code: i64,
        stdout_text: String,
        stderr_text: String,
        isolated: bool,
        host_execution: bool,
    ) -> CommandOutcome {
        let mut parts = vec![format!("退出码：{return_code}")];
        if isolated {
            // 标记随平台/模式变化：AppContainer 与 Landlock 是两套完全不同的隔离，
            // 在输出里写成同一个名字会让人排查时找错方向。
            parts.push(format!("{} 本命令以隔离身份执行", self.gate.label()));
        }
        if host_execution {
            parts.push("已获用户授权跳出沙盒，本命令以宿主身份执行".to_string());
        }
        parts.push(format!("Shell：{}", invocation.label));
        if !stdout_text.trim().is_empty() {
            parts.push(format!(
                "stdout:
{}",
                self.sampled(stdout_text.trim().to_string())
            ));
        }
        if !stderr_text.trim().is_empty() {
            parts.push(format!(
                "stderr:
{}",
                self.sampled(stderr_text.trim().to_string())
            ));
        }
        // 沙盒内非零退出时补一段边界说明：越界访问、宿主环境变量缺失等在沙盒里都只表现为
        // 普通 shell 错误，不点明的话模型只会反复原样重试。
        if isolated && return_code != 0 {
            let blocked = self.gate.sandbox().blocked_paths_in_command(command);
            let mut notice = String::from(
                "提示：本命令在沙盒内以非零退出码结束。若错误是「拒绝访问 / Access is denied / \
                 找不到路径」或涉及工作区外的路径（如 CARGO_TARGET_DIR、LIBCLANG_PATH、\
                 CMAKE_TOOLCHAIN_FILE 等），通常是沙盒边界所致，不要原样反复重试。",
            );
            if !blocked.is_empty() {
                notice.push('\n');
                notice.push_str(&blocked_paths_notice(&blocked));
            }
            notice.push('\n');
            notice.push_str(sandbox_guidance());
            parts.push(notice);
        }
        CommandOutcome {
            ok: return_code == 0,
            output: parts.join(
                "

",
            ),
        }
    }

    fn sampled(&self, text: String) -> String {
        let save_path = command_output_path(&self.root, AGENT_TEMP_DIRECTORY);
        sample_command_output(&text, Some(&save_path))
    }
}

/// 把命令里检测到的沙盒外路径与对应的 `[sandbox.fs]` 配置片段写进回执。
fn blocked_paths_notice(paths: &[String]) -> String {
    let mut text = String::from(
        "[sandbox] 本命令涉及以下沙盒外路径（未在 [sandbox.fs] 白名单内，不会自动放行）：",
    );
    for path in paths {
        text.push_str(&format!("\n  - {path}"));
    }
    let joined = paths
        .iter()
        .map(|path| format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(", ");
    text.push_str(&format!(
        "\n若需要写入该目录，可把具体路径加入 config.toml（只读则用 readable）：\n\
         [sandbox.fs]\nwritable = [{joined}]"
    ));
    text
}

/// 沙盒边界与出路说明：越界失败、准备失败、解释器不可用、启动失败时都附在回执里。
///
/// 目的：让模型一眼看出「这是沙盒边界拦的」而不是普通 shell 错误，并知道可操作的出路
/// （显式配置 `[sandbox.fs]`，或等待执行前识别后的用户授权），不要原样反复重试。
/// 文案刻意不鼓励放开整个用户目录或含凭据的 `~/.cargo` 根。
fn sandbox_guidance() -> &'static str {
    "[sandbox] 边界说明：沙盒内只能读写工作区、沙盒临时目录以及 `[sandbox.fs] readable`/`writable` \
     显式配置的目录，且不继承宿主环境变量（如 CARGO_TARGET_DIR、RUSTUP_HOME、CARGO_HOME、\
     LIBCLANG_PATH、CMAKE_TOOLCHAIN_FILE 等）。若失败源于访问这些范围之外的路径或系统管理操作，\
     可任选一条出路：\n\
     1) 把必需的具体目录（不要整个用户目录，也不要含凭据的 ~/.cargo 根）加入配置 \
     `[sandbox.fs] readable`（只读）或 `[sandbox.fs] writable`（可写）后重试；\n\
     2) 对明确越界路径或已知需要外部工具链/缓存的构建命令（如 cargo build/check/test、cmake、\
     make 等），代码会在执行前识别并请用户在「允许一次 / 总是允许 / 不允许」中决定；\
     模型不能自行传参请求跳出沙盒，auto/review 审批模式也不会自动同意，拒绝、无界面、超时或取消均不执行。"
}

/// 沙盒准备/启动类错误：保留原错误码与原因，并附上 [`sandbox_guidance`]。
fn sandbox_error(message: String, code: &'static str) -> ToolError {
    ToolError::coded(format!("{message}\n{}", sandbox_guidance()), code, false)
}

fn cancelled_outcome() -> CommandOutcome {
    CommandOutcome {
        ok: false,
        output: "命令已取消。".to_string(),
    }
}

/// 解沙盒子进程的输出字节。
///
/// 宿主路径继承宿主自己的控制台，输出本来就是 UTF-8；沙盒进程的 stdout 是管道，
/// 程序按**控制台代码页**（中文系统上是 936/GBK）写字节。因此先按 UTF-8 严格解，
/// 失败再按 GBK——顺序不能反：GBK 也能"解开"UTF-8 的中文，但会得到乱码。
fn decode_console_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
            decoded.to_string()
        }
    }
}

/// 超时截止时间：秒数大到 `Instant` 装不下时按「不设超时」处理。
///
/// 上限已取消，模型可以直接给一个天文数字；`Instant + Duration` 溢出会 panic，
/// 在这里换成 `None` 后循环里永不判超时，取消与 kill-on-close 仍然生效。
fn deadline_after(timeout_seconds: i64) -> Option<Instant> {
    deadline_after_seconds(timeout_seconds)
}

fn spawn_reader<R: Read + Send + 'static>(mut stream: R) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut collected = CommandOutputBuffer::default();
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => collected.push(&chunk[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        collected.finish()
    })
}

/// 读线程收尾：有界等待且响应取消，避免继承管道的长驻子进程把调用永久卡在 join 上。
fn join_bytes_reader(handle: Option<thread::JoinHandle<Vec<u8>>>, cancel: &CancelToken) -> Vec<u8> {
    let Some(handle) = handle else {
        return Vec::new();
    };
    let deadline = Instant::now() + READER_JOIN_TIMEOUT;
    loop {
        if handle.is_finished() {
            return handle.join().unwrap_or_default();
        }
        if cancel.is_cancelled() || Instant::now() >= deadline {
            drop(handle);
            return Vec::new();
        }
        thread::sleep(READER_JOIN_POLL);
    }
}
/// 回收一整棵进程树：纳入了 Job 时关句柄让它递归终止，否则按 PID（Unix 下按进程组）回收。
///
/// 句柄在正常路径上由作用域结束时的 `Drop` 关闭，因此「命令留在后台的常驻进程」
/// 也会随本次调用结束时被清掉——与 Python `tool_process` 的 `finally` 语义一致。
fn kill_process_tree(child: &mut Child, job: Option<KillOnCloseJob>) {
    terminate_process_tree(child, job, true);
}
/// 测试用唯一临时目录：按进程号 + 原子序号命名，Drop 时只清理自己创建的目录。
#[cfg(test)]
pub(crate) struct TestDir {
    path: PathBuf,
}

#[cfg(test)]
impl TestDir {
    pub(crate) fn new(prefix: &str) -> Self {
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("创建测试临时目录");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

impl From<CommandOutcome> for ToolOutcome {
    fn from(outcome: CommandOutcome) -> Self {
        Ok(outcome.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn bash_invocation_uses_pipefail_and_login_shell() {
        let env = |name: &str| match name {
            "PATH" => std::env::var("PATH").ok(),
            _ => None,
        };
        match invocation_with("echo hi", Shell::Bash, &env) {
            Ok(invocation) => {
                assert_eq!(invocation.label, "Bash");
                assert_eq!(&invocation.args[1..], ["-o", "pipefail", "-lc", "echo hi"]);
            }
            Err(error) => {
                // 未装 Git Bash 的机器上必须是明确报错，而不是回退到别的 Shell。
                assert!(error.message.contains("Git Bash"), "{}", error.message);
            }
        }
    }

    #[test]
    fn powershell_invocation_wraps_command_with_utf8_prefix() {
        let env = |name: &str| match name {
            "PATH" => std::env::var("PATH").ok(),
            _ => None,
        };
        match invocation_with("Get-Location", Shell::PowerShell, &env) {
            Ok(invocation) => {
                assert_eq!(invocation.label, "PowerShell");
                assert_eq!(
                    &invocation.args[1..5],
                    ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
                );
                let script = &invocation.args[5];
                assert!(script.starts_with("$ErrorActionPreference = 'Stop'; "));
                assert!(script.contains("[Console]::OutputEncoding = $__OmniCrawlUtf8;"));
                assert!(script.contains("& {\nGet-Location\n$global:__OmniCrawlOk = $?"));
                assert!(script.ends_with(
                    "if ($null -ne $__OmniCrawlExitCode -and $__OmniCrawlExitCode -ne 0) { exit $__OmniCrawlExitCode }; \
                     if (-not $global:__OmniCrawlOk) { exit 1 }"
                ));
            }
            Err(error) => assert!(error.message.contains("PowerShell"), "{}", error.message),
        }
    }

    /// 宿主侧不得改动用户的执行策略；只有沙盒内才补 `Bypass`。
    ///
    /// 两者分开不是为了形式：`-ExecutionPolicy Bypass` 等于绕过用户自己的安全设置，
    /// 在宿主上这么做是越权。沙盒内则是唯一可行选择——AppContainer 读不到策略注册表，
    /// 不补 Bypass 就连 `npm.cmd` 都跑不起来。
    #[cfg(windows)]
    #[test]
    fn only_the_sandbox_adds_execution_policy_bypass() {
        let env = |name: &str| match name {
            "PATH" => std::env::var("PATH").ok(),
            "SystemRoot" => std::env::var("SystemRoot").ok(),
            _ => None,
        };
        let hosted = invocation_with("Get-Location", Shell::PowerShell, &env).expect("宿主侧可用");
        assert!(
            !hosted.args.iter().any(|arg| arg == "-ExecutionPolicy"),
            "宿主侧不得改执行策略：{:?}",
            hosted.args
        );
        let isolated =
            invocation_for("Get-Location", Shell::PowerShell, &env, true).expect("沙盒侧可用");
        let policy = isolated
            .args
            .iter()
            .position(|arg| arg == "-ExecutionPolicy")
            .expect("沙盒内必须补 -ExecutionPolicy");
        assert_eq!(isolated.args[policy + 1], "Bypass");
    }

    #[test]
    fn missing_shell_reports_python_texts() {
        let bash = invocation_with("echo hi", Shell::Bash, &no_env).unwrap_err();
        assert_eq!(
            bash.message,
            "未找到可用的 Git Bash。请安装 Git for Windows，或设置 PATH 后重试。"
        );
        let powershell = invocation_with("echo hi", Shell::PowerShell, &no_env).unwrap_err();
        assert_eq!(powershell.message, "未找到 PowerShell 可执行文件。");
    }

    #[test]
    fn argument_validation_matches_python() {
        let root = std::env::temp_dir().join("omnicrawl-tui-command-args");
        let runner = CommandRunner::new(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS);
        let cancel = CancelToken::new();

        let empty = runner
            .run_shell(&args(json!({"command": "   "})), Shell::Bash, &cancel)
            .unwrap_err();
        assert_eq!(empty.message, "command 不能为空。");

        let extra = runner
            .run_shell(
                &args(json!({"command": "echo hi", "cwd": "."})),
                Shell::Bash,
                &cancel,
            )
            .unwrap_err();
        assert_eq!(extra.message, "显式命令工具不支持参数：cwd。");

        let diagnostic_type = runner
            .run_shell(
                &args(json!({"command": "echo hi", "diagnostic_command": 5})),
                Shell::Bash,
                &cancel,
            )
            .unwrap_err();
        assert_eq!(diagnostic_type.message, "diagnostic_command 必须是字符串。");
    }

    #[test]
    fn oversized_timeouts_are_not_clamped() {
        // 上限取消后，模型给的秒数原样生效；只有下限 1 秒与「装不下即不设超时」两条兜底。
        let args_with =
            |seconds: i64| args(json!({"command": "echo hi", "timeout_seconds": seconds}));
        assert_eq!(
            explicit_timeout_seconds(&args_with(9999)),
            Some(9999),
            "正整数显式时限原样保留，不受批次截断"
        );
        assert_eq!(
            explicit_timeout_seconds(&args_with(1)),
            Some(1),
            "短超时也要生效"
        );
        assert_eq!(
            explicit_timeout_seconds(&args_with(0)),
            None,
            "非正数视为未显式指定"
        );
        // `i64::MAX` 超过 `Instant` 能表示的范围时应当装不下（`None`），但不同平台的
        // 时钟原点不同（Windows 能表示得比 Linux 更远），因此只断言「不 panic 且不会
        // 给出一个比 1 秒更早的时刻」，不钉死具体是哪个分支。
        assert!(deadline_after(i64::MAX).is_none_or(|deadline| deadline > Instant::now()));
        assert!(deadline_after(1).is_some());
    }

    #[test]
    fn cancel_token_marks_and_reports() {
        let cancel = CancelToken::new();
        assert!(!cancel.is_cancelled());
        cancel.register(999_999);
        cancel.cancel();
        assert!(cancel.is_cancelled());
        cancel.unregister(999_999);
    }

    #[test]
    fn forked_cancel_tokens_stop_independently_and_propagate_from_parent() {
        let parent = CancelToken::new();
        let first = parent.fork();
        let second = parent.fork();
        first.cancel();
        assert!(first.is_cancelled());
        assert!(
            !second.is_cancelled(),
            "只中断最早一个调用，其他并行调用不受影响"
        );
        assert!(!parent.is_cancelled());

        parent.cancel();
        assert!(second.is_cancelled(), "整回合取消级联到按调用子令牌");
        parent.reset();
        assert!(!parent.is_cancelled());
        assert!(
            second.is_cancelled(),
            "父令牌 reset 后旧调用的子令牌不能恢复，避免旧进程重新执行"
        );
        let fresh = parent.fork();
        assert!(!fresh.is_cancelled());
    }

    #[test]
    fn reset_clears_the_cancel_mark_for_the_next_turn() {
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(cancel.is_cancelled());
        cancel.reset();
        assert!(
            !cancel.is_cancelled(),
            "新回合必须能继续执行命令（Esc 后继续对话的回归）"
        );
    }

    /// 沙盒内非零退出的回执必须点明边界并给出两条出路，而不是让模型瞎猜。
    #[test]
    fn isolated_failure_receipt_explains_the_sandbox_boundary_and_ways_out() {
        let root = std::env::temp_dir().join("omnicrawl-tui-command-sandbox-notice");
        let runner = CommandRunner::new(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS);
        let invocation = Invocation {
            args: vec!["x".to_string()],
            label: "PowerShell".to_string(),
        };
        let failed = runner.finish(
            &invocation,
            "",
            1,
            String::new(),
            "Access is denied".to_string(),
            true,
            false,
        );
        assert!(!failed.ok);
        assert!(failed.output.contains("沙盒"), "{}", failed.output);
        assert!(
            failed.output.contains("[sandbox.fs] writable"),
            "{}",
            failed.output
        );
        assert!(
            failed.output.contains("允许一次"),
            "出路说明应告知代码识别后的用户授权流程：{}",
            failed.output
        );
        assert!(failed.output.contains("总是允许"), "{}", failed.output);
        assert!(
            !failed.output.contains("unsandboxed"),
            "不再引导模型传旧参数：{}",
            failed.output
        );
        assert!(
            !failed.output.contains("escape_auto_review"),
            "{}",
            failed.output
        );

        // 成功时与宿主执行时都不附加这段提示。
        let succeeded = runner.finish(
            &invocation,
            "",
            0,
            String::new(),
            String::new(),
            true,
            false,
        );
        assert!(succeeded.ok);
        assert!(
            !succeeded.output.contains("unsandboxed"),
            "{}",
            succeeded.output
        );
        let hosted = runner.finish(
            &invocation,
            "",
            1,
            String::new(),
            "Access is denied".to_string(),
            false,
            true,
        );
        assert!(
            hosted.output.contains("已获用户授权跳出沙盒"),
            "{}",
            hosted.output
        );
        assert!(!hosted.output.contains("unsandboxed"), "{}", hosted.output);
        assert!(
            !failed.output.contains("本命令涉及以下沙盒外路径"),
            "没有越界路径时不输出空列表：{}",
            failed.output
        );
    }

    #[cfg(windows)]
    #[test]
    fn isolated_failure_receipt_lists_blocked_paths_and_config_snippet() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        let root = std::env::temp_dir().join("omnicrawl-tui-command-blocked-paths");
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let invocation = Invocation {
            args: vec!["x".to_string()],
            label: "PowerShell".to_string(),
        };
        let command = r#"$env:CARGO_TARGET_DIR = "G:/compile/cargo-target"; cargo build"#;
        let failed = runner.finish(
            &invocation,
            command,
            1,
            String::new(),
            "Access is denied".to_string(),
            true,
            false,
        );
        assert!(
            failed.output.contains("[sandbox] 本命令涉及以下沙盒外路径"),
            "{}",
            failed.output
        );
        assert!(
            failed.output.contains(r"  - G:\compile\cargo-target"),
            "{}",
            failed.output
        );
        assert!(
            failed
                .output
                .contains(r#"writable = ["G:\\compile\\cargo-target"]"#),
            "{}",
            failed.output
        );
        assert!(
            failed.output.contains("[sandbox.fs] readable"),
            "{}",
            failed.output
        );
        assert!(!failed.output.contains("unsandboxed"), "{}", failed.output);
        assert!(failed.output.contains("允许一次"), "{}", failed.output);
    }

    #[cfg(windows)]
    #[test]
    fn isolated_failure_receipt_merges_multiple_blocked_paths() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.writable = vec![r"D:\data".to_string()];
        let root = std::env::temp_dir().join("omnicrawl-tui-command-blocked-multiple");
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let invocation = Invocation {
            args: vec!["x".to_string()],
            label: "PowerShell".to_string(),
        };
        let command = r"CARGO_TARGET_DIR=G:/compile/cargo-target copy C:\outside\a.txt .\inside.txt D:\data\ok.txt";
        let failed = runner.finish(
            &invocation,
            command,
            1,
            String::new(),
            "Access is denied".to_string(),
            true,
            false,
        );
        assert!(
            failed.output.contains(r"  - G:\compile\cargo-target"),
            "{}",
            failed.output
        );
        assert!(
            failed.output.contains(r"  - C:\outside\a.txt"),
            "{}",
            failed.output
        );
        assert!(
            !failed.output.contains(r"  - D:\data\ok.txt"),
            "{}",
            failed.output
        );
        assert!(
            failed
                .output
                .contains(r#"writable = ["G:\\compile\\cargo-target", "C:\\outside\\a.txt"]"#),
            "{}",
            failed.output
        );
    }

    /// 沙盒准备/启动失败的回执同样要说明是沙盒造成并给出可操作出路。
    #[test]
    fn sandbox_preparation_errors_are_marked_and_actionable() {
        let error = sandbox_error(
            "沙盒无法启用，命令未执行（不会自动回退到宿主身份）：boom".to_string(),
            "SANDBOX_UNAVAILABLE",
        );
        assert_eq!(error.code.as_deref(), Some("SANDBOX_UNAVAILABLE"));
        assert!(!error.retryable);
        assert!(error.message.contains("不会自动回退到宿主身份"));
        assert!(error.message.contains("[sandbox.fs] readable"));
        assert!(error.message.contains("[sandbox.fs] writable"));
        assert!(error.message.contains("允许一次"));
        assert!(!error.message.contains("unsandboxed"));
        assert!(!error.message.contains("escape_auto_review"));
    }

    /// 旧 `unsandboxed` 参数无论真假、无论沙盒是否开启都明确拒绝，不执行命令。
    #[test]
    fn legacy_unsandboxed_argument_is_explicitly_rejected() {
        let dir = TestDir::new("omnicrawl-command-legacy-unsandboxed");
        let root = dir.path().to_path_buf();
        let runner = CommandRunner::new(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS);
        let cancel = CancelToken::new();
        for value in [json!(true), json!(false), json!("true"), json!(null)] {
            let marker = dir.join("should-not-exist.txt");
            let command = format!(
                "Set-Content -Path '{}' -Value ran -ErrorAction SilentlyContinue; echo hi",
                marker.display()
            );
            let error = runner
                .run_shell(
                    &args(json!({"command": command, "unsandboxed": value})),
                    Shell::PowerShell,
                    &cancel,
                )
                .unwrap_err();
            assert!(
                error.message.contains("unsandboxed")
                    && error.message.contains("不再支持")
                    && error.message.contains("未执行"),
                "value={value:?} message={}",
                error.message
            );
            assert!(!marker.exists(), "旧参数被拒时不得执行命令");
        }
    }

    /// 无审批界面时，代码识别到需要宿主执行的命令必须失败关闭；不执行、不隐式重跑。
    #[cfg(windows)]
    #[test]
    fn escape_denial_without_interface_fails_closed_without_running() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.mode = omnicrawl_config::features::sandbox::SandboxMode::AppContainer;
        let dir = TestDir::new("omnicrawl-tui-command-escape-denied");
        let root = dir.path().to_path_buf();
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let cancel = CancelToken::new();
        let marker = dir.join("host-marker.txt");
        let command = format!(
            "Set-Content -Path '{}' -Value ran; cargo build",
            marker.display()
        );
        let error = runner
            .run_shell(
                &args(json!({"command": command})),
                Shell::PowerShell,
                &cancel,
            )
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        assert!(
            error.message.contains("当前没有可用的审批界面"),
            "{}",
            error.message
        );
        assert!(error.message.contains("允许一次"), "{}", error.message);
        assert!(error.message.contains("不允许"), "{}", error.message);
        assert!(error.message.contains("auto/review"), "{}", error.message);
        assert!(
            error.message.contains("[sandbox.fs] readable"),
            "{}",
            error.message
        );
        assert!(!marker.exists(), "无界面拒绝时命令不得执行");
    }

    /// 有界面时展示原因 / Shell / 完整命令，用户拒绝后不执行也不能自动转宿主重跑。
    #[cfg(windows)]
    #[test]
    fn escape_denial_reports_pending_details_and_user_refusal() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.mode = omnicrawl_config::features::sandbox::SandboxMode::AppContainer;
        let dir = TestDir::new("omnicrawl-tui-command-escape-refused");
        let root = dir.path().to_path_buf();
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let escape = sandbox.escape();
        escape.set_interactive(true);
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let cancel = CancelToken::new();
        let marker = dir.join("refused-marker.txt");
        let long_command = format!(
            "Set-Content -Path '{}' -Value ran; cargo test --lib {}",
            marker.display(),
            "a".repeat(260)
        );
        let command_for_thread = long_command.clone();
        let error = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                runner.run_shell(
                    &args(json!({"command": command_for_thread})),
                    Shell::PowerShell,
                    &cancel,
                )
            });
            for _ in 0..500 {
                if let Some(pending) = escape.pending() {
                    assert_eq!(pending.shell, "powershell");
                    assert_eq!(pending.command, long_command, "待决命令不能截断");
                    assert!(pending.reason.contains("主命令"), "{}", pending.reason);
                    assert!(
                        pending.reason.contains("工具链") || pending.reason.contains("沙盒外"),
                        "{}",
                        pending.reason
                    );
                    escape
                        .answer_decision(pending.id, crate::sandbox::escape::EscapeDecision::Deny);
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap().unwrap_err()
        });
        assert_eq!(error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        assert!(error.message.contains("用户拒绝"), "{}", error.message);
        assert!(error.message.contains("不允许"), "{}", error.message);
        assert!(
            error.message.contains("[sandbox.fs] writable"),
            "{}",
            error.message
        );
        assert!(!marker.exists(), "拒绝后命令不得执行");
        assert!(!escape.has_pending());
    }

    /// 总是允许只在同工作区/会话/Shell/精确命令下生效，下一次同命令自动放行且不同命令仍需询问。
    #[cfg(windows)]
    #[test]
    fn escape_always_allow_reuses_exact_command_only_and_clears_on_session_switch() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.mode = omnicrawl_config::features::sandbox::SandboxMode::AppContainer;
        let dir = TestDir::new("omnicrawl-tui-command-escape-always");
        let root = dir.path().to_path_buf();
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let escape = sandbox.escape();
        escape.set_workspace(root.to_string_lossy());
        escape.set_session("session-a");
        escape.set_interactive(true);
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let cancel = CancelToken::new();
        let command = r"Test-Path 'C:\outside\probe.txt'";
        let args_map = args(json!({"command": command}));
        let first = std::thread::scope(|scope| {
            let handle = scope.spawn(|| runner.run_shell(&args_map, Shell::PowerShell, &cancel));
            for _ in 0..500 {
                if let Some(pending) = escape.pending() {
                    assert_eq!(pending.command, command);
                    assert_eq!(pending.shell, "powershell");
                    assert!(
                        pending.reason.contains("沙盒允许范围外的路径"),
                        "{}",
                        pending.reason
                    );
                    escape.answer_decision(
                        pending.id,
                        crate::sandbox::escape::EscapeDecision::AlwaysAllow,
                    );
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap().expect("宿主执行应成功")
        });
        assert!(first.ok, "{}", first.output);
        assert!(
            first.output.contains("已获用户授权跳出沙盒"),
            "{}",
            first.output
        );

        // 同命令再次调用不再弹窗，直接宿主执行。
        let second = runner
            .run_shell(&args_map, Shell::PowerShell, &cancel)
            .expect("同命令应命中总是允许");
        assert!(second.ok, "{}", second.output);
        assert!(!escape.has_pending());

        // 换一条命令不命中，必须重新询问；这里让用户拒绝，确保不是整会话放行。
        let other = r"Test-Path 'C:\outside\other.txt'";
        let other_args = args(json!({"command": other}));
        let other_error = std::thread::scope(|scope| {
            let handle = scope.spawn(|| runner.run_shell(&other_args, Shell::PowerShell, &cancel));
            for _ in 0..500 {
                if let Some(pending) = escape.pending() {
                    assert_eq!(pending.command, other);
                    escape
                        .answer_decision(pending.id, crate::sandbox::escape::EscapeDecision::Deny);
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap().unwrap_err()
        });
        assert_eq!(other_error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));

        // 切会话后旧命令的总是允许也被清理，必须重新询问（同样拒绝以免阻塞）。
        escape.set_session("session-b");
        let session_error = std::thread::scope(|scope| {
            let handle = scope.spawn(|| runner.run_shell(&args_map, Shell::PowerShell, &cancel));
            for _ in 0..500 {
                if let Some(pending) = escape.pending() {
                    assert_eq!(pending.command, command);
                    escape
                        .answer_decision(pending.id, crate::sandbox::escape::EscapeDecision::Deny);
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap().unwrap_err()
        });
        assert_eq!(session_error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        assert!(!escape.has_pending());
    }

    /// 主命令与诊断命令分别判定：只给真正需要的命令扩大权限，待决请求带完整组合。
    #[cfg(windows)]
    #[test]
    fn diagnostic_command_is_judged_separately_and_not_elevated_when_unneeded() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.mode = omnicrawl_config::features::sandbox::SandboxMode::AppContainer;
        let dir = TestDir::new("omnicrawl-tui-command-escape-diagnostic");
        let root = dir.path().to_path_buf();
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let escape = sandbox.escape();
        // 直接检查判定结果：简单主命令不触发，构建诊断命令触发；反之亦然。
        assert!(sandbox.escape_reason_for_command("echo hi").is_none());
        assert!(sandbox.escape_reason_for_command("cargo test").is_some());
        let simple = sandbox.escape_reason_for_command("echo hi");
        let diag = sandbox.escape_reason_for_command("cargo test");
        assert!(simple.is_none() && diag.is_some());

        // 无界面拒绝整次调用（而不是只放行诊断后忽略主命令错误）。
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let cancel = CancelToken::new();
        let marker = dir.join("diag-marker.txt");
        let diagnostic = format!(
            "Set-Content -Path '{}' -Value ran; cargo test",
            marker.display()
        );
        let error = runner
            .run_shell(
                &args(json!({"command": "echo hi", "diagnostic_command": diagnostic})),
                Shell::PowerShell,
                &cancel,
            )
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        assert!(!marker.exists());
        assert!(!escape.has_pending());
    }

    /// 需要诊断组合的待决请求：展示原因/Shell/两条完整命令。
    #[cfg(windows)]
    #[test]
    fn diagnostic_pending_request_carries_full_command_combination() {
        let mut config = omnicrawl_config::features::sandbox::SandboxConfig::default();
        config.enabled = true;
        config.mode = omnicrawl_config::features::sandbox::SandboxMode::AppContainer;
        let dir = TestDir::new("omnicrawl-tui-command-diag-pending");
        let root = dir.path().to_path_buf();
        let sandbox = Arc::new(Sandbox::new(
            config,
            root.clone(),
            root.join(AGENT_TEMP_DIRECTORY),
        ));
        let escape = sandbox.escape();
        escape.set_interactive(true);
        let runner = CommandRunner::with_sandbox(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS, sandbox);
        let cancel = CancelToken::new();
        let primary = "echo primary";
        let diagnostic = format!("cargo test {}", "d".repeat(220));
        let diag_for_thread = diagnostic.clone();
        let error = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                runner.run_shell(
                    &args(json!({
                        "command": primary,
                        "diagnostic_command": diag_for_thread,
                    })),
                    Shell::PowerShell,
                    &cancel,
                )
            });
            for _ in 0..500 {
                if let Some(pending) = escape.pending() {
                    assert_eq!(pending.command, primary);
                    assert_eq!(pending.diagnostic_command, diagnostic);
                    assert!(pending.reason.contains("诊断命令"), "{}", pending.reason);
                    assert!(pending.reason.contains("工具链"), "{}", pending.reason);
                    escape
                        .answer_decision(pending.id, crate::sandbox::escape::EscapeDecision::Deny);
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap().unwrap_err()
        });
        assert_eq!(error.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        assert!(!escape.has_pending());
    }

    #[test]
    fn reader_join_is_bounded_and_cancellable() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let stuck = thread::spawn(|| {
            thread::sleep(Duration::from_secs(5));
            Vec::new()
        });
        let started = Instant::now();
        assert!(join_bytes_reader(Some(stuck), &cancel).is_empty());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "取消后读线程收尾必须立刻返回"
        );
    }

    #[test]
    fn reader_keeps_bounded_head_and_tail() {
        let data = vec![b'x'; 9 * 1024 * 1024];
        let handle = spawn_reader(std::io::Cursor::new(data));
        let bytes = join_bytes_reader(Some(handle), &CancelToken::new());
        assert!(bytes.len() <= 8 * 1024 * 1024, "读线程必须按 8MiB 截断");
        assert!(
            String::from_utf8_lossy(&bytes).contains("[... output truncated ...]"),
            "超限输出必须保留截断标记"
        );
    }

    #[test]
    fn a_turn_after_a_cancelled_one_really_runs() {
        // 端到端最小回归：取消 → 复位 → 同一条命令必须真的跑起来并拿到正常退出码。
        let env = |name: &str| std::env::var(name).ok();
        if find_bash_executable(&env).is_none() {
            // 没装 Git Bash 的机器上只能验到标记层；跨平台 CI 上必须真跑。
            return;
        }
        let root = std::env::temp_dir().join("omnicrawl-tui-command-cancel-reset");
        let _ = std::fs::create_dir_all(&root);
        let runner = CommandRunner::new(&root, DEFAULT_COMMAND_TIMEOUT_SECONDS);
        let cancel = CancelToken::new();
        cancel.cancel();
        let cancelled = runner
            .run_shell(&args(json!({"command": "echo hi"})), Shell::Bash, &cancel)
            .expect("取消必须回结果而不是错误");
        assert!(!cancelled.ok);
        assert_eq!(cancelled.output, "命令已取消。");

        cancel.reset();
        let resumed = runner
            .run_shell(&args(json!({"command": "echo hi"})), Shell::Bash, &cancel)
            .expect("复位后必须能执行");
        assert!(resumed.ok, "{}", resumed.output);
        assert!(resumed.output.contains("退出码：0"), "{}", resumed.output);
    }

    /// PowerShell 退出码回归：外部程序退出码要透传，cmdlet 失败不能因为
    /// `$LASTEXITCODE` 为空或残留 0 被报成成功，成功命令要保持 0。
    #[cfg(windows)]
    #[test]
    fn powershell_passes_through_native_exit_codes_and_flags_cmdlet_failure() {
        let env = |name: &str| std::env::var(name).ok();
        if find_powershell_executable(&env).is_none() {
            return;
        }
        let root = TestDir::new("omnicrawl-powershell-exit-codes");
        let runner = CommandRunner::new(root.path(), DEFAULT_COMMAND_TIMEOUT_SECONDS);
        let cancel = CancelToken::new();
        let run = |command: &str| {
            runner
                .run_shell(
                    &args(json!({"command": command})),
                    Shell::PowerShell,
                    &cancel,
                )
                .expect("PowerShell 应当可执行")
        };
        let native = run("cmd /c exit 7");
        assert!(!native.ok, "{}", native.output);
        assert!(native.output.contains("退出码：7"), "{}", native.output);

        let piped = run("cmd /c exit 7 | Out-Null");
        assert!(!piped.ok, "{}", piped.output);
        assert!(piped.output.contains("退出码：7"), "{}", piped.output);

        let failed_cmdlet =
            run("Get-Item Z:\\omnicrawl-no-such-path -ErrorAction SilentlyContinue");
        assert!(!failed_cmdlet.ok, "{}", failed_cmdlet.output);
        assert!(
            failed_cmdlet.output.contains("退出码：1"),
            "{}",
            failed_cmdlet.output
        );

        let stale_zero_then_failure =
            run("cmd /c exit 0; Get-Item Z:\\omnicrawl-no-such-path -ErrorAction SilentlyContinue");
        assert!(
            !stale_zero_then_failure.ok,
            "{}",
            stale_zero_then_failure.output
        );

        let returned = run("Write-Output ok; return");
        assert!(returned.ok, "{}", returned.output);

        let ok = run("Write-Output ok");
        assert!(ok.ok, "{}", ok.output);
        assert!(ok.output.contains("退出码：0"), "{}", ok.output);
    }

    /// 沙盒 bash 执行体：磁盘候选（PATH → 同目录 → 上一级）仍优先，全部缺失才退回内嵌副本。
    #[test]
    fn sandboxed_bash_prefers_disk_candidates_then_embedded_fallback() {
        let root = TestDir::new("omnicrawl-brush-resolution");
        let name = sandboxed_bash_file_name();
        let path_dir = root.join("path");
        let app_dir = root.join("app");
        let profile_dir = root.join("profile");
        let deps_dir = profile_dir.join("deps");
        for directory in [&path_dir, &app_dir, &profile_dir, &deps_dir] {
            std::fs::create_dir_all(directory).expect("建测试目录");
        }
        let path_brush = path_dir.join(name);
        let app_brush = app_dir.join(name);
        let profile_brush = profile_dir.join(name);
        std::fs::write(&path_brush, b"path").unwrap();
        std::fs::write(&app_brush, b"app").unwrap();
        std::fs::write(&profile_brush, b"profile").unwrap();

        let path_value = std::env::join_paths([&path_dir])
            .unwrap()
            .to_string_lossy()
            .to_string();
        let env_with_path = |key: &str| (key == "PATH").then(|| path_value.clone());
        let env_without_path = |_: &str| None;
        let exe = app_dir.join("omnicrawl-desktop.exe");

        // 1) PATH 优先于可执行文件同目录。
        let picked = resolve_sandboxed_bash(&env_with_path, Some(&exe), || None).unwrap();
        assert_eq!(picked, path_brush, "PATH 命中时不应改用同目录文件");

        // 2) PATH 没有时用可执行文件同目录（桌面安装目录未进 PATH 的形态）。
        let picked = resolve_sandboxed_bash(&env_without_path, Some(&exe), || None).unwrap();
        assert_eq!(picked, app_brush);

        // 3) 同目录没有时往上找一级（cargo 的 <profile>/deps 布局）。
        let deps_exe = deps_dir.join("omnicrawl_host_test.exe");
        let picked = resolve_sandboxed_bash(&env_without_path, Some(&deps_exe), || None).unwrap();
        assert_eq!(picked, profile_brush);

        // 4) 磁盘都没有时才调用内嵌回退；内嵌也没登记就返回 None。
        let isolated_dir = root.join("isolated");
        std::fs::create_dir_all(&isolated_dir).unwrap();
        let isolated_exe = isolated_dir.join("omnicrawl-desktop.exe");
        let embedded = root.join("embedded-brush");
        let picked = resolve_sandboxed_bash(&env_without_path, Some(&isolated_exe), || {
            Some(embedded.clone())
        });
        assert_eq!(picked, Some(embedded));
        assert_eq!(
            resolve_sandboxed_bash(&env_without_path, Some(&isolated_exe), || None),
            None
        );
    }

    /// 内嵌副本释放：同一份字节复用同一路径、不同字节互不覆盖、损坏文件会被重新写完整。
    #[test]
    fn embedded_bash_is_extracted_once_and_repaired_when_corrupted() {
        let root = TestDir::new("omnicrawl-embedded-bash");
        let cache = root.join("runtime");
        let bytes: &[u8] = b"MZ-fake-brush-binary";
        let first = extract_embedded_bash(bytes, &cache).expect("应能释放内嵌副本");
        assert!(
            first.is_file(),
            "释放后的路径必须已落盘：{}",
            first.display()
        );
        assert_eq!(std::fs::read(&first).unwrap(), bytes);
        let second = extract_embedded_bash(bytes, &cache).expect("再次释放应复用已有文件");
        assert_eq!(second, first, "同一份字节应落到同一个文件");

        let other = extract_embedded_bash(b"another-brush", &cache).expect("不同字节应另落一份");
        assert_ne!(other, first, "内容不同的副本不能互相覆盖");

        // 目标被截断（例如落盘中途崩溃）时必须重写完整，不能拿半截文件交给容器。
        std::fs::write(&first, b"short").unwrap();
        let repaired = extract_embedded_bash(bytes, &cache).expect("应修复损坏的副本");
        assert_eq!(repaired, first);
        assert_eq!(std::fs::read(&repaired).unwrap(), bytes);
    }

    #[cfg(windows)]
    #[test]
    fn host_shell_path_prepends_bundled_rg_dir() {
        let bundled = Path::new(r"C:\OmniCrawl\rg");
        let path = host_shell_path(Some(r"C:\Windows;C:\Tools"), Some(bundled))
            .expect("有内置 rg 时应构造 PATH");
        assert_eq!(path.split(';').next(), Some(r"C:\OmniCrawl\rg"));
        assert_eq!(host_shell_path(Some(r"C:\Windows"), None), None);
    }
}
