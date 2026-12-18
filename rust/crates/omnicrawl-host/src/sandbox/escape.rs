//! 「跳出沙盒」授权站（一次性授权）。
//!
//! 模型在沙盒真隔离下可以用 `bash` / `powershell` 的 `unsandboxed: true` 请求以宿主身份
//! 执行命令。**每次请求**都必须由用户在界面上明确批准，且授权只对当次调用有效：下一次
//! 再传 `unsandboxed: true` 会重新询问，不会因为批准过一次就把整个会话永久放行。没有
//! 界面接管时立即拒绝（失败方向为关闭），与网络审批（[`super::net_approval`]）同一套纪律。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 没显式给超时时的兜底：与网络审批一致，一分钟。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// 界面上展示的命令摘要上限（字符数）。
pub const COMMAND_PREVIEW_CHARS: usize = 160;
/// 带取消检查的等待按这个间隔醒来复查一次，保证取消能及时返回。
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 一次跳出沙盒授权请求的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeOutcome {
    /// 用户批准。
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

/// 一条等待界面回答的跳出沙盒请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingEscape {
    /// 审批站里的编号：回答时带回来配对。
    pub id: u64,
    /// 请求以宿主身份执行的命令摘要（单行、已截断）。
    pub command: String,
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

/// 把命令压成单行并截断，只用于界面展示。
pub fn preview_command(command: &str) -> String {
    let single = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= COMMAND_PREVIEW_CHARS {
        return single;
    }
    let mut short: String = single.chars().take(COMMAND_PREVIEW_CHARS).collect();
    short.push('…');
    short
}

#[derive(Debug, Default)]
struct State {
    /// 等待界面回答的请求（同时最多一条在展示，队列只是保险）。
    queue: Vec<PendingEscape>,
    /// 界面已经给出的回答，等请求线程取走。
    answers: HashMap<u64, bool>,
    next_id: u64,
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

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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

    /// 已拒绝（含无交互直接拒绝、超时拒绝）的次数，供测试与诊断使用。
    pub fn denials(&self) -> u64 {
        self.denials.load(Ordering::Relaxed)
    }

    /// 界面回答一条待决请求。返回 `true` 表示确实有这条请求且回答已被接受。
    ///
    /// 已过期、已回答或已被撤销的请求一律不接受：过期授权不能事后生效。
    pub fn answer(&self, id: u64, approved: bool) -> bool {
        let mut state = self.lock();
        let now = Instant::now();
        let expired = match state.queue.iter().find(|pending| pending.id == id) {
            Some(pending) => pending.deadline <= now,
            None => return false,
        };
        if expired || state.answers.contains_key(&id) {
            return false;
        }
        state.answers.insert(id, approved);
        self.signal.notify_all();
        true
    }

    /// 撤销全部待决请求（界面关闭或切换会话时调用），各等待线程按拒绝返回。
    pub fn cancel_all(&self) {
        let mut state = self.lock();
        state.queue.clear();
        state.answers.clear();
        self.signal.notify_all();
    }

    /// 请求以宿主身份执行一条命令：每次都等待用户批准，授权仅对本次调用有效。
    ///
    /// 返回具体结果（批准 / 拒绝 / 超时 / 无界面 / 被撤销）。
    pub fn authorize(&self, command: &str) -> EscapeOutcome {
        self.authorize_with_timeout(command, DEFAULT_TIMEOUT)
    }

    pub fn authorize_with_timeout(&self, command: &str, timeout: Duration) -> EscapeOutcome {
        self.authorize_inner(command, timeout, None)
    }

    /// 请求以宿主身份执行一条命令；`cancelled` 一旦为真就立即放弃等待。
    ///
    /// 取消优先于界面回答，只清掉这一条请求及其回答，不影响并发中的其它审批。
    pub fn authorize_cancellable(
        &self,
        command: &str,
        cancelled: impl Fn() -> bool,
    ) -> EscapeOutcome {
        let cancelled: &dyn Fn() -> bool = &cancelled;
        self.authorize_inner(command, DEFAULT_TIMEOUT, Some(cancelled))
    }

    fn authorize_inner(
        &self,
        command: &str,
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
            let id = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            state.queue.push(PendingEscape {
                id,
                command: preview_command(command),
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
                if let Some(answer) = state.answers.remove(&id) {
                    break if answer {
                        EscapeOutcome::Approved
                    } else {
                        EscapeOutcome::Denied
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

    fn wait_pending(station: &EscapeStation) -> PendingEscape {
        for _ in 0..500 {
            if let Some(pending) = station.pending() {
                return pending;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("应出现待决请求");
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
        assert_eq!(EscapeOutcome::NoInterface.reason(), "当前没有可用的审批界面");
        assert_eq!(EscapeOutcome::Cancelled.reason(), "审批请求已被界面撤销");
    }

    /// 批准只对当次调用有效：下一次请求必须重新询问（不再会话级自动放行）。
    #[test]
    fn each_approval_only_covers_the_current_call() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let worker = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("net user", Duration::from_secs(5)))
        };
        let pending = wait_pending(&station);
        assert_eq!(pending.command, "net user");
        assert!(station.answer(pending.id, true));
        assert_eq!(worker.join().unwrap(), EscapeOutcome::Approved);

        // 第二次（即使命令完全相同）仍要重新挂起等界面回答。
        let again = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("net user", Duration::from_secs(5)))
        };
        let pending = wait_pending(&station);
        assert_eq!(pending.command, "net user");
        assert!(station.answer(pending.id, false));
        assert_eq!(again.join().unwrap(), EscapeOutcome::Denied);
        assert_eq!(station.denials(), 1);
    }

    /// 并发请求之间也不共享授权：批准 A 不会顺带放行排在后面的 B。
    #[test]
    fn concurrent_requests_do_not_inherit_another_approval() {
        let station = Arc::new(EscapeStation::new());
        station.set_interactive(true);
        let first = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("net user", Duration::from_secs(5)))
        };
        let first_pending = wait_pending(&station);
        let second = {
            let station = Arc::clone(&station);
            thread::spawn(move || station.authorize_with_timeout("sc query", Duration::from_secs(5)))
        };
        // 等第二条请求真正入队，再回答第一条。
        let second_id = first_pending.id.wrapping_add(1);
        for _ in 0..200 {
            if station.lock().queue.iter().any(|pending| pending.id == second_id) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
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
            thread::spawn(move || station.authorize_with_timeout("diskpart", Duration::from_secs(5)))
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
    fn turning_off_interaction_cancels_pending_requests() {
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
                command: "whoami".to_string(),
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
                command: "net user".to_string(),
                deadline: Instant::now() + Duration::from_secs(5),
            });
        }
        assert!(station.answer(8, true), "首次回答应被接受");
        assert!(!station.answer(8, false), "已回答的请求不应再被接受");
        let state = station.lock();
        assert_eq!(state.answers.get(&8), Some(&true), "首次回答不应被覆盖");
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
            state.answers.insert(pending.id, true);
            cancelled.store(true, Ordering::Relaxed);
        }
        station.signal.notify_all();
        let (outcome, elapsed) = worker.join().unwrap();
        assert_eq!(outcome, EscapeOutcome::Cancelled);
        assert!(elapsed < Duration::from_secs(1), "取消应及时返回：{elapsed:?}");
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
            thread::spawn(move || station.authorize_with_timeout("sc query", Duration::from_secs(5)))
        };
        let second_id = first.id.wrapping_add(1);
        for _ in 0..200 {
            if station.lock().queue.iter().any(|pending| pending.id == second_id) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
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