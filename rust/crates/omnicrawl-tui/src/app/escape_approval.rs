//! 跳出沙盒授权：把等待宿主身份执行命令的授权请求搬到界面上，并把回答送回去。
//!
//! 与网络审批（`net_approval`）同一套形态：发问方是跑命令的工具线程，可能发生在任意时刻；
//! 代码会在执行前识别可能需要边界外资源的命令并弹出面板，用户可选择允许一次、总是允许或
//! 不允许。总是允许仅限本工作区当前会话、同 Shell、精确命令（含诊断命令组合）。

use super::*;
use omnicrawl_host::sandbox::escape::EscapeDecision;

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
                reason: pending.reason.clone(),
                shell: pending.shell.clone(),
                command: pending.command.clone(),
                diagnostic_command: pending.diagnostic_command.clone(),
                remaining_seconds: pending.remaining_seconds(now),
            });
        if next != self.state.escape_approval {
            if next.as_ref().map(|p| p.id) != self.state.escape_approval.as_ref().map(|p| p.id) {
                self.state.escape_scroll = 0;
            }
            self.state.escape_approval = next;
            self.state.touch_conversation();
        }
    }

    /// 回答待决的跳出沙盒授权（兼容旧布尔入口：true=允许一次，false=不允许）。
    pub fn answer_escape_approval(&mut self, approved: bool) -> bool {
        self.answer_escape_approval_decision(if approved {
            EscapeDecision::AllowOnce
        } else {
            EscapeDecision::Deny
        })
    }

    /// 回答待决的跳出沙盒授权；返回是否确有请求被回答。
    pub fn answer_escape_approval_decision(&mut self, decision: EscapeDecision) -> bool {
        let Some(pending) = self.state.escape_approval.take() else {
            return false;
        };
        let accepted = self
            .registry
            .sandbox()
            .escape()
            .answer_decision(pending.id, decision);
        if accepted {
            let notice = match decision {
                EscapeDecision::AllowOnce => {
                    "已允许本次命令以宿主身份执行（仅本次有效，后续调用需重新批准）".to_string()
                }
                EscapeDecision::AlwaysAllow => {
                    "已总是允许该精确命令组合以宿主身份执行（仅限本工作区当前会话、同 Shell）"
                        .to_string()
                }
                EscapeDecision::Deny => "已不允许该命令以宿主身份执行".to_string(),
            };
            self.state.notice(notice);
        } else {
            // 站点已过期/已撤销/已回答：本次按键作废，绝不提示已授权。
            self.state
                .notice("该跳出沙盒授权已失效，本次按键未生效。".to_string());
        }
        self.state.touch_conversation();
        accepted
    }
}