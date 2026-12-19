//! 由 `state.rs` 按职责拆出，语义未变。新增：回合中断（前台取消）与「继续」入口。

use super::*;

/// 前台取消后状态行的文案：明确这是前台回合被取消，并提示 F6 / 点击按钮即可继续。
pub const TURN_INTERRUPTED_STATUS: &str = "前台回合已取消：按 F6 或点击 [ 继续 ] 从断点继续";

/// 「继续」入口的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueTurnState {
    /// 不提供继续（没有有效的前台取消，或已被后续操作作废）。
    Unavailable,
    /// 可继续：按钮可点、F6 可用。
    Ready,
    /// 已在上轮 `turn.submit` 收尾期间点过继续，等待接线方消费；不可重复触发。
    Queued,
}

/// 最近一次有效前台取消的锚点：挂在记录流里的失败提示下标 + 是否已排入待执行。
#[derive(Debug, Clone, Copy)]
pub(super) struct InterruptedTurn {
    pub(super) slot: usize,
    pub(super) queued: bool,
}

impl AppState {
    /// 回合失败或取消：状态复位并把原因写进消息流。
    ///
    /// `retryable` 决定这条失败提示带不带「重试」按钮：网络中断、上游 5xx、自动重试用尽
    /// 这类「原样重发就有机会成功」的失败要带；取消、上下文超限这类需要先改输入的不带。
    pub fn fail_turn(&mut self, message: String) {
        self.fail_turn_with(message, false)
    }

    /// 带重试能力的回合失败收尾。
    pub fn fail_turn_with(&mut self, message: String, retryable: bool) {
        self.finish_turn_state();
        self.records.push(Record::Failure { message, retryable });
        self.touch_appended();
        self.touch_composer();
    }

    /// 前台回合被用户中断（Esc）：保留原取消文案与清理，同时记下这次前台取消，
    /// 在失败提示旁挂出可点击的 `[ 继续 ]`（以及 F6 快捷键）。
    ///
    /// 只有「正在跑的前台回合」才提供继续：后台回合取消、空闲时的调用都不会留下入口。
    /// 现有失败「重试」完全不受影响——取消提示本身仍是不可重试的失败记录。
    pub fn interrupt_turn(&mut self) {
        // 先判前台：`finish_turn_state` 会清掉回合态与后台标记；而且取消路径可能在调用
        // 本方法前已经取走了 `background_turn`，所以还要看 `turn_background`。
        let foreground = self.turn.is_running() && !self.background_turn && !self.turn_background;
        self.finish_turn_state();
        let slot = self.records.len();
        self.records.push(Record::Failure {
            message: "已取消当前回合。".to_string(),
            retryable: false,
        });
        self.interrupted_turn = foreground.then_some(InterruptedTurn {
            slot,
            queued: false,
        });
        if foreground {
            // 明确标注这是前台取消；状态行此前已被 finish_turn_state 清空，这里写入新提示。
            self.status = Some(TURN_INTERRUPTED_STATUS.to_string());
        }
        self.touch_appended();
        self.touch_composer();
    }

    /// 后台回合的失败收尾：只复位运行态，**不往消息流里写失败卡**。
    ///
    /// 用户没有发起这一轮，失败也不该冒出一张能点「重试」的提示——那会把隐藏的
    /// 触发文本当成用户提问重发成前台回合。
    pub fn abandon_background_turn(&mut self) {
        self.finish_turn_state();
        self.touch_composer();
    }

    /// 回合失败/取消共用的状态复位（不动消息流）。
    fn finish_turn_state(&mut self) {
        self.turn = TurnState::Idle;
        self.turn_outcome = Some(TurnOutcome::Failed);
        self.turn_started = None;
        self.status = None;
        self.turn_background = false;
        // 任何新的失败/取消都取代上一次取消：只保留「最近一次有效前台取消」。
        // 走统一的清理入口，旧失败记录上已缓存的 `[ 继续 ]` 按钮行也会被标脏重画。
        self.clear_interrupt_continuation();
        // 未决批次必须卸下：`waiting()` 还返回它时，`handle_mouse` 会一直判定「等审批」
        // 而屏蔽点击与拖选——失败提示上的「重试」按钮就画得出来、点不动。
        self.cancel_batch();
        // 回合失败/取消时不能留下一直转圈的卡片。
        self.close_running_cards("工具调用在回合结束前未收到结果。");
        // 中途停下的思考不再逐帧铺开：当场补全到已到达的长度，免得停在半句。
        self.settle_reasoning_reveal();
    }

    /// 作废「继续」入口（用户已提交下一轮、切会话、清屏等）。
    ///
    /// 同时收掉为它写入的状态行提示，避免屏幕上还挂着「按 F6 继续」却按不动。
    pub fn clear_interrupt_continuation(&mut self) {
        let Some(entry) = self.interrupted_turn.take() else {
            if std::mem::take(&mut self.continue_button_hover) {
                self.touch_conversation_view();
            }
            return;
        };
        self.continue_button_hover = false;
        if entry.slot < self.records.len() {
            self.touch_record(entry.slot);
        }
        if self.status.as_deref() == Some(TURN_INTERRUPTED_STATUS) {
            self.status = None;
            self.touch_composer();
        }
        self.touch_conversation_view();
    }

    /// 当前「继续」入口的状态。
    pub fn continue_turn_state(&self) -> ContinueTurnState {
        let Some(entry) = self.interrupted_turn.as_ref() else {
            return ContinueTurnState::Unavailable;
        };
        // 记录可能已被回放/裁剪换掉；回合也可能已在运行或切到了后台。任何一项不成立都拒绝。
        let valid = self.records.get(entry.slot).is_some_and(|record| {
            matches!(
                record,
                Record::Failure {
                    retryable: false,
                    ..
                }
            )
        }) && !self.turn.is_running()
            && !self.background_turn
            && !self.turn_background;
        if !valid {
            return ContinueTurnState::Unavailable;
        }
        if entry.queued {
            ContinueTurnState::Queued
        } else {
            ContinueTurnState::Ready
        }
    }

    /// 某条失败记录上挂的「继续」按钮处于什么状态；不是当前锚点时为 `Unavailable`。
    pub fn continue_button_state(&self, index: usize) -> ContinueTurnState {
        if !self
            .interrupted_turn
            .is_some_and(|entry| entry.slot == index)
        {
            return ContinueTurnState::Unavailable;
        }
        self.continue_turn_state()
    }

    /// 最近一次有效前台取消是否可以直接继续（点一下就能提交）。
    pub fn can_continue_turn(&self) -> bool {
        self.continue_turn_state() == ContinueTurnState::Ready
    }

    /// 是否已有排入待执行的继续请求（等待上轮 `turn.submit` 收尾后被消费）。
    pub fn has_queued_continue(&self) -> bool {
        self.continue_turn_state() == ContinueTurnState::Queued
    }

    /// 把可用的「继续」排入待执行（上轮响应还没回来时用）；成功后按钮变为不可重复点击。
    pub fn queue_continue_turn(&mut self) -> bool {
        if !self.can_continue_turn() {
            return false;
        }
        let Some(entry) = self.interrupted_turn.as_mut() else {
            return false;
        };
        entry.queued = true;
        let slot = entry.slot;
        if slot < self.records.len() {
            self.touch_record(slot);
        }
        self.touch_conversation_view();
        true
    }

    /// 消费一次可直接提交的「继续」：成功返回 `true` 并立即撤掉入口（防连击）。
    pub fn begin_continue_turn(&mut self) -> bool {
        if !self.can_continue_turn() {
            return false;
        }
        self.consume_interrupt_entry();
        true
    }

    /// 消费一次已排入待执行的「继续」：只有状态确实为 `Queued` 才成功。
    pub fn take_queued_continue(&mut self) -> bool {
        if !self.has_queued_continue() {
            return false;
        }
        self.consume_interrupt_entry();
        true
    }

    fn consume_interrupt_entry(&mut self) {
        let Some(entry) = self.interrupted_turn.take() else {
            return;
        };
        self.continue_button_hover = false;
        if entry.slot < self.records.len() {
            self.touch_record(entry.slot);
        }
        if self.status.as_deref() == Some(TURN_INTERRUPTED_STATUS) {
            self.status = None;
            self.touch_composer();
        }
        self.touch_conversation_view();
    }

    /// 「继续」按钮是否被鼠标悬停（渲染层据此染成淡黄色）。
    pub fn continue_button_hover(&self) -> bool {
        self.continue_button_hover
    }

    /// 记录「继续」按钮的悬停命中；变化时只重算锚定那条失败记录。
    pub fn set_continue_button_hover(&mut self, hovered: bool) {
        if self.continue_button_hover == hovered {
            return;
        }
        self.continue_button_hover = hovered;
        if let Some(slot) = self.interrupted_turn.map(|entry| entry.slot) {
            if slot < self.records.len() {
                self.touch_record(slot);
            }
        }
        self.touch_conversation_view();
    }

    /// 最近一条失败记录的下标（重试按钮以它为锚点重发）。
    pub fn last_failure_slot(&self) -> Option<usize> {
        self.records
            .iter()
            .rposition(|record| matches!(record, Record::Failure { .. }))
    }

    /// 失败记录是否可重试。
    pub fn failure_is_retryable(&self, index: usize) -> bool {
        matches!(
            self.records.get(index),
            Some(Record::Failure {
                retryable: true,
                ..
            })
        )
    }

    /// 重试某条失败回合：取失败前最近一条用户消息的文本重发。
    ///
    /// 只返回文本：失败那一轮已经把图片交过一次，重放会让同一张图在上下文里出现两遍。
    /// 失败记录已被后续回合盖过（找不到用户消息）时返回 `None`。
    pub fn retry_failure(&mut self, index: usize) -> Option<String> {
        if !self.failure_is_retryable(index) {
            return None;
        }
        let previous = self
            .records
            .get(..index)?
            .iter()
            .rposition(|record| matches!(record, Record::User(_)))?;
        let Some(Record::User(user)) = self.records.get(previous) else {
            return None;
        };
        // 界面记录存的是用户正文（不含文档注脚）；重试发给模型的文本要按 `documents`
        // 重新补上那段「粘贴的文档：」注脚，模型才能继续按路径读文件。
        let text = crate::document_note::append_document_paths(
            user.text.clone(),
            user.documents.clone(),
        );
        // 旧的失败提示已经过时：标记成不可重试，避免连点重复重发。
        if let Some(Record::Failure { retryable, .. }) = self.records.get_mut(index) {
            *retryable = false;
        }
        self.touch_record(index);
        Some(text)
    }
}