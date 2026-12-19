//! 「跳出沙盒」授权站。
//!
//! 沙盒真隔离下，代码会在执行前识别可能需要访问边界外资源的命令（显式越界路径、
//! 需要外部工具链/缓存的编译构建命令等），再向用户申请宿主执行授权。模型不能自行通过
//! 参数请求跳出沙盒，也不能在隔离失败、报错或输出异常后自动转到宿主或隐式重跑。
//!
//! 授权分三种：允许一次、总是允许、不允许。总是允许只在**当前工作区、当前会话、同一
//! Shell、精确命令（含完整 diagnostic_command 组合）**范围内生效；切换会话或界面撤销时
//! 清理。没有界面接管、拒绝、超时、撤销/取消都按失败关闭处理。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 没显式给超时时的兜底：与网络审批一致，一分钟。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 界面上展示的命令摘要上限（字符数）。只用于展示，绝不作为授权缓存键。
pub const COMMAND_PREVIEW_CHARS: usize = 160;
/// 带取消检查的等待按这个间隔醒来复查一次，保证取消能及时返回。
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 一次跳出沙盒授权请求的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeOutcome {
    /// 用户批准（允许一次或命中本会话的总是允许）。
    Approved,
    /// 用户明确拒绝。
    Denied,
    /// 等待超过超时时间无人回答。
    TimedOut,
    /// 当前没有界面接管（`interactive == false`）。
    NoInterface,
    /// 请求被 `cancel_all()` / `set_interactive(false)` 撤销。
    Cancelled,
}

impl EscapeOutcome {
    pub fn is_approved(self) -> bool {
        matches!(self, Self::Approved)
    }

    /// 中文原因描述，用于工具错误回执。
    pub fn reason(self) -> &'static str {
        match self {
            Self::Approved => "用户已批准",
            Self::Denied => "用户拒绝",
            Self::TimedOut => "等待审批超时",
            Self::NoInterface => "当前没有可用的审批界面",
            Self::Cancelled => "审批请求已被界面撤销",
        }
    }
}

/// 界面对一条跳出沙盒请求的选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeDecision {
    /// 只允许当前这一次调用。
    AllowOnce,
    /// 本工作区、当前会话、同 Shell、精确命令组合后续自动允许。
    AlwaysAllow,
    /// 不允许。
    Deny,
}

impl EscapeDecision {
    pub fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "允许一次",
            Self::AlwaysAllow => "总是允许",
            Self::Deny => "不允许",
        }
    }
}

/// 一条跳出沙盒授权请求的完整内容。
///
/// `command` / `diagnostic_command` 保存原始完整命令，不截断；界面展示可另行缩放，
/// 但总是允许的缓存键必须由这两个完整字符串、Shell、工作区与会话共同组成。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscapeRequest {
    /// 为什么判定该命令可能需要宿主执行（展示给用户）。
    pub reason: String,
    /// Shell 名（`bash` / `powershell`）。
    pub shell: String,
    /// 主命令完整文本。
    pub command: String,
    /// 诊断命令完整文本；没有则为空串。
    pub diagnostic_command: String,
}

impl EscapeRequest {
    pub fn new(
        reason: impl Into<String>,
        shell: impl Into<String>,
        command: impl Into<String>,
        diagnostic_command: impl Into<String>,
    ) -> Self {
        Self {
            reason: reason.into(),
            shell: shell.into(),
            command: command.into(),
            diagnostic_command: diagnostic_command.into(),
        }
    }
}

/// 一条等待界面回答的跳出沙盒请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEscape {
    /// 审批站里的编号：回答时带回来配对。
    pub id: u64,
    /// 判定需要宿主执行的原因。
    pub reason: String,
    /// Shell 名（`bash` / `powershell`）。
    pub shell: String,
    /// 待执行主命令（完整，不截断）。
    pub command: String,
    /// 待执行诊断命令（完整，不截断；没有则为空串）。
    pub diagnostic_command: String,
    /// 到点仍未回答就按拒绝处理。
    pub deadline: Instant,
}

impl PendingEscape {
    /// 距超时还剩多少秒（向上取整，至少 1）。
    pub fn remaining_seconds(&self, now: Instant) -> u64 {
        self.deadline
            .saturating_duration_since(now)
            .as_secs_f64()
            .ceil()
            .max(1.0) as u64
    }
}

/// 把命令压成单行并截断，只用于界面展示；不能用来做授权键。
pub fn preview_command(command: &str) -> String {
    let single = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= COMMAND_PREVIEW_CHARS {
        return single;
    }
    let mut short: String = single.chars().take(COMMAND_PREVIEW_CHARS).collect();
    short.push('…');
    short
}

/// 同一命令解析到不同外部路径时，重新询问用户。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AlwaysAllowKey {
    reason: String,
    workspace: String,
    session: String,
    shell: String,
    command: String,
    diagnostic_command: String,
}

#[derive(Debug, Default)]
struct State {
    /// 等待界面回答的请求（同时最多一条在展示，队列只是保险）。
    queue: Vec<PendingEscape>,
    /// 界面已经给出的回答，等请求线程取走。
    answers: HashMap<u64, EscapeDecision>,
    workspace: String,
    session: String,
    always_allowed: HashSet<AlwaysAllowKey>,
}

/// 跳出沙盒授权站：模型线程在此等待，界面线程轮询并回答。
#[derive(Debug, Default)]
pub struct EscapeStation {
    state: Mutex<State>,
    signal: std::sync::Condvar,
    interactive: AtomicBool,
    denials: AtomicU64,
}

impl EscapeStation {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定当前工作区；切换工作区会清理该站点的总是允许记录。
    pub fn with_workspace(workspace: impl Into<String>) -> Self {
        let station = Self::new();
        station.set_workspace(workspace);
        station
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 设置工作区范围；变化时清空总是允许记录（待决请求也一并撤销）。
    pub fn set_workspace(&self, workspace: impl Into<String>) {
        let workspace = workspace.into();
        let mut state = self.lock();
        if state.workspace != workspace {
            state.workspace = workspace;
            state.always_allowed.clear();
            state.queue.clear();
            state.answers.clear();
            self.signal.notify_all();
        }
    }

    /// 设置会话范围；变化时清空总是允许记录并撤销待决请求。
    pub fn set_session(&self, session: impl Into<String>) {
        let session = session.into();
        let mut state = self.lock();
        if state.session != session {
            state.session = session;
            state.always_allowed.clear();
            state.queue.clear();
            state.answers.clear();
            self.signal.notify_all();
        }
    }

    /// 界面启动时打开交互。没有交互时所有请求立即拒绝。
    pub fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::Relaxed);
        if !interactive {
            self.cancel_all();
        }
    }

    pub fn is_interactive(&self) -> bool {
        self.interactive.load(Ordering::Relaxed)
    }

    /// 当前待决请求（没有则空）。
    pub fn pending(&self) -> Option<PendingEscape> {
        self.lock().queue.first().cloned()
    }

    pub fn has_pending(&self) -> bool {
        !self.lock().queue.is_empty()
    }

    /// 已拒绝（含无交互直接拒绝、拒绝、超时、撤销）的次数，供测试与诊断使用。
    pub fn denials(&self) -> u64 {
        self.denials.load(Ordering::Relaxed)
    }

    /// 指定请求是否命中当前工作区/会话的「总是允许」。
    pub fn is_always_allowed(&self, request: &EscapeRequest) -> bool {
        let state = self.lock();
        let key = Self::allow_key(&state, request);
        state.always_allowed.contains(&key)
    }

    fn allow_key(state: &State, request: &EscapeRequest) -> AlwaysAllowKey {
        AlwaysAllowKey {
            reason: request.reason.clone(),
            workspace: state.workspace.clone(),
            session: state.session.clone(),
            shell: request.shell.clone(),
            command: request.command.clone(),
            diagnostic_command: request.diagnostic_command.clone(),
        }
    }

    /// 界面回答一条待决请求。返回 `true` 表示确实有这条请求且回答已被接受。
    ///
    /// 已过期、已回答或已被撤销的请求一律不接受：过期授权不能事后生效。
    pub fn answer(&self, id: u64, approved: bool) -> bool {
        let decision = if approved {
            EscapeDecision::AllowOnce
        } else {
            EscapeDecision::Deny
        };
        self.answer_decision(id, decision)
    }

    /// 界面回答一条待决请求，支持允许一次 / 总是允许 / 不允许。
    pub fn answer_decision(&self, id: u64, decision: EscapeDecision) -> bool {
        let mut state = self.lock();
        let now = Instant::now();
        let pending = match state.queue.iter().find(|pending| pending.id == id) {
            Some(pending) => pending.clone(),
            None => return false,
        };
        if pending.deadline <= now || state.answers.contains_key(&id) {
            return false;
        }
        state.answers.insert(id, decision);
        self.signal.notify_all();
        true
    }

    /// 撤销全部待决请求并清空总是允许记录（界面关闭或切换会话时调用），
    /// 各等待线程按取消返回。
    pub fn cancel_all(&self) {
        let mut state = self.lock();
        state.queue.clear();
        state.answers.clear();
        state.always_allowed.clear();
        self.signal.notify_all();
    }

    /// 只清空总是允许记录，不影响待决请求。
    pub fn clear_always_allowed(&self) {
        self.lock().always_allowed.clear();
    }

    /// 请求以宿主身份执行一条命令（兼容旧接口）：等价于无 Shell/诊断信息的请求。
    pub fn authorize(&self, command: &str) -> EscapeOutcome {
        self.authorize_with_timeout(command, DEFAULT_TIMEOUT)
    }

    pub fn authorize_with_timeout(&self, command: &str, timeout: Duration) -> EscapeOutcome {
        let request = EscapeRequest::new(
            "命令可能需要访问沙盒允许范围外的资源",
            "",
            command.to_string(),
            "",
        );
        self.authorize_request_with_timeout(&request, timeout)
    }

    /// 请求以宿主身份执行一条命令；`cancelled` 一旦为真就立即放弃等待。
    ///
    /// 取消优先于界面回答，只清掉这一条请求及其回答，不影响并发中的其它审批。
    pub fn authorize_cancellable(
        &self,
        command: &str,
        cancelled: impl Fn() -> bool,
    ) -> EscapeOutcome {
        let request = EscapeRequest::new(
            "命令可能需要访问沙盒允许范围外的资源",
            "",
            command.to_string(),
            "",
        );
        self.authorize_request_cancellable(&request, cancelled)
    }

    pub fn authorize_request(&self, request: &EscapeRequest) -> EscapeOutcome {
        self.authorize_request_with_timeout(request, DEFAULT_TIMEOUT)
    }

    pub fn authorize_request_with_timeout(
        &self,
        request: &EscapeRequest,
        timeout: Duration,
    ) -> EscapeOutcome {
        self.authorize_request_inner(request, timeout, None)
    }

    pub fn authorize_request_cancellable(
        &self,
        request: &EscapeRequest,
        cancelled: impl Fn() -> bool,
    ) -> EscapeOutcome {
        let cancelled: &dyn Fn() -> bool = &cancelled;
        self.authorize_request_inner(request, DEFAULT_TIMEOUT, Some(cancelled))
    }

    fn authorize_request_inner(
        &self,
        request: &EscapeRequest,
        timeout: Duration,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> EscapeOutcome {
        let is_cancelled = || cancelled.map_or(false, |check| check());
        if is_cancelled() {
            self.denials.fetch_add(1, Ordering::Relaxed);
            return EscapeOutcome::Cancelled;
        }
        if !self.is_interactive() {
            self.denials.fetch_add(1, Ordering::Relaxed);
            return EscapeOutcome::NoInterface;
        }
        let deadline = Instant::now() + timeout;
        let id = {
            let mut state = self.lock();
            if !self.is_interactive() {
                self.denials.fetch_add(1, Ordering::Relaxed);
                return EscapeOutcome::NoInterface;
            }
            if state
                .always_allowed
                .contains(&Self::allow_key(&state, request))
            {
                return EscapeOutcome::Approved;
            }
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            state.queue.push(PendingEscape {
                id,
                reason: request.reason.clone(),
                shell: request.shell.clone(),
                command: request.command.clone(),
                diagnostic_command: request.diagnostic_command.clone(),
                deadline,
            });
            self.signal.notify_all();
            id
        };
        let outcome = {
            let mut state = self.lock();
            let outcome = loop {
                if is_cancelled() {
                    break EscapeOutcome::Cancelled;
                }
                if let Some(decision) = state.answers.remove(&id) {
                    if decision == EscapeDecision::AlwaysAllow {
                        let key = Self::allow_key(&state, request);
                        state.always_allowed.insert(key);
                    }
                    break match decision {
                        EscapeDecision::AllowOnce | EscapeDecision::AlwaysAllow => {
                            EscapeOutcome::Approved
                        }
                        EscapeDecision::Deny => EscapeOutcome::Denied,
                    };
                }
                // 请求被界面撤销/取消了。
                if !state.queue.iter().any(|pending| pending.id == id) {
                    break EscapeOutcome::Cancelled;
                }
                let now = Instant::now();
                if now >= deadline {
                    break EscapeOutcome::TimedOut;
                }
                let remaining = deadline.saturating_duration_since(now);
                let wait = match cancelled {
                    Some(_) => remaining.min(CANCEL_POLL_INTERVAL),
                    None => remaining,
                };
                let waited = self
                    .signal
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = waited.0;
            };
            // 消费结果与清理队列在同一次持锁内完成，避免释放锁期间重复 answer 落进空窗。
            state.queue.retain(|pending| pending.id != id);
            state.answers.remove(&id);
            outcome
        };
        self.signal.notify_all();
        if !outcome.is_approved() {
            self.denials.fetch_add(1, Ordering::Relaxed);
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn wait_second_id(station: &EscapeStation, first: u64) -> u64 {
        for _ in 0..200 {
            if let Some(id) = station
                .lock()
                .queue
                .iter()
                .find(|item| item.id != first)
                .map(|item| item.id)
            {
                return id;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("第二个请求没有入队");
    }

    fn wait_pending(station: &EscapeStation) -> PendingEscape {
        for _ in 0..500 {
            if let Some(pending) = station.pending() {
                return pending;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("应出现待决请求");
    }

    fn request(command: &str, diagnostic: &str) -> EscapeRequest {
        EscapeRequest::new("需要外部工具链", "powershell", command, diagnostic)
    }

    #[test]
    fn preview_collapses_whitespace_and_truncates() {
        assert_eq!(preview_command("echo   a\n b"), "echo a b");
        let long = "x".repeat(COMMAND_PREVIEW_CHARS + 30);
        let short = preview_command(&long);
        assert_eq!(short.chars().count(), COMMAND_PREVIEW_CHARS + 1);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn refuses_when_no_interface_is_attached() {
        let station = EscapeStation::new();
        assert_eq!(
            station.authorize_with_timeout("whoami", Duration::from_millis(50)),
            EscapeOutcome::NoInterface
        );
        assert_eq!(station.denials(), 1);
        assert!(!station.has_pending());
    }

    #[test]
    fn outcomes_describe_reasons_in_chinese() {
        assert!(EscapeOutcome::Approved.is_approved());
        assert!(!EscapeOutcome::Denied.is_approved());
        assert_eq!(EscapeOutcome::Denied.reason(), "用户拒绝");
        assert_eq!(EscapeOutcome::TimedOut.reason(), "等待审批超时");
        assert_eq!(
            EscapeOutcome::NoInterface.reason(),
            "当前没有可用的审批界面"
        );
        assert_eq!(EscapeOutcome::Cancelled.reason(), "审批请求已被界面撤销");
        assert_eq!(EscapeDecision::AllowOnce.label(), "允许一次");
        assert_eq!(EscapeDecision::AlwaysAllow.label(), "总是允许");
        assert_eq!(EscapeDecision::Deny.label(), "不允许");
    }

    #[test]
    fn pending_carries_full_reason_shell_and_commands() {
        let station = Arc::new(EscapeStation::with_workspace("D:\\work"));
        station.set_interactive(true);
        let long_command = format!("cargo build {}", "x".repeat(400));
        let long_diag = format!("cargo test {}", "y".repeat(300));
        let req = request(&long_command, &long_diag);
        let worker = {
            let station = Arc::clone(&station);
            let req = req.clone();
            thread::spawn(move || {
                station.authorize_request_with_timeout(&req, Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert_eq!(pending.reason, "需要外部工具链");
        assert_eq!(pending.shell, "powershell");
        assert_eq!(pending.command, long_command, "待决命令必须保留完整文本");
        assert_eq!(
            pending.diagnostic_command, long_diag,
            "诊断命令必须保留完整文本"
        );
        assert!(station.answer(pending.id, true));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Approved);
    }

    /// 批准只对当次调用有效：下一次请求必须重新询问（不再会话级自动放行）。
    #[test]
    fn each_approval_only_covers_the_current_call() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("net user", Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert_eq!(pending.command, "net user");
        assert!(station.answer(pending.id, true));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Approved);

        // 第二次（即使命令完全相同）仍要重新挂起等界面回答。
        let again = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("net user", Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert_eq!(pending.command, "net user");
        assert!(station.answer(pending.id, false));
        assert_eq!(again.join().unwrap(), EscapeOutcome::Denied);
        assert_eq!(station.denials(), 1);
    }

    /// 总是允许只在同工作区、同会话、同 Shell、同精确命令（含诊断组合）下生效。
    #[test]
    fn always_allow_is_scoped_to_workspace_session_shell_and_exact_commands() {
        let station = Arc::new(EscapeStation::with_workspace("D:\\work"));
        station.set_session("session-a");
        station.set_interactive(true);
        let req = request("cargo build", "cargo test");
        let worker = {
            let station = Arc::clone(&station);
            let req = req.clone();
            thread::spawn(move || {
                station.authorize_request_with_timeout(&req, Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert!(station.answer_decision(pending.id, EscapeDecision::AlwaysAllow));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Approved);
        assert!(station.is_always_allowed(&req));

        // 同键自动批准，不再挂起。
        assert_eq!(
            station.authorize_request_with_timeout(&req, Duration::from_millis(50)),
            EscapeOutcome::Approved
        );
        assert!(!station.has_pending());

        // 同 Shell 但命令或诊断命令不同：不命中。
        for other in [
            EscapeRequest {
                reason: "外部路径已更改".into(),
                ..req.clone()
            },
            request("cargo build --release", "cargo test"),
            request("cargo build", "cargo test --all"),
            request("cargo build", ""),
            EscapeRequest::new("需要外部工具链", "bash", "cargo build", "cargo test"),
        ] {
            assert!(!station.is_always_allowed(&other), "{other:?}");
        }

        // 切会话清理。
        station.set_session("session-b");
        assert!(!station.is_always_allowed(&req));
        station.set_interactive(true);
        assert_eq!(
            station.authorize_request_with_timeout(&req, Duration::from_millis(30)),
            EscapeOutcome::TimedOut
        );

        // 切工作区也清理。
        station.set_session("session-a");
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            let req = req.clone();
            thread::spawn(move || {
                station.authorize_request_with_timeout(&req, Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert!(station.answer_decision(pending.id, EscapeDecision::AlwaysAllow));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Approved);
        station.set_workspace("E:\\other");
        assert!(!station.is_always_allowed(&req));
    }

    /// 并发请求之间也不共享授权：批准 A 不会顺带放行排在后面的 B。
    #[test]
    fn concurrent_requests_do_not_inherit_another_approval() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let first = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("net user", Duration::from_secs(5))
            })
        };
        let first_pending = wait_pending(&station);
        let second = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("sc query", Duration::from_secs(5))
            })
        };
        // 等第二条请求真正入队，再回答第一条。
        let second_id = wait_second_id(&station, first_pending.id);
        assert!(station.answer(first_pending.id, true));
        assert_eq!(first.join().unwrap(), EscapeOutcome::Approved);
        // 第一条链路清理后，队列里剩下的必须是第二条，仍处于待决状态。
        let second_pending = wait_pending(&station);
        assert_eq!(second_pending.id, second_id);
        assert_eq!(second_pending.command, "sc query");
        assert!(station.answer(second_pending.id, false));
        assert_eq!(second.join().unwrap(), EscapeOutcome::Denied);
        assert_eq!(station.denials(), 1);
    }

    #[test]
    fn denial_does_not_grant_and_asks_again_next_time() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("diskpart", Duration::from_secs(5))
            })
        };
        let pending = wait_pending(&station);
        assert!(station.answer(pending.id, false));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Denied);
        assert_eq!(station.denials(), 1);

        // 下一次仍要重新询问：这次超时按拒绝。
        assert_eq!(
            station.authorize_with_timeout("diskpart", Duration::from_millis(30)),
            EscapeOutcome::TimedOut
        );
        assert_eq!(station.denials(), 2);
    }

    #[test]
    fn timeout_refuses_and_clears_pending() {
        let station = EscapeStation::new();
        station.set_interactive(true);
        assert_eq!(
            station.authorize_with_timeout("whoami", Duration::from_millis(30)),
            EscapeOutcome::TimedOut
        );
        assert!(!station.has_pending());
        assert_eq!(station.denials(), 1);
    }

    #[test]
    fn turning_off_interaction_cancels_pending_requests_and_clears_always_allow() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("whoami", Duration::from_secs(5)))
        };
        for _ in 0..200 {
            if station.has_pending() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(station.has_pending());
        station.set_interactive(false);
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Cancelled);
        assert!(!station.has_pending());
        assert_eq!(station.denials(), 1);
    }

    #[test]
    fn answer_rejects_expired_and_already_answered_requests() {
        let station = EscapeStation::new();
        station.set_interactive(true);
        // 过期请求：直接入队一条已过截止时刻的待决项，回答必须被拒绝。
        {
            let mut state = station.lock();
            state.queue.push(PendingEscape {
                id: 7,
                reason: "test".to_string(),
                shell: "bash".to_string(),
                command: "whoami".to_string(),
                diagnostic_command: String::new(),
                deadline: Instant::now() - Duration::from_millis(1),
            });
        }
        assert!(!station.answer(7, true), "过期请求不应被接受");
        assert!(station.lock().answers.is_empty());

        // 同一编号连续回答两次（哪怕改成拒绝）也不能覆盖或再次被接受。
        {
            let mut state = station.lock();
            state.queue.push(PendingEscape {
                id: 8,
                reason: "test".to_string(),
                shell: "bash".to_string(),
                command: "net user".to_string(),
                diagnostic_command: String::new(),
                deadline: Instant::now() + Duration::from_secs(5),
            });
        }
        assert!(station.answer(8, true), "首次回答应被接受");
        assert!(!station.answer(8, false), "已回答的请求不应再被接受");
        let state = station.lock();
        assert_eq!(
            state.answers.get(&8),
            Some(&EscapeDecision::AllowOnce),
            "首次回答不应被覆盖"
        );
    }

    #[test]
    fn cancel_all_reports_cancelled() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("whoami", Duration::from_secs(5)))
        };
        let _pending = wait_pending(&station);
        station.cancel_all();
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Cancelled);
        assert!(!station.has_pending());
        assert_eq!(station.denials(), 1);
    }

    /// 取消要及时返回 Cancelled，且优先于已经写入的回答，并清掉自己的请求与回答。
    #[test]
    fn cancellable_request_returns_cancelled_before_approval() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        assert_eq!(
            station.authorize_cancellable("whoami", || true),
            EscapeOutcome::Cancelled
        );
        assert!(!station.has_pending());
        assert_eq!(station.denials(), 1);

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker = {
            let station = Arc::clone(&station);
            let cancelled = Arc::clone(&cancelled);
            thread::spawn(move || {
                let started = Instant::now();
                let outcome =
                    station.authorize_cancellable("whoami", || cancelled.load(Ordering::Relaxed));
                (outcome, started.elapsed())
            })
        };
        let pending = wait_pending(&station);
        {
            let mut state = station.lock();
            state.answers.insert(pending.id, EscapeDecision::AllowOnce);
            cancelled.store(true, Ordering::Relaxed);
        }
        station.signal.notify_all();
        let (outcome, elapsed) = worker.join().unwrap();
        assert_eq!(outcome, EscapeOutcome::Cancelled);
        assert!(
            elapsed < Duration::from_secs(1),
            "取消应及时返回：{elapsed:?}"
        );
        assert!(!station.has_pending());
        let state = station.lock();
        assert!(state.answers.get(&pending.id).is_none());
        drop(state);
        assert_eq!(station.denials(), 2);
    }

    /// 取消一条请求不影响并发中的另一条审批。
    #[test]
    fn cancelling_one_request_leaves_another_pending() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellable = {
            let station = Arc::clone(&station);
            let cancelled = Arc::clone(&cancelled);
            thread::spawn(move || {
                station.authorize_cancellable("whoami", || cancelled.load(Ordering::Relaxed))
            })
        };
        let first = wait_pending(&station);
        let other = {
            let station = Arc::clone(&station);
            thread::spawn(move || {
                station.authorize_with_timeout("sc query", Duration::from_secs(5))
            })
        };
        let second_id = wait_second_id(&station, first.id);
        let started = Instant::now();
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(cancellable.join().unwrap(), EscapeOutcome::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1), "取消应及时返回");
        assert_eq!(station.denials(), 1);

        let pending = wait_pending(&station);
        assert_eq!(pending.id, second_id);
        assert_eq!(pending.command, "sc query");
        assert!(station.answer(pending.id, true));
        assert_eq!(other.join().unwrap(), EscapeOutcome::Approved);
        assert!(!station.has_pending());
        assert_eq!(station.denials(), 1);
    }
}
