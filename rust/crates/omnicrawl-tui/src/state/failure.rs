//! 由 `state.rs` 按职责拆出，语义未变。

use super::*;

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
            // 未决批次必须卸下：`waiting()` 还返回它时，`handle_mouse` 会一直判定「等审批」
            // 而屏蔽点击与拖选——失败提示上的「重试」按钮就画得出来、点不动。
            self.cancel_batch();
            // 回合失败/取消时不能留下一直转圈的卡片。
            self.close_running_cards("工具调用在回合结束前未收到结果。");
            // 中途停下的思考不再逐帧铺开：当场补全到已到达的长度，免得停在半句。
            self.settle_reasoning_reveal();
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
            let text = user.text.clone();
            // 旧的失败提示已经过时：标记成不可重试，避免连点重复重发。
            if let Some(Record::Failure { retryable, .. }) = self.records.get_mut(index) {
                *retryable = false;
            }
            self.touch_record(index);
            Some(text)
        }

}
