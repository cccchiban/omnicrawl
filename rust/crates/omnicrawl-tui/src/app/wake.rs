//! 后台批次完成后的自动唤醒队列。
//!
//! 触发点在内核通知 `subagent.batch.finished`（`background=true`）。宿主不把子代理的
//! 原始输出直接贴进主会话，而是排一个后台回合：主代理读论坛/任务快照，自行决定是否
//! 调 `notify_user` 推送。用户回合、排队输入或上一次唤醒还在跑时，唤醒先排队，等
//! `turn.finished` 后再继续。

use super::*;

/// 连续自动唤醒上限：正常协作远用不到；真转起来时停住并告诉用户，而不是无限烧模型。
const MAX_BACKGROUND_WAKE_STREAK: usize = 8;

impl App {
    /// 收到一条子代理事件：后台批次收尾时入队，其余事件仍由 `AppState` 照常投影。
    pub(super) fn observe_background_batch(&mut self, name: &str, payload: &serde_json::Value) {
        if !omnicrawl_host::wake::should_wake(name, payload) {
            return;
        }
        let batch_id = payload
            .get("batch_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        if batch_id.is_empty()
            || self
                .pending_background_wakes
                .iter()
                .any(|wake| wake.batch_id == batch_id)
        {
            return;
        }
        self.pending_background_wakes
            .push_back(PendingBackgroundWake {
                batch_id,
                prompt: omnicrawl_host::wake::prompt(payload),
            });
        self.maybe_start_background_wake();
    }

    /// 空闲时启动队首唤醒；用户回合、排队输入和待确认的 `turn.submit` 都优先。
    pub(super) fn maybe_start_background_wake(&mut self) {
        if self.kernel_lost
            || self.pending_turn_submit.is_some()
            || self.state.turn.is_running()
            || !self.state.pending_inputs.is_empty()
        {
            return;
        }
        if self.pending_background_wakes.is_empty() {
            return;
        }
        if self.background_wake_streak >= MAX_BACKGROUND_WAKE_STREAK {
            self.pending_background_wakes.clear();
            self.state.notice(format!(
                "后台自动处理已连续 {MAX_BACKGROUND_WAKE_STREAK} 次，先停住；需要继续时发消息或手动处理。"
            ));
            return;
        }
        let Some(wake) = self.pending_background_wakes.pop_front() else {
            return;
        };
        self.wake_main_agent(wake.prompt);
    }

    /// 切会话时清掉上一份会话的唤醒队列与连击；旧批次的完成事件不该唤醒新会话。
    pub(super) fn reset_background_wakes(&mut self) {
        self.pending_background_wakes.clear();
        self.background_wake_streak = 0;
    }

    /// 后台回合收尾（成功、失败或取消）后，允许下一条唤醒继续。
    pub(super) fn settle_background_turn(&mut self) {
        self.state.background_turn = false;
        if self.state.turn.is_running() {
            return;
        }
        self.drain_pending_inputs();
        self.maybe_start_background_wake();
    }
}
