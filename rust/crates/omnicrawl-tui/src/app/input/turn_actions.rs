use super::*;
impl App {
    /// `turn.submit` 的失败响应：把回合收口成可重试的失败提示。
    ///
    /// 内核在重试耗尽后返回的是回合终止错误（`turn_error`），这时本回合不会再有
    /// `turn.finished`，必须在这里自己复位状态行与在途卡片。
    pub(in crate::app) fn fail_submitted_turn(&mut self, message: &str) {
        // 回合已经收口（用户按 Esc 提前 fail_turn、或失败前已收到 `turn.finished`）：
        // 再落一条失败提示就是重复上报，直接跳过。
        if !self.state.turn.is_running() {
            return;
        }
        // 取消是用户自己的动作（Esc），不提供重试按钮——再发一次等于撤销用户意图。
        if message.contains("已取消") || message.contains("回合已取消") {
            self.state.fail_turn(message.to_string());
            return;
        }
        let retryable = is_retryable_failure(message);
        self.state.fail_turn_with(message.to_string(), retryable);
    }

    /// 「重试」按钮：用原样的用户消息再提交一次，重新进入自动重试循环。
    pub(in crate::app) fn retry_turn(&mut self, index: usize) {
        if self.state.turn.is_running() {
            self.state
                .show_notice_line("当前回合还在执行，等它结束再重试。", Instant::now());
            return;
        }
        let Some(text) = self.state.retry_failure(index) else {
            return;
        };
        // 只重发文本：失败的那一轮已经交过一次图，重放图片会让同一张图在上下文里出现两遍。
        self.retry_to_kernel(text);
    }

    /// 某一行所属的后台任务卡 `call_id`（只有 monitor 卡才算）。
    pub(in crate::app) fn monitor_call_id_at(&self, area: Rect, relative: usize) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id }) | Some(LineHit::ToolStop { call_id }) => self
                .state
                .monitor_task_id(&call_id)
                .is_some()
                .then_some(call_id),
            _ => None,
        }
    }

    /// 某一行所属的可停止工具卡 `call_id`（正在执行、可点 `[ 停止 ]` 的调用）。
    pub(in crate::app) fn tool_stop_call_id_at(
        &self,
        area: Rect,
        relative: usize,
    ) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id }) if self.state.is_tool_stoppable(&call_id) => {
                Some(call_id)
            }
            _ => None,
        }
    }

    /// 点击 `[ 继续 ]`：只认当前仍处于可点状态的那条失败记录（过期行不触发）。
    pub(in crate::app) fn continue_turn_at(&mut self, index: usize) {
        if self.state.continue_button_state(index) == crate::state::ContinueTurnState::Ready {
            self.continue_interrupted_turn();
        }
    }

    /// 点击运行中工具卡的 `[ 停止 ]`：按 call_id 只打断这一条调用。
    pub(in crate::app) fn stop_tool_call(&mut self, call_id: &str) {
        if !self.state.is_tool_stoppable(call_id) {
            self.state
                .show_notice_line("该工具调用已结束或当前不可停止。", Instant::now());
            return;
        }
        let stopped = self.interrupt_tool_by_id(call_id);
        let message = if stopped {
            format!("已请求停止工具调用 {call_id}。")
        } else {
            format!("工具调用 {call_id} 当前无法停止（可能已结束）。")
        };
        self.state.show_notice_line(message, Instant::now());
    }

    /// F8：停止最早开始的正在执行工具（接线层实现 `interrupt_tool`）。
    ///
    /// 审批/提问面板开着时不抢键，避免误触；没有可停止工具时只给一行提示。
    pub(in crate::app) fn interrupt_running_tool(&mut self) {
        if self.kernel_lost || self.settings.is_some() {
            return;
        }
        if self.state.waiting().is_some()
            || self.state.net_approval.is_some()
            || self.state.escape_approval.is_some()
        {
            return;
        }
        if !self.state.has_stoppable_tools() {
            self.state
                .show_notice_line("当前没有正在执行且可停止的工具。", Instant::now());
            return;
        }
        let stopped = self.interrupt_tool();
        let message = if stopped {
            "已请求停止最早开始的工具调用。".to_string()
        } else {
            "当前没有可停止的工具调用（可能已结束）。".to_string()
        };
        self.state.show_notice_line(message, Instant::now());
    }

    /// 某一行所属的子代理调用卡 `call_id`（只有派发过批次的卡才算）。
    pub(in crate::app) fn subagent_view_call_id_at(
        &self,
        area: Rect,
        relative: usize,
    ) -> Option<String> {
        match conversation::hit_test(&self.state, area, self.state.scroll_from_bottom, relative) {
            Some(LineHit::ToolCard { call_id })
                if self.state.subagent_view_batch(&call_id).is_some() =>
            {
                Some(call_id)
            }
            _ => None,
        }
    }

    /// 「立即结束」：打断该后台任务上正在跑的长轮询，让这一轮 poll 立刻带着当前结果返回。
    ///
    /// 只提前收口等待，不停任务、不动进程——`monitor` 任务的生死由模型侧的
    /// `action=stop` 决定，界面按钮不该替它做决定。
    pub(in crate::app) fn stop_monitor_poll(&mut self, call_id: &str) {
        let Some(monitor_id) = self.state.monitor_task_id(call_id) else {
            return;
        };
        let interrupted = self.registry.monitors().interrupt_wait(&monitor_id);
        let message = if interrupted {
            format!("已结束 {monitor_id} 的等待，本轮轮询立即返回。")
        } else {
            format!("{monitor_id} 当前没有正在等待的轮询，无事可做。")
        };
        self.state.show_notice_line(message, Instant::now());
    }
}
