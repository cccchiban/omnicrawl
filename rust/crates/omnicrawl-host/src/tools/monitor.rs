//! `monitor` 工具：Agent 自持的后台命令。
//!
//! 语义基准是 `omnicrawl/workspace/monitor.py` 的 `BackgroundMonitorManager`：后台进程
//! 由当前宿主持有（宿主关闭或所属回合取消时回收整棵进程树），输出进内存环形缓冲，
//! 模型按游标增量轮询，不写持久化日志。参数与文案逐条对齐 Python。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use omnicrawl_controllers::shared::MAX_TOOL_TIMEOUT_SECONDS;

use super::arguments::{limited_int, optional_text};
#[cfg(windows)]
use super::command::invocation_for_isolation;
use super::command::{invocation_for, CancelToken, CommandOutcome, Shell};
use super::error::ToolError;
use crate::process_control::{
    configure_process_group, kill_process_tree_by_pid, terminate_process_tree, KillOnCloseJob,
};

/// 沙盒子进程的终止句柄：容器身份下的进程拿不到 `std::process::Child`，
/// 停止路径靠复制出的句柄终止。非 Windows 没有容器，因此这个类型不存在。
#[cfg(windows)]
type Terminator = crate::sandbox::Terminator;

pub const MAX_ACTIVE_MONITORS: usize = 20;
pub const MAX_BUFFERED_EVENTS: usize = 1_000;
pub const MAX_EVENT_CHARS: usize = 4_000;
pub const MAX_EVENTS_PER_POLL: usize = 200;
/// 停止任务时等待终态的时限（与 Python 一致）。
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// 等读取线程收尾的时限（与 Python 的 `reader.join(timeout=5)` 一致）：被杀进程树若
/// 留下持有管道写端的孤儿，终态不能无限期挂在 running 上。
const READER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
/// 宿主关闭时写入任务事件的停止原因（与 Python 同文案）。
const CLOSE_REASON: &str = "Agent 已关闭，已停止后台任务。";
/// 回合取消时写入任务事件的停止原因（与 Python 同文案）。
pub const CANCEL_REASON: &str = "当前回合已取消，后台任务已强制终止。";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Running,
    Completed,
    Failed,
    Stopped,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// 后台命令的一条可轮询事件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorEvent {
    sequence: u64,
    created_at: SystemTime,
    stream: String,
    text: String,
}

/// 后台任务的当前状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorSnapshot {
    monitor_id: String,
    command: String,
    shell: String,
    status: String,
    exit_code: Option<i32>,
    started_at: SystemTime,
    next_cursor: u64,
    dropped_events: u64,
}

/// 按游标读取到的增量事件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct MonitorPollResult {
    snapshot: MonitorSnapshot,
    events: Vec<MonitorEvent>,
    next_cursor: u64,
    first_available_cursor: u64,
}

/// 后台任务的对外快照（对应 Python `MonitorTaskSnapshot`，时间戳为 epoch 秒）。
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorTaskView {
    pub monitor_id: String,
    pub command: String,
    pub shell: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub started_at: f64,
    pub next_cursor: u64,
    pub dropped_events: u64,
}

impl MonitorTaskView {
    pub fn to_value(&self) -> Value {
        json!({
            "monitor_id": self.monitor_id,
            "command": self.command,
            "shell": self.shell,
            "status": self.status,
            "exit_code": self.exit_code,
            "started_at": self.started_at,
            "next_cursor": self.next_cursor,
            "dropped_events": self.dropped_events,
        })
    }
}

/// 后台任务的一条对外事件（对应 Python `MonitorEvent`）。
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorEventView {
    pub sequence: u64,
    pub created_at: f64,
    pub stream: String,
    pub text: String,
}

impl MonitorEventView {
    pub fn to_value(&self) -> Value {
        json!({
            "sequence": self.sequence,
            "created_at": self.created_at,
            "stream": self.stream,
            "text": self.text,
        })
    }
}

/// 一次按游标读取的对外结果（对应 Python `MonitorPollResult`）。
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorPollView {
    pub snapshot: MonitorTaskView,
    pub events: Vec<MonitorEventView>,
    pub next_cursor: u64,
    pub first_available_cursor: u64,
}

struct Task {
    monitor_id: String,
    command: String,
    shell: String,
    pid: u32,
    status: Status,
    exit_code: Option<i32>,
    stop_requested: bool,
    started_at: SystemTime,
    scope: Option<String>,
    events: VecDeque<MonitorEvent>,
    next_sequence: u64,
    dropped_events: u64,
    /// kill-on-close 的 Job 句柄：宿主退出（含崩溃）时由操作系统递归回收整棵进程树。
    ///
    /// 句柄随任务存活，任务终态或被显式停止时取出关闭；`Option` 是为了表达
    /// 「已交出」与「尚未纳入」两种情况——与 Python `ManagedMonitor.job_handle` 同义。
    job: Option<KillOnCloseJob>,
    /// 沙盒任务的终止句柄：进程已交给等待线程，停止路径靠它终止。
    #[cfg(windows)]
    terminator: Option<crate::sandbox::Terminator>,
    /// 本任务是否在沙盒里跑（展示与终止路径都要区分）。
    isolated: bool,
}

/// 后台任务的进程本体：宿主身份（`std::process::Child`）或容器身份（`SandboxChild`）。
///
/// 两条路径的等待与终止方式不同：前者用 `Child::wait` 与 PID 回收，后者没有
/// `Child` 可用（`PROCESS_INFORMATION` 无法构造 `Child`），靠 Job 句柄与复制出的
/// `Terminator` 终止。
enum Running {
    Host(Child),
    #[cfg(windows)]
    Sandbox(crate::sandbox::SandboxChild),
}

impl Running {
    fn pid(&self) -> u32 {
        match self {
            Self::Host(child) => child.id(),
            #[cfg(windows)]
            Self::Sandbox(child) => child.id(),
        }
    }

    /// 等退出码：沙盒侧用轮询（`try_wait` 已含 `STILL_ACTIVE` 的窗口处理）。
    fn wait(&mut self) -> i32 {
        match self {
            Self::Host(child) => child
                .wait()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(-1),
            #[cfg(windows)]
            Self::Sandbox(child) => loop {
                if let Some(code) = child.try_wait() {
                    break code as i32;
                }
                thread::sleep(Duration::from_millis(50));
            },
        }
    }

    /// 回收整棵进程树并等它退出。
    fn terminate(&mut self, job: Option<KillOnCloseJob>) {
        match self {
            Self::Host(child) => terminate_process_tree(child, job, true),
            #[cfg(windows)]
            Self::Sandbox(child) => {
                // `SandboxChild::kill` 走它自己的 kill-on-close Job，整棵树一起回收。
                child.kill();
                while child.try_wait().is_none() {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

struct State {
    tasks: BTreeMap<String, Task>,
    pending_starts: usize,
    closed: bool,
    counter: u64,
    active_limit: usize,
    buffer_limit: usize,
    event_chars: usize,
    scope: Option<String>,
    /// 正在 `wait_seconds` 长轮询里的任务。界面点「立即结束」时把 id 放进来唤醒等待，
    /// 让这一轮 poll 立刻带着当前快照返回，而不是等满超时。
    interrupted: BTreeSet<String>,
}

struct Inner {
    root: PathBuf,
    state: Mutex<State>,
    wake: Condvar,
    /// 沙盒策略：未注入时按关闭处理，后台命令以宿主身份跑。
    ///
    /// 单独一个锁而不是塞进 `State`：`start` 起进程时要长时间持锁会阻塞 `poll`。
    sandbox: Mutex<Option<Arc<crate::sandbox::Sandbox>>>,
}

/// 启动、轮询与终止后台命令；实例随宿主存活，进程随实例关闭被回收。
///
/// `Clone` 是共享同一个 `Arc<Inner>`：工具表重建时要把正在跑的后台任务带过去。
#[derive(Clone)]
pub struct MonitorManager {
    inner: Arc<Inner>,
}

impl MonitorManager {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_limits(
            root,
            MAX_ACTIVE_MONITORS,
            MAX_BUFFERED_EVENTS,
            MAX_EVENT_CHARS,
        )
    }

    fn with_limits(
        root: impl Into<PathBuf>,
        active_limit: usize,
        buffer_limit: usize,
        event_chars: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: root.into(),
                state: Mutex::new(State {
                    tasks: BTreeMap::new(),
                    pending_starts: 0,
                    closed: false,
                    counter: 0,
                    active_limit,
                    buffer_limit,
                    event_chars,
                    scope: None,
                    interrupted: BTreeSet::new(),
                }),
                wake: Condvar::new(),
                sandbox: Mutex::new(None),
            }),
        }
    }

    /// 接上沙盒策略：之后启动的后台命令按同一套隔离规则执行。
    ///
    /// 工具表重建会复用既有实例（正在跑的任务不能丢），所以这里用 setter 而不是构造参数。
    pub fn use_sandbox(&self, sandbox: Arc<crate::sandbox::Sandbox>) {
        *self
            .inner
            .sandbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sandbox);
    }

    fn sandbox(&self) -> Option<Arc<crate::sandbox::Sandbox>> {
        self.inner
            .sandbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 回合归属：本回合内启动的后台任务在该回合取消时被回收。
    pub fn set_scope(&self, scope: Option<String>) {
        self.state().scope = scope;
    }

    /// 执行一次 Monitor 调用：`start`、`poll`、`stop` 或 `list`。
    pub fn run(&self, arguments: &Map<String, Value>) -> Result<CommandOutcome, ToolError> {
        self.run_cancellable(arguments, &CancelToken::new())
    }

    pub(super) fn run_cancellable(
        &self,
        arguments: &Map<String, Value>,
        cancel: &CancelToken,
    ) -> Result<CommandOutcome, ToolError> {
        match optional_text(arguments, "action").to_lowercase().as_str() {
            "" | "start" => self.start(arguments, cancel),
            "status" | "log" | "logs" | "read" | "poll" => self.poll(arguments),
            "stop" => self.stop(arguments),
            "list" => Ok(self.list()),
            _ => Err(ToolError::new("action 仅支持 start、poll、stop 或 list。")),
        }
    }

    /// 终止所有仍在运行的后台进程，避免宿主退出后留下孤儿进程。
    pub fn close(&self) {
        let running: Vec<String> = {
            let mut state = self.state();
            state.closed = true;
            running_ids(&state)
        };
        for monitor_id in running {
            // 关闭路径优先尽力回收其余任务；单个进程已退出或清理失败不应阻止后续回收。
            let _ = self.stop_task(&monitor_id, CLOSE_REASON, true);
        }
    }

    /// 取消某个回合：回收该回合启动的后台任务（不等终态，取消路径不阻塞界面）。
    pub fn stop_scope(&self, scope: &str, reason: &str) -> Vec<String> {
        let ids: Vec<String> = {
            let state = self.state();
            state
                .tasks
                .values()
                .filter(|task| {
                    task.status == Status::Running && task.scope.as_deref() == Some(scope)
                })
                .map(|task| task.monitor_id.clone())
                .collect()
        };
        for monitor_id in &ids {
            let _ = self.stop_task(monitor_id, reason, false);
        }
        ids
    }

    /// 列出全部后台任务的当前快照（对应 Python `list_tasks`）。
    pub fn tasks(&self) -> Vec<MonitorTaskView> {
        let state = self.state();
        state.tasks.values().map(view_of).collect()
    }

    /// 单个后台任务的快照；不存在返回 `None`（HTTP 侧据此回 404）。
    pub fn task(&self, monitor_id: &str) -> Option<MonitorTaskView> {
        let state = self.state();
        state.tasks.get(monitor_id).map(view_of)
    }

    /// 按游标读取增量事件：`cursor` 之后的最近 `max_events` 条，附带最新快照。
    ///
    /// 与 `poll` 的差别是这里不做输出渲染、也不抛错——未知任务回 `None`，让调用方
    /// 自己决定错误形状（HTTP 404 / SSE 收尾）。
    pub fn poll_view(
        &self,
        monitor_id: &str,
        cursor: u64,
        max_events: usize,
    ) -> Option<MonitorPollView> {
        let state = self.state();
        let task = state.tasks.get(monitor_id)?;
        let max_events = max_events.clamp(1, MAX_EVENTS_PER_POLL);
        let latest_sequence = task.next_sequence.saturating_sub(1);
        let effective_cursor = cursor.min(latest_sequence);
        let first_sequence = task
            .events
            .front()
            .map(|event| event.sequence)
            .unwrap_or(task.next_sequence);
        let events: Vec<MonitorEventView> = task
            .events
            .iter()
            .filter(|event| event.sequence > effective_cursor)
            .take(max_events)
            .map(event_view)
            .collect();
        let next_cursor = events
            .last()
            .map(|event| event.sequence)
            .unwrap_or(effective_cursor);
        Some(MonitorPollView {
            snapshot: view_of(task),
            events,
            next_cursor,
            first_available_cursor: first_sequence.saturating_sub(1),
        })
    }

    /// 等到游标之后有新事件、或任务落入终态；返回是否观测到变化。
    ///
    /// 等待期间挂在同一个条件变量上：读取线程每落一条事件、等待线程标记终态都会唤醒它，
    /// 因此 SSE 侧的长轮询不需要忙等。
    ///
    /// 界面点「立即结束」会插一条 [`Self::interrupt_wait`]，让等待按「观测到变化」返回，
    /// 从而带着当前快照收口。
    pub fn wait_for_events(&self, monitor_id: &str, cursor: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state();
        loop {
            let Some(task) = state.tasks.get(monitor_id) else {
                return true;
            };
            if task.next_sequence.saturating_sub(1) > cursor
                || task.status != Status::Running
                || state.interrupted.contains(monitor_id)
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, _) = self
                .inner
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    /// 打断某个任务上正在进行的 `wait_seconds` 长轮询：该轮 poll 立刻返回当前结果。
    ///
    /// 只是一次「提前收口」的记号，不动任务本身的状态与进程；打断标记由被唤醒的那一轮
    /// poll 自己消费（[`Self::take_interrupted`]），没人在等时也会被下一位取走并忽略。
    /// 返回是否真的有等待方（供调用方判断点击要不要提示）。任务已跑完时没有等待方。
    pub fn interrupt_wait(&self, monitor_id: &str) -> bool {
        let mut state = self.state();
        let Some(task) = state.tasks.get(monitor_id) else {
            return false;
        };
        if task.status != Status::Running {
            return false;
        }
        state.interrupted.insert(monitor_id.to_string());
        drop(state);
        self.inner.wake.notify_all();
        true
    }

    /// 取走并清除打断标记：由被唤醒的那轮 poll 消费，避免影响下一轮长轮询。
    pub fn take_interrupted(&self, monitor_id: &str) -> bool {
        self.state().interrupted.remove(monitor_id)
    }

    fn start(
        &self,
        arguments: &Map<String, Value>,
        cancel: &CancelToken,
    ) -> Result<CommandOutcome, ToolError> {
        if arguments.contains_key("unsandboxed") {
            return Err(ToolError::new(
                "后台命令不支持参数 unsandboxed：模型不能自行请求跳出沙盒执行。",
            ));
        }
        let command = optional_text(arguments, "command");
        if command.is_empty() {
            return Err(ToolError::new("启动监控时 command 不能为空。"));
        }
        let requested = optional_text(arguments, "shell").to_lowercase();
        let shell_text = if requested.is_empty() {
            "powershell".to_string()
        } else {
            requested
        };
        let shell = match shell_text.as_str() {
            "bash" => Shell::Bash,
            "powershell" => Shell::PowerShell,
            _ => return Err(ToolError::new("shell 仅支持 bash 或 powershell。")),
        };

        let sandbox = self.sandbox();
        let mut host_approved = false;
        if let Some(sandbox) = &sandbox {
            let gate = crate::sandbox::gate::IsolationGate::new(sandbox.clone());
            if gate.isolates() {
                if let Some(reason) = sandbox.escape_reason_for_command(&command) {
                    let request = crate::sandbox::escape::EscapeRequest::new(
                        reason,
                        format!("monitor / {shell_text}"),
                        &command,
                        "",
                    );
                    let decision = sandbox
                        .escape()
                        .authorize_request_cancellable(&request, || {
                            cancel.is_cancelled() || self.state().closed
                        });
                    if !decision.is_approved() {
                        return Err(ToolError::coded(
                            format!(
                                "未获沙盒外执行授权（{}），后台命令未启动。",
                                decision.reason()
                            ),
                            "SANDBOX_ESCAPE_DENIED",
                            false,
                        ));
                    }
                    host_approved = true;
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(ToolError::new(CANCEL_REASON));
        }
        let scope = self.reserve_slot()?;
        let plan = match sandbox {
            Some(_) if host_approved => Some(crate::sandbox::gate::Plan::Host),
            Some(sandbox) => {
                let gate = crate::sandbox::gate::IsolationGate::new(sandbox);
                match gate.plan() {
                    Ok(plan) => Some(plan),
                    Err(error) => {
                        // 沙盒准备失败时不放行到宿主身份：能跑但没隔离比跑不了更危险。
                        self.release_slot();
                        return Err(ToolError::coded(
                            format!("沙盒无法启用，后台命令未执行：{error}"),
                            "SANDBOX_UNAVAILABLE",
                            false,
                        ));
                    }
                }
            }
            None => None,
        };
        let isolated = plan.as_ref().is_some_and(|plan| plan.is_isolated());
        let invocation = match plan.as_ref() {
            #[cfg(windows)]
            Some(crate::sandbox::gate::Plan::Isolated(isolation)) => invocation_for_isolation(
                &command,
                shell,
                &|name| std::env::var(name).ok(),
                isolation,
            ),
            _ => invocation_for(&command, shell, &|name| std::env::var(name).ok(), false),
        };
        let invocation = match invocation {
            Ok(invocation) => invocation,
            Err(error) => {
                self.release_slot();
                return Err(error);
            }
        };
        // 两条派生路径：宿主身份用 `std::process::Child`，容器身份用 `SandboxChild`。
        // 输出统一装箱成 `Read`：两条路径的读端类型不同，而 `spawn_reader` 只需要能读。
        type Piped = Option<Box<dyn Read + Send>>;
        #[cfg(windows)]
        let spawned: std::io::Result<(Running, Piped, Piped, Option<Terminator>)> =
            match plan.as_ref() {
                #[cfg(windows)]
                Some(crate::sandbox::gate::Plan::Isolated(isolation)) => {
                    isolation.spawn_streamed(&invocation.args).map(|streamed| {
                        let crate::sandbox::Streamed {
                            child,
                            stdout,
                            stderr,
                            terminator,
                        } = streamed;
                        (
                            Running::Sandbox(child),
                            Some(Box::new(stdout) as Box<dyn Read + Send>),
                            Some(Box::new(stderr) as Box<dyn Read + Send>),
                            Some(terminator),
                        )
                    })
                }
                _ => spawn_background(&self.inner.root, &invocation.args).map(|mut child| {
                    let stdout = child
                        .stdout
                        .take()
                        .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
                    let stderr = child
                        .stderr
                        .take()
                        .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
                    (Running::Host(child), stdout, stderr, None)
                }),
            };
        #[cfg(not(windows))]
        let spawned: std::io::Result<(Running, Piped, Piped)> = match plan.as_ref() {
            #[cfg(target_os = "linux")]
            Some(crate::sandbox::gate::Plan::Landlock(isolation)) => spawn_background_with_policy(
                &self.inner.root,
                &isolation.wrap(&invocation.args),
                Some(isolation.policy_text()),
                // 与同步路径同一份环境处理：清宿主代理、注入本机代理。
                |command| isolation.apply_environment(command),
            ),
            _ => spawn_background(&self.inner.root, &invocation.args),
        }
        .map(|mut child| {
            let stdout = child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
            let stderr = child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>);
            (Running::Host(child), stdout, stderr)
        });
        #[cfg(windows)]
        let (mut running, stdout, stderr, terminator) = match spawned {
            Ok(value) => value,
            Err(error) => {
                self.release_slot();
                return Err(ToolError::new(format!("后台命令启动失败：{error}")));
            }
        };
        #[cfg(not(windows))]
        let (mut running, stdout, stderr) = match spawned {
            Ok(value) => value,
            Err(error) => {
                self.release_slot();
                return Err(ToolError::new(format!("后台命令启动失败：{error}")));
            }
        };

        // 与 Python `_assign_process_to_kill_on_close_job` 一致：后台进程树纳入
        // kill-on-close Job，宿主退出（含崩溃）时由操作系统递归回收；拿不到 Job
        // （例如当前进程已在不可嵌套的 Job 里）时退回按 PID / 进程组回收。
        // 沙盒路径不用这里：它自己的 Job 已由 `Isolation` 建好并纳入。
        let job = match &running {
            Running::Host(child) => KillOnCloseJob::assign(child),
            #[cfg(windows)]
            Running::Sandbox(_) => None,
        };
        let pid = running.pid();
        let monitor_id = self.next_id(&command, pid);

        {
            let mut state = self.state();
            state.pending_starts -= 1;
            if state.closed {
                // 进程在 close 与 spawn 之间启动时必须立即回收，不能变成孤儿。
                drop(state);
                running.terminate(job);
                return Err(ToolError::new("Agent 已关闭，后台任务已终止。"));
            }
            let buffer_limit = state.buffer_limit;
            let mut task = Task {
                monitor_id: monitor_id.clone(),
                command: command.clone(),
                shell: shell_text.clone(),
                pid,
                status: Status::Running,
                exit_code: None,
                stop_requested: false,
                started_at: SystemTime::now(),
                scope,
                events: VecDeque::new(),
                next_sequence: 1,
                dropped_events: 0,
                job,
                #[cfg(windows)]
                terminator,
                isolated,
            };
            record_event(
                &mut task,
                "system",
                &format!(
                    "已启动，shell={shell_text}{}。",
                    if isolated {
                        "，[sandbox:appcontainer]"
                    } else {
                        ""
                    }
                ),
                buffer_limit,
            );
            state.tasks.insert(monitor_id.clone(), task);
        }

        let mut readers = 0;
        let (done_sender, done_receiver) = mpsc::channel();
        if let Some(pipe) = stdout {
            spawn_reader(
                Arc::clone(&self.inner),
                monitor_id.clone(),
                "stdout",
                pipe,
                done_sender.clone(),
            );
            readers += 1;
        }
        if let Some(pipe) = stderr {
            spawn_reader(
                Arc::clone(&self.inner),
                monitor_id.clone(),
                "stderr",
                pipe,
                done_sender.clone(),
            );
            readers += 1;
        }
        drop(done_sender);
        self.spawn_waiter(monitor_id.clone(), running, done_receiver, readers);

        Ok(CommandOutcome {
            ok: true,
            output: format!(
                "已启动后台任务：{monitor_id}\nShell：{shell_text}\n状态：running\n下一游标：0\n\
                 使用 monitor action=poll、monitor_id={monitor_id}、cursor=0 读取增量日志；\
                 使用 action=stop 停止任务。"
            ),
        })
    }

    fn poll(&self, arguments: &Map<String, Value>) -> Result<CommandOutcome, ToolError> {
        let monitor_id = self.task_id(arguments)?;
        let cursor = limited_int(arguments, "cursor", 0, 0, 2_000_000_000);
        let max_events = limited_int(arguments, "max_events", 100, 1, MAX_EVENTS_PER_POLL as i64);
        // 等待是可选的长轮询：先等到「有新事件或任务终态」，再读一次，因此最多只多花
        // 一轮读取的时间。0 表示立即返回，与不传该参数同义。
        let wait_seconds = limited_int(arguments, "wait_seconds", 0, 0, MAX_TOOL_TIMEOUT_SECONDS);
        let mut waited = false;
        let mut interrupted = false;
        if wait_seconds > 0 {
            // 上一轮残留的记号不能吃掉本轮的等待：开等之前先清干净。
            self.take_interrupted(&monitor_id);
            waited = !self.wait_for_events(
                &monitor_id,
                cursor.max(0) as u64,
                Duration::from_secs(wait_seconds as u64),
            );
            // 界面点「立即结束」：这一轮不再等满，带着当前结果返回。
            interrupted = self.take_interrupted(&monitor_id);
        }
        let result = self.poll_events(&monitor_id, cursor, max_events)?;
        let snapshot = &result.snapshot;

        let mut lines = vec![
            format!("后台任务：{}", snapshot.monitor_id),
            format!("状态：{}", snapshot.status),
            format!("下一游标：{}", result.next_cursor),
        ];
        if let Some(exit_code) = snapshot.exit_code {
            lines.push(format!("退出码：{exit_code}"));
        }
        if interrupted {
            lines.push("等待：已被界面中断，返回当前结果。".to_string());
        } else if waited && result.events.is_empty() {
            lines.push(format!("等待：已等待 {wait_seconds} 秒，期间无新增输出。"));
        }
        if (cursor.max(0) as u64) < result.first_available_cursor && snapshot.dropped_events > 0 {
            lines.push(format!(
                "提示：早期 {} 条事件已从内存缓冲清理。",
                snapshot.dropped_events
            ));
        }
        if result.events.is_empty() {
            lines.push("事件：暂无新增输出。".to_string());
        } else {
            lines.push("事件：".to_string());
            lines.extend(result.events.iter().map(format_event));
        }

        Ok(CommandOutcome {
            ok: snapshot.status != Status::Failed.as_str(),
            output: lines.join("\n"),
        })
    }

    fn stop(&self, arguments: &Map<String, Value>) -> Result<CommandOutcome, ToolError> {
        let monitor_id = self.task_id(arguments)?;
        self.stop_task(&monitor_id, "收到停止请求，正在终止后台任务。", true)?;
        let stop_arguments = Map::from_iter([
            ("monitor_id".to_string(), Value::from(monitor_id)),
            ("cursor".to_string(), Value::from(0)),
            ("max_events".to_string(), Value::from(20)),
        ]);
        self.poll(&stop_arguments)
    }

    fn list(&self) -> CommandOutcome {
        let rows: Vec<(MonitorSnapshot, bool)> = {
            let state = self.state();
            state
                .tasks
                .values()
                .map(|task| (snapshot_of(task), task.isolated))
                .collect()
        };
        if rows.is_empty() {
            return CommandOutcome {
                ok: true,
                output: "当前没有后台任务。".to_string(),
            };
        }
        let mut lines = vec!["后台任务：".to_string()];
        for (row, isolated) in rows {
            let suffix = match row.exit_code {
                Some(exit_code) => format!("，退出码：{exit_code}"),
                None => String::new(),
            };
            // 在沙盒里跑的后台任务要能一眼看出来，否则它与宿主任务无从区分。
            let isolation = if isolated {
                "，[sandbox:appcontainer]"
            } else {
                ""
            };
            lines.push(format!(
                "- {}：{}，shell={}，当前游标：{}{suffix}{isolation}",
                row.monitor_id, row.status, row.shell, row.next_cursor
            ));
        }
        CommandOutcome {
            ok: true,
            output: lines.join("\n"),
        }
    }

    fn poll_events(
        &self,
        monitor_id: &str,
        cursor: i64,
        max_events: i64,
    ) -> Result<MonitorPollResult, ToolError> {
        let normalized_cursor = cursor.max(0) as u64;
        let normalized_max = max_events.max(1).min(MAX_EVENTS_PER_POLL as i64) as usize;
        let state = self.state();
        let task = state
            .tasks
            .get(monitor_id)
            .ok_or_else(|| not_found(monitor_id))?;
        let latest_sequence = task.next_sequence.saturating_sub(1);
        let effective_cursor = normalized_cursor.min(latest_sequence);
        let first_sequence = task
            .events
            .front()
            .map(|event| event.sequence)
            .unwrap_or(task.next_sequence);
        let events: Vec<MonitorEvent> = task
            .events
            .iter()
            .filter(|event| event.sequence > effective_cursor)
            .take(normalized_max)
            .cloned()
            .collect();
        let next_cursor = events
            .last()
            .map(|event| event.sequence)
            .unwrap_or(effective_cursor);
        Ok(MonitorPollResult {
            snapshot: snapshot_of(task),
            events,
            next_cursor,
            first_available_cursor: first_sequence.saturating_sub(1),
        })
    }

    fn task_id(&self, arguments: &Map<String, Value>) -> Result<String, ToolError> {
        let monitor_id = optional_text(arguments, "monitor_id");
        if monitor_id.is_empty() {
            return Err(ToolError::new("monitor_id 不能为空。"));
        }
        let state = self.state();
        if !state.tasks.contains_key(&monitor_id) {
            return Err(not_found(&monitor_id));
        }
        Ok(monitor_id)
    }

    /// 置位停止请求并回收进程树；`wait` 为真时等到任务落入终态。
    fn stop_task(&self, monitor_id: &str, reason: &str, wait: bool) -> Result<(), ToolError> {
        let mut state = self.state();
        let buffer_limit = state.buffer_limit;
        let task = state
            .tasks
            .get_mut(monitor_id)
            .ok_or_else(|| not_found(monitor_id))?;
        if task.status != Status::Running {
            return Ok(());
        }
        task.stop_requested = true;
        record_event(task, "system", reason, buffer_limit);
        let pid = task.pid;
        // 取出 Job 句柄：停止后句柄归还调用点关闭，终态路径不再重复处理。
        let job = task.job.take();
        // 沙盒任务：进程已在 `Isolation` 的 Job 里，用复制出的句柄终止。
        #[cfg(windows)]
        let terminator = task.terminator.take();
        drop(state);

        match job {
            // 纳入了 Job：关闭句柄即递归终止整棵进程树（与 Python `_stop_task` 取出
            // job_handle 交给 `terminate_process_tree` 同义）。
            Some(job) => job.close(),
            // 未纳入 Job：退回按 PID（Unix 下按进程组）回收。
            None => {
                #[cfg(windows)]
                match terminator {
                    Some(terminator) => terminator.kill(),
                    None => kill_process_tree_by_pid(pid),
                }
                #[cfg(not(windows))]
                kill_process_tree_by_pid(pid);
            }
        }
        if !wait {
            return Ok(());
        }
        self.wait_for_terminal(monitor_id)
    }

    fn wait_for_terminal(&self, monitor_id: &str) -> Result<(), ToolError> {
        let deadline = Instant::now() + STOP_TIMEOUT;
        let mut state = self.state();
        loop {
            let running = state
                .tasks
                .get(monitor_id)
                .map(|task| task.status == Status::Running)
                .unwrap_or(false);
            if !running {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ToolError::new(format!(
                    "后台任务未能在 {} 秒内停止：{monitor_id}",
                    STOP_TIMEOUT.as_secs()
                )));
            }
            let (guard, _) = self
                .inner
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
    }

    fn spawn_waiter(
        &self,
        monitor_id: String,
        mut child: Running,
        done: mpsc::Receiver<()>,
        readers: usize,
    ) {
        let inner = Arc::clone(&self.inner);
        thread::spawn(move || {
            let exit_code = child.wait();
            // 先等读取线程收尾，终态事件才不会插到尚未落缓冲的输出前面；孤儿进程持有
            // 管道写端时最多等 5 秒，与 Python 的 `reader.join(timeout=5)` 一致。
            let deadline = Instant::now() + READER_JOIN_TIMEOUT;
            for _ in 0..readers {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || done.recv_timeout(remaining).is_err() {
                    break;
                }
            }
            inner.finish(&monitor_id, exit_code);
        });
    }

    fn reserve_slot(&self) -> Result<Option<String>, ToolError> {
        let mut state = self.state();
        if state.closed {
            return Err(ToolError::new("Agent 已关闭，不能启动新的后台任务。"));
        }
        let active = state
            .tasks
            .values()
            .filter(|task| task.status == Status::Running)
            .count();
        if active + state.pending_starts >= state.active_limit {
            return Err(ToolError::new(format!(
                "同时运行的后台任务最多为 {} 个，请先停止不需要的任务。",
                state.active_limit
            )));
        }
        state.pending_starts += 1;
        Ok(state.scope.clone())
    }

    fn release_slot(&self) {
        let mut state = self.state();
        state.pending_starts = state.pending_starts.saturating_sub(1);
    }

    fn next_id(&self, command: &str, pid: u32) -> String {
        let mut state = self.state();
        state.counter += 1;
        let counter = state.counter;
        drop(state);
        let mut hasher = Sha256::new();
        hasher.update(pid.to_le_bytes());
        hasher.update(counter.to_le_bytes());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        hasher.update(nanos.to_le_bytes());
        hasher.update(command.as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        format!("monitor-{}", &digest[..12])
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Inner {
    fn record(&self, monitor_id: &str, stream: &str, text: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let buffer_limit = state.buffer_limit;
        let event_chars = state.event_chars;
        let Some(task) = state.tasks.get_mut(monitor_id) else {
            return;
        };
        for chunk in split_event(text, event_chars) {
            record_event(task, stream, &chunk, buffer_limit);
        }
        drop(state);
        self.wake.notify_all();
    }

    fn finish(&self, monitor_id: &str, exit_code: i32) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let buffer_limit = state.buffer_limit;
        let Some(task) = state.tasks.get_mut(monitor_id) else {
            return;
        };
        task.exit_code = Some(exit_code);
        let (status, message) = if task.stop_requested {
            (
                Status::Stopped,
                format!("任务已停止，退出码：{exit_code}。"),
            )
        } else if exit_code == 0 {
            (Status::Completed, "任务已完成，退出码：0。".to_string())
        } else {
            (Status::Failed, format!("任务失败，退出码：{exit_code}。"))
        };
        task.status = status;
        record_event(task, "system", &message, buffer_limit);
        // 任务已到终态：释放 Job 句柄（与 Python `_wait_for_exit` 里的
        // `_close_windows_handle(job_handle)` 一致）。进程已退出，关闭句柄无副作用。
        task.job = None;
        // 沙盒任务的终止句柄同理：进程已退出，留着只是白占一个句柄。
        #[cfg(windows)]
        {
            task.terminator = None;
        }
        drop(state);
        self.wake.notify_all();
    }
}

fn spawn_background(root: &Path, args: &[String]) -> std::io::Result<Child> {
    spawn_background_with_policy(root, args, None, |_| {})
}

/// 拉一个后台子进程；`policy` 非空时把 stdin 变成管道，供沙盒 launcher 读策略。
///
/// 不能无条件 `Stdio::piped()`：后台命令的 stdin 必须断开（否则命令可能等输入），
/// 只有 launcher 这一条路径需要一个短命的、马上关闭的写端。
///
/// `configure` 让调用方补上平台特有的环境（Linux 沙盒的代理注入），
/// 免得这个函数自己知道沙盒的存在。
fn spawn_background_with_policy(
    root: &Path,
    args: &[String],
    policy: Option<&str>,
    configure: impl FnOnce(&mut Command),
) -> std::io::Result<Child> {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .current_dir(root)
        .stdin(if policy.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 先让沙盒清空/重建环境，再落固定 UTF-8 变量，避免被 `env_clear` 清掉。
    configure(&mut command);
    command
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("PYTHONIOENCODING", "utf-8");
    // 后台任务自成进程组：停止 / 取消时按组回收，`bash -c '… & …'` 拉起的
    // 后代也一起被终止（Windows 下由 Job Object 递归回收）。
    configure_process_group(&mut command);
    let mut child = command.spawn()?;
    if let (Some(text), Some(mut stdin)) = (policy, child.stdin.take()) {
        use std::io::Write;
        let _ = stdin.write_all(text.as_bytes());
        let _ = stdin.flush();
    }
    Ok(child)
}

fn spawn_reader<R: Read + Send + 'static>(
    inner: Arc<Inner>,
    monitor_id: String,
    stream: &'static str,
    pipe: R,
    done: mpsc::Sender<()>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let mut line = String::from_utf8_lossy(&buffer).to_string();
                    while line.ends_with('\n') || line.ends_with('\r') {
                        line.pop();
                    }
                    inner.record(&monitor_id, stream, &line);
                }
            }
        }
        let _ = done.send(());
    })
}

/// 单条事件的超长文本按字符切块（Python 按字符串下标切片，等价于按码点）。
fn split_event(text: &str, event_chars: usize) -> Vec<String> {
    if text.chars().count() <= event_chars {
        return vec![text.to_string()];
    }
    let characters: Vec<char> = text.chars().collect();
    characters
        .chunks(event_chars)
        .map(|chunk| chunk.iter().collect())
        .collect()
}

fn record_event(task: &mut Task, stream: &str, text: &str, buffer_limit: usize) {
    task.events.push_back(MonitorEvent {
        sequence: task.next_sequence,
        created_at: SystemTime::now(),
        stream: stream.to_string(),
        text: text.to_string(),
    });
    task.next_sequence += 1;
    if task.events.len() > buffer_limit {
        task.events.pop_front();
        task.dropped_events += 1;
    }
}

fn running_ids(state: &State) -> Vec<String> {
    state
        .tasks
        .values()
        .filter(|task| task.status == Status::Running)
        .map(|task| task.monitor_id.clone())
        .collect()
}

fn snapshot_of(task: &Task) -> MonitorSnapshot {
    MonitorSnapshot {
        monitor_id: task.monitor_id.clone(),
        command: task.command.clone(),
        shell: task.shell.clone(),
        status: task.status.as_str().to_string(),
        exit_code: task.exit_code,
        started_at: task.started_at,
        next_cursor: task.next_sequence.saturating_sub(1),
        dropped_events: task.dropped_events,
    }
}

/// 内部任务 → 对外快照（时间戳换算成 epoch 秒，与 Python 的 `time.time()` 同口径）。
fn view_of(task: &Task) -> MonitorTaskView {
    MonitorTaskView {
        monitor_id: task.monitor_id.clone(),
        command: task.command.clone(),
        shell: task.shell.clone(),
        status: task.status.as_str().to_string(),
        exit_code: task.exit_code,
        started_at: epoch_seconds(task.started_at),
        next_cursor: task.next_sequence.saturating_sub(1),
        dropped_events: task.dropped_events,
    }
}

/// 内部事件 → 对外事件。
fn event_view(event: &MonitorEvent) -> MonitorEventView {
    MonitorEventView {
        sequence: event.sequence,
        created_at: epoch_seconds(event.created_at),
        stream: event.stream.clone(),
        text: event.text.clone(),
    }
}

fn epoch_seconds(stamp: SystemTime) -> f64 {
    stamp
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn format_event(event: &MonitorEvent) -> String {
    let stamp: DateTime<Local> = event.created_at.into();
    let text = if event.text.is_empty() {
        "(空行)"
    } else {
        event.text.as_str()
    };
    format!(
        "{} [{}] {}: {}",
        event.sequence,
        stamp.format("%H:%M:%S"),
        event.stream,
        text
    )
}

fn not_found(monitor_id: &str) -> ToolError {
    ToolError::new(format!("未找到后台任务：{monitor_id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("omnicrawl-tui-monitor-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时工作区");
        root
    }

    /// 本机可用的解释器与「打印一行」命令。
    fn shell() -> (&'static str, String, String) {
        if bash_available() {
            (
                "bash",
                "echo monitor-ok".to_string(),
                "sleep 30".to_string(),
            )
        } else {
            (
                "powershell",
                "Write-Output 'monitor-ok'".to_string(),
                "Start-Sleep -Seconds 30".to_string(),
            )
        }
    }

    /// 长命令优先用原生解释器：MSYS bash 起进程树是多层的，杀树与建树并发时容易留下孤儿
    /// （见 README 的已知限制），本用例只关心监控状态机，不必把这个平台噪声带进来。
    fn sleeping_shell() -> Option<(&'static str, String)> {
        if powershell_available() {
            Some(("powershell", "Start-Sleep -Seconds 30".to_string()))
        } else if bash_available() {
            Some(("bash", "sleep 30".to_string()))
        } else {
            None
        }
    }

    fn bash_available() -> bool {
        super::super::command::find_bash_executable(&|name| std::env::var(name).ok()).is_some()
    }

    fn powershell_available() -> bool {
        super::super::command::find_powershell_executable(&|name| std::env::var(name).ok())
            .is_some()
    }

    fn start(manager: &MonitorManager, shell: &str, command: &str) -> String {
        let result = manager
            .run(&args(
                json!({"action": "start", "command": command, "shell": shell}),
            ))
            .expect("启动后台任务");
        assert!(result.ok, "{}", result.output);
        result
            .output
            .lines()
            .next()
            .expect("启动输出第一行")
            .trim_start_matches("已启动后台任务：")
            .to_string()
    }

    /// 反复 poll 直到条件成立，返回最后一次输出。
    fn poll_until(
        manager: &MonitorManager,
        monitor_id: &str,
        deadline: Duration,
        ready: impl Fn(&str) -> bool,
    ) -> String {
        let limit = Instant::now() + deadline;
        loop {
            let output = manager
                .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
                .expect("轮询后台任务")
                .output;
            if ready(&output) || Instant::now() >= limit {
                return output;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn monitor_escape_checks_before_spawn_and_respects_cancellation() {
        use omnicrawl_config::features::sandbox::{SandboxConfig, SandboxMode};
        let dir = root("escape-decision");
        let manager = MonitorManager::new(dir.clone());
        let config = SandboxConfig {
            enabled: true,
            #[cfg(windows)]
            mode: SandboxMode::AppContainer,
            #[cfg(target_os = "linux")]
            mode: SandboxMode::Landlock,
            ..Default::default()
        };
        let sandbox = Arc::new(crate::sandbox::Sandbox::new(
            config,
            dir.clone(),
            dir.join("tmp"),
        ));
        manager.use_sandbox(sandbox.clone());
        let call = args(json!({"command":"cargo check", "shell":"bash"}));
        let denied = manager.run(&call).unwrap_err();
        assert_eq!(denied.code.as_deref(), Some("SANDBOX_ESCAPE_DENIED"));
        let station = sandbox.escape();
        station.set_interactive(true);
        let cancel = CancelToken::new();
        thread::scope(|scope| {
            let worker = scope.spawn(|| manager.run_cancellable(&call, &cancel));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !station.has_pending() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let pending = station.pending();
            cancel.cancel();
            assert_eq!(pending.unwrap().shell, "monitor / bash");
            assert!(worker.join().unwrap().is_err());
        });
        assert!(!station.has_pending());
        assert_eq!(manager.state().pending_starts, 0);
        assert!(manager.state().tasks.is_empty());
    }

    #[test]
    fn start_poll_and_list_walk_a_task_to_completion() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("lifecycle"));
        let monitor_id = start(&manager, shell, &quick);
        assert_eq!(monitor_id.len(), "monitor-".len() + 12, "{monitor_id}");

        let started = manager.run(&args(
            json!({"action": "start", "command": quick, "shell": shell}),
        ));
        let output = started.expect("启动").output;
        assert!(output.contains(&format!("Shell：{shell}")), "{output}");
        assert!(output.contains("状态：running"), "{output}");
        assert!(output.contains("下一游标：0"), "{output}");
        assert!(output.contains("使用 action=stop 停止任务。"), "{output}");

        let listed = manager.run(&args(json!({"action": "list"}))).expect("列表");
        assert!(
            listed.output.starts_with("后台任务：\n"),
            "{}",
            listed.output
        );
        assert!(
            listed.output.contains(&format!(
                "- {monitor_id}：running，shell={shell}，当前游标："
            )),
            "{}",
            listed.output
        );

        let events = poll_until(&manager, &monitor_id, Duration::from_secs(20), |output| {
            output.contains("任务已完成，退出码：0。")
        });
        assert!(events.contains("状态：completed"), "{events}");
        assert!(events.contains("退出码：0"), "{events}");
        assert!(events.contains("stdout: monitor-ok"), "{events}");
        assert!(events.contains("system: 已启动，shell="), "{events}");

        // 空轮询仍推进游标，且不会重复吐已消费的事件。
        let cursor = events
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");
        let again = manager
            .run(&args(
                json!({"action": "poll", "monitor_id": monitor_id, "cursor": cursor}),
            ))
            .expect("增量轮询");
        assert!(
            again.output.contains("事件：暂无新增输出。"),
            "{}",
            again.output
        );
        assert!(
            again.output.contains(&format!("下一游标：{cursor}")),
            "{}",
            again.output
        );
    }

    #[test]
    fn action_aliases_and_unknown_actions_follow_python() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("actions"));
        let monitor_id = start(&manager, shell, &quick);
        for alias in ["poll", "status", "log", "logs", "read"] {
            let result = manager
                .run(&args(json!({"action": alias, "monitor_id": monitor_id})))
                .expect("别名动作");
            assert!(
                result.output.starts_with("后台任务："),
                "{alias}: {}",
                result.output
            );
        }
        let unknown = manager
            .run(&args(json!({"action": "attach"})))
            .expect_err("未知动作要报错");
        assert_eq!(unknown.message, "action 仅支持 start、poll、stop 或 list。");
        let _ = manager.run(&args(json!({"action": "stop", "monitor_id": monitor_id})));
    }

    #[test]
    fn argument_errors_match_python_texts() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("errors"));
        let empty = manager
            .run(&args(json!({"action": "start", "command": "  "})))
            .expect_err("空命令要报错");
        assert_eq!(empty.message, "启动监控时 command 不能为空。");
        let bad_shell = manager
            .run(&args(
                json!({"action": "start", "command": quick, "shell": "cmd"}),
            ))
            .expect_err("非法 Shell 要报错");
        assert_eq!(bad_shell.message, "shell 仅支持 bash 或 powershell。");
        let missing = manager
            .run(&args(json!({"action": "poll"})))
            .expect_err("缺 monitor_id 要报错");
        assert_eq!(missing.message, "monitor_id 不能为空。");
        let unknown = manager
            .run(&args(
                json!({"action": "poll", "monitor_id": "monitor-000000000000"}),
            ))
            .expect_err("未知任务要报错");
        assert_eq!(unknown.message, "未找到后台任务：monitor-000000000000");
        let stopped_missing = manager
            .run(&args(
                json!({"action": "stop", "monitor_id": "monitor-000000000000"}),
            ))
            .expect_err("停止未知任务要报错");
        assert_eq!(
            stopped_missing.message,
            "未找到后台任务：monitor-000000000000"
        );
        let shell_used = manager
            .run(&args(
                json!({"action": "start", "command": quick, "shell": shell}),
            ))
            .expect("正常启动");
        assert!(shell_used.ok);
    }

    #[test]
    fn running_task_is_reported_and_stopped() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("stop"));
        let monitor_id = start(&manager, shell, &sleeping);
        let output = manager
            .run(&args(json!({"action": "stop", "monitor_id": monitor_id})))
            .expect("停止后台任务");
        assert!(output.ok, "{}", output.output);
        assert!(output.output.contains("状态：stopped"), "{}", output.output);
        assert!(
            output
                .output
                .contains("system: 收到停止请求，正在终止后台任务。"),
            "{}",
            output.output
        );
        assert!(
            output.output.contains("任务已停止，退出码："),
            "{}",
            output.output
        );
        // 失败任务才让 poll 返回 ok=false：停止过的任务是 stopped，不是 failed。
        let after = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("复读");
        assert!(after.ok, "{}", after.output);

        let empty = manager
            .run(&args(json!({"action": "stop", "monitor_id": monitor_id})))
            .expect("重复停止是幂等的");
        assert!(empty.ok, "{}", empty.output);
    }

    #[test]
    fn long_lines_are_chunked_by_event_limit() {
        let (shell, _, _) = shell();
        // 纯解释器内建：不起额外进程，避免把进程启动时间吃进事件的断言里。
        let command = if shell == "bash" {
            "printf 'x%.0s' {1..5000}; echo"
        } else {
            "'x' * 5000"
        };
        let manager = MonitorManager::with_limits(root("chunks"), 4, 100, 4_000);
        let monitor_id = start(&manager, shell, command);
        let output = poll_until(&manager, &monitor_id, Duration::from_secs(30), |output| {
            output.contains("任务已完成")
        });
        let chunks: Vec<&str> = output
            .lines()
            .filter(|line| line.contains("stdout: "))
            .collect();
        assert_eq!(chunks.len(), 2, "{output}");
        assert!(
            chunks[0].ends_with(&"x".repeat(4_000)),
            "首块应满 4000 字符"
        );
        assert!(
            chunks[1].ends_with(&"x".repeat(1_000)),
            "尾块应是余下的 1000 字符"
        );
    }

    #[test]
    fn ring_buffer_drops_oldest_events_and_reports_them() {
        let (shell, _, _) = shell();
        let command = if shell == "bash" {
            "for i in 1 2 3 4 5 6 7 8; do echo line-$i; done".to_string()
        } else {
            "1..8 | ForEach-Object { Write-Output \"line-$_\" }".to_string()
        };
        let manager = MonitorManager::with_limits(root("ring"), 4, 5, 4_000);
        let monitor_id = start(&manager, shell, &command);
        let output = poll_until(&manager, &monitor_id, Duration::from_secs(30), |output| {
            output.contains("任务已完成")
        });
        assert!(output.contains("提示：早期 "), "{output}");
        let dropped = output
            .lines()
            .find_map(|line| line.strip_prefix("提示：早期 "))
            .and_then(|text| text.split(' ').next())
            .and_then(|value| value.parse::<u64>().ok())
            .expect("提示里带条数");
        assert!(dropped >= 3, "{output}");
    }

    #[test]
    fn active_limit_rejects_one_task_too_many() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::with_limits(root("full"), 1, 100, 4_000);
        let first = start(&manager, shell, &sleeping);
        let rejected = manager
            .run(&args(
                json!({"action": "start", "command": sleeping, "shell": shell}),
            ))
            .expect_err("超出并发上限要报错");
        assert_eq!(
            rejected.message,
            "同时运行的后台任务最多为 1 个，请先停止不需要的任务。"
        );
        assert!(
            manager
                .run(&args(json!({"action": "stop", "monitor_id": first})))
                .expect("停止首个任务")
                .ok
        );
    }

    #[test]
    fn close_stops_tasks_and_refuses_new_starts() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("close"));
        let monitor_id = start(&manager, shell, &sleeping);
        manager.close();
        let refused = manager
            .run(&args(
                json!({"action": "start", "command": sleeping, "shell": shell}),
            ))
            .expect_err("关闭后不能再启动");
        assert_eq!(refused.message, "Agent 已关闭，不能启动新的后台任务。");
        // 关闭会等待终态；这里的轮询再兜一层，避免机器繁忙时的回收延迟把断言变成竞态。
        let state = poll_until(&manager, &monitor_id, Duration::from_secs(20), |output| {
            output.contains("状态：stopped")
        });
        assert!(state.contains("状态：stopped"), "{state}");
        assert!(
            state.contains("system: Agent 已关闭，已停止后台任务。"),
            "{state}"
        );
    }

    #[test]
    fn canceling_a_turn_stops_only_its_own_tasks() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("scope"));
        manager.set_scope(Some("turn-1".to_string()));
        let first = start(&manager, shell, &sleeping);
        manager.set_scope(Some("turn-2".to_string()));
        let second = start(&manager, shell, &sleeping);

        let stopped = manager.stop_scope("turn-1", CANCEL_REASON);
        assert_eq!(stopped, vec![first.clone()]);
        // 取消路径不等终态（不阻塞界面），这里轮询到回收完成再断言。
        let first_state = poll_until(&manager, &first, Duration::from_secs(20), |output| {
            output.contains("状态：stopped")
        });
        assert!(first_state.contains("状态：stopped"), "{first_state}");
        assert!(
            first_state.contains(&format!("system: {CANCEL_REASON}")),
            "{first_state}"
        );
        let second_state = manager
            .run(&args(json!({"action": "list"})))
            .expect("列表")
            .output;
        assert!(
            second_state.contains(&format!("- {second}：running")),
            "{second_state}"
        );
        assert!(
            manager
                .run(&args(json!({"action": "stop", "monitor_id": second})))
                .expect("停止第二个任务")
                .ok
        );
    }

    #[test]
    fn poll_wait_seconds_returns_early_on_new_output() {
        let (shell, _, sleeping) = shell();
        let manager = MonitorManager::new(root("wait-early"));
        // 先输出一行再长时间挂住：新事件落地时等待必须立刻结束，而不是睡满超时。
        let command = if shell == "bash" {
            format!("echo wait-ok; {sleeping}")
        } else {
            "Write-Output 'wait-ok'; Start-Sleep -Seconds 30".to_string()
        };
        let monitor_id = start(&manager, shell, &command);
        // 启动事件本身就是「新事件」：先把它消费掉，之后的游标才真正需要等 stdout。
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("首次轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");
        let begun = Instant::now();
        let output = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 30,
            })))
            .expect("长轮询")
            .output;
        let elapsed = begun.elapsed();
        assert!(output.contains("stdout: wait-ok"), "{output}");
        assert!(
            elapsed < Duration::from_secs(20),
            "有新输出应当提前返回，实际等待 {elapsed:?}"
        );
        // 提前返回意味着没有等满，不得给出「等满但无输出」的提示。
        assert!(!output.contains("等待：已等待"), "{output}");
        let _ = manager.run(&args(json!({"action": "stop", "monitor_id": monitor_id})));
    }

    #[test]
    fn consecutive_polls_honour_each_call_s_own_wait_seconds() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("wait-each-call"));
        let monitor_id = start(&manager, shell, &sleeping);
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("首次轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");

        // 第一轮等 1 秒。
        let begun = Instant::now();
        let first = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 1,
            })))
            .expect("第一轮长轮询")
            .output;
        let first_elapsed = begun.elapsed();
        assert!(
            first.contains("等待：已等待 1 秒，期间无新增输出。"),
            "{first}"
        );

        // 第二轮只等 0 秒：必须立刻返回，不能沿用上一轮的时长。
        let begun = Instant::now();
        let second = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 0,
            })))
            .expect("第二轮轮询")
            .output;
        let second_elapsed = begun.elapsed();
        assert!(
            second_elapsed < first_elapsed,
            "第二轮 wait_seconds=0 应当比第一轮快，实际 first={first_elapsed:?} second={second_elapsed:?}"
        );
        assert!(
            !second.contains("等待：已等待 0 秒"),
            "wait_seconds=0 不该报等待：{second}"
        );

        // 第三轮等 2 秒：时长必须按本次给的 2 秒算。
        let begun = Instant::now();
        let third = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 2,
            })))
            .expect("第三轮长轮询")
            .output;
        let third_elapsed = begun.elapsed();
        assert!(
            third.contains("等待：已等待 2 秒，期间无新增输出。"),
            "第三轮应当按 2 秒计：{third}"
        );
        assert!(
            third_elapsed >= Duration::from_secs(2),
            "第三轮应当等满 2 秒，实际 {third_elapsed:?}"
        );
        let _ = manager.run(&args(json!({"action": "stop", "monitor_id": monitor_id})));
    }

    #[test]
    fn poll_wait_seconds_falls_back_to_deadline_without_output() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("wait-deadline"));
        let monitor_id = start(&manager, shell, &sleeping);
        // 先把启动事件消费掉，之后的游标上确实没有新事件可等。
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("首次轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");
        let begun = Instant::now();
        let output = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 1,
            })))
            .expect("长轮询")
            .output;
        let elapsed = begun.elapsed();
        assert!(
            elapsed >= Duration::from_secs(1),
            "应当等满，实际 {elapsed:?}"
        );
        assert!(
            output.contains("等待：已等待 1 秒，期间无新增输出。"),
            "{output}"
        );
        assert!(output.contains("状态：running"), "{output}");
        let _ = manager.run(&args(json!({"action": "stop", "monitor_id": monitor_id})));
    }

    #[test]
    fn poll_wait_seconds_returns_immediately_on_terminal_state() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("wait-terminal"));
        let monitor_id = start(&manager, shell, &quick);
        // 任务落终态后等待条件立刻成立：即便 wait_seconds 很大也不该真的等下去。
        poll_until(&manager, &monitor_id, Duration::from_secs(20), |output| {
            output.contains("任务已完成")
        });
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");
        let begun = Instant::now();
        let output = manager
            .run(&args(json!({
                "action": "poll",
                "monitor_id": monitor_id,
                "cursor": cursor,
                "wait_seconds": 30,
            })))
            .expect("长轮询")
            .output;
        let elapsed = begun.elapsed();
        assert!(output.contains("状态：completed"), "{output}");
        assert!(
            elapsed < Duration::from_secs(5),
            "终态应当立即返回，实际等待 {elapsed:?}"
        );
    }

    #[test]
    fn interrupt_wait_wakes_a_long_poll_early() {
        let Some((shell, sleeping)) = sleeping_shell() else {
            eprintln!("跳过：本机既没有 Git Bash 也没有 PowerShell");
            return;
        };
        let manager = MonitorManager::new(root("wait-interrupt"));
        let monitor_id = start(&manager, shell, &sleeping);
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("首次轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");

        let begun = Instant::now();
        let waiter = {
            let manager = manager.clone();
            let monitor_id = monitor_id.clone();
            thread::spawn(move || {
                manager
                    .run(&args(json!({
                        "action": "poll",
                        "monitor_id": monitor_id,
                        "cursor": cursor,
                        "wait_seconds": 30,
                    })))
                    .expect("长轮询")
                    .output
            })
        };
        // 让等待方先真的进入等待，否则打断记号会在它开等之前被清掉。
        thread::sleep(Duration::from_millis(200));
        assert!(
            manager.interrupt_wait(&monitor_id),
            "运行中的任务要能被标记打断"
        );
        let output = waiter.join().expect("等待线程结束");
        let elapsed = begun.elapsed();
        assert!(
            elapsed < Duration::from_secs(20),
            "打断后应当提前返回，实际等待 {elapsed:?}"
        );
        assert!(
            output.contains("等待：已被界面中断，返回当前结果。"),
            "{output}"
        );
        assert!(output.contains("状态：running"), "{output}");
        // 打断只是提前收口：任务本身仍在跑，没有被顺带停掉。
        let listed = manager
            .run(&args(json!({"action": "list"})))
            .expect("列表")
            .output;
        assert!(
            listed.contains(&format!("- {monitor_id}：running")),
            "{listed}"
        );
        let _ = manager.run(&args(json!({"action": "stop", "monitor_id": monitor_id})));
    }

    #[test]
    fn interrupt_wait_refuses_finished_tasks() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("wait-interrupt-done"));
        let monitor_id = start(&manager, shell, &quick);
        poll_until(&manager, &monitor_id, Duration::from_secs(20), |output| {
            output.contains("任务已完成")
        });
        assert!(
            !manager.interrupt_wait(&monitor_id),
            "已落终态的任务没有等待方，不该报「已打断」"
        );
        // 记号一旦被取走就没了：连续两次取只成功一次。
        assert!(manager.interrupt_wait(&monitor_id) == false);
    }

    #[test]
    fn poll_wait_seconds_is_clamped_and_optional() {
        let (shell, quick, _) = shell();
        let manager = MonitorManager::new(root("wait-clamp"));
        let monitor_id = start(&manager, shell, &quick);
        poll_until(&manager, &monitor_id, Duration::from_secs(20), |output| {
            output.contains("任务已完成")
        });
        let cursor = manager
            .run(&args(json!({"action": "poll", "monitor_id": monitor_id})))
            .expect("轮询")
            .output
            .lines()
            .find_map(|line| line.strip_prefix("下一游标："))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .expect("输出里有下一游标");
        // 负数与非法值回落默认 0（立即返回），不会变成无限等待。
        for value in [Value::from(-5), Value::from("abc"), Value::from(true)] {
            let begun = Instant::now();
            let output = manager
                .run(&args(json!({
                    "action": "poll",
                    "monitor_id": monitor_id,
                    "cursor": cursor,
                    "wait_seconds": value,
                })))
                .expect("轮询")
                .output;
            assert!(
                begun.elapsed() < Duration::from_secs(2),
                "{value} 不该产生等待"
            );
            assert!(output.starts_with("后台任务："), "{output}");
        }
    }
}
