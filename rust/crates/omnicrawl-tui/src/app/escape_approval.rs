//! 跳出沙盒授权：把等待宿主身份执行命令的授权请求搬到界面上，并把回答送回去。
//!
//! 与网络审批（`net_approval`）同一套形态：发问方是跑命令的工具线程，可能发生在任意时刻；
//! 每次请求都会弹出面板，用户按 Y 批准后仅本次 `unsandboxed` 调用以宿主身份执行，下次仍需询问。

use super::*;

impl App {
    /// 每帧从授权站取一次待决请求（界面因此能看到新请求、也能感知超时消失）。
    pub fn tick_escape_approvals(&mut self) {
        let station = self.registry.sandbox().escape();
        let now = Instant::now();
        // 用 deadline 判过期：remaining_seconds 兜底至少 1，不能拿它当过期依据。
        let next = station
            .pending()
            .filter(|pending| pending.deadline > now)
            .map(|pending| crate::state::EscapeApprovalPanel {
                id: pending.id,
                command: pending.command.clone(),
                remaining_seconds: pending.remaining_seconds(now),
            });
        if next != self.state.escape_approval {
            self.state.escape_approval = next;
            self.state.touch_conversation();
        }
    }

    /// 回答待决的跳出沙盒授权；返回是否确有请求被回答。
    pub fn answer_escape_approval(&mut self, approved: bool) -> bool {
        let Some(pending) = self.state.escape_approval.take() else {
            return false;
        };
        let accepted = self
            .registry
            .sandbox()
            .escape()
            .answer(pending.id, approved);
        if accepted {
            self.state.notice(if approved {
                "已授权模型跳出沙盒执行本次命令（仅本次有效，后续调用需重新批准）".to_string()
            } else {
                "已拒绝模型跳出沙盒执行命令".to_string()
            });
        } else {
            // 站点已过期/已撤销/已回答：本次按键作废，绝不提示已授权。
            self.state
                .notice("该跳出沙盒授权已失效，本次按键未生效。".to_string());
        }
        self.state.touch_conversation();
        accepted
    }
}