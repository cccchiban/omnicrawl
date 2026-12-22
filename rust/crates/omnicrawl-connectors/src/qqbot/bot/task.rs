//! 运行态类型：审批/提问桥、当前任务与网关会话。
//!
//! 这些结构彼此强耦合（`BotState` 同时持有审批与提问的槽位，`ActiveTask` 由任务队列切换），
//! 又与网关循环、消息记录无关，因此独立成模块。可见性统一放宽到 `pub(super)`：只有
//! `bot` 主模块及其子模块读写它们，对外部 crate 不暴露。

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::qqbot::dispatch::Inbound;
use crate::platform::PendingSlot;
use super::reply::ReplyHandle;

pub(super) struct PendingConfirm {
    pub(super) tool_name: String,
    pub(super) sender: String,
    pub(super) slot: PendingSlot<bool>,
}

impl PendingConfirm {
    pub(super) fn new(tool_name: &str, sender: &str) -> PendingConfirm {
        PendingConfirm {
            tool_name: tool_name.to_string(),
            sender: sender.to_string(),
            slot: PendingSlot::new(),
        }
    }

    pub(super) fn wait(&self, timeout: Duration) -> Option<bool> {
        self.slot.wait(timeout)
    }

    pub(super) fn resolve(&self, decision: bool) {
        self.slot.resolve(Some(decision));
    }

    /// 停止指令：解除等待但不记录答复，调用方按超时（拒绝）处理。
    pub(super) fn release(&self) {
        self.slot.release();
    }

}

/// 一次等待用户回答的 `ask_user` 请求。
pub(super) struct PendingQuestion {
    pub(super) kind: String,
    pub(super) question: String,
    pub(super) options: Vec<String>,
    pub(super) sender: String,
    pub(super) slot: PendingSlot<String>,
}

impl PendingQuestion {
    /// 提问提示：没有选项时只提示直接回复，有选项时列出编号。
    pub(super) fn prompt(&self) -> String {
        if self.options.is_empty() {
            let mut text = format!("❓ {}\n请直接回复答案。", self.question);
            if self.kind == "confirm" {
                text.push_str("\n（例如：是 / 否）");
            }
            return text;
        }
        let list = self
            .options
            .iter()
            .enumerate()
            .map(|(index, option)| format!("{}. {option}", index + 1))
            .collect::<Vec<String>>()
            .join("\n");
        format!("❓ {}\n{list}\n直接回复选项正文即可作答。", self.question)
    }

    pub(super) fn wait(&self, timeout: Duration) -> Option<String> {
        self.slot.wait(timeout)
    }

    pub(super) fn resolve(&self, answer: Option<String>) {
        self.slot.resolve(answer);
    }

    /// 停止指令：解除等待但不记录答复，本轮按未作答继续。
    pub(super) fn release(&self) {
        self.slot.release();
    }

}

/// 当前正在执行的任务。
pub(super) struct ActiveTask {
    pub sender: String,
    pub text: String,
    pub reply: Arc<ReplyHandle>,
    /// 取消标志：显式 `/cancel` 或收到新消息抢占都会置位（效果同 TUI 按 ESC）。
    pub cancel: Arc<AtomicBool>,
    /// 被新消息抢占：取消后静默收尾，不再补发「任务已取消」提示。
    pub preempted: AtomicBool,
    pub started_at: Instant,
    pub(super) running: Arc<AtomicBool>,
}

/// 等待接替当前任务的**最新**一条新消息：当前任务中断收尾后立刻由它启动。
pub(super) struct PendingTask {
    pub inbound: Inbound,
    pub reply: Arc<ReplyHandle>,
}

#[derive(Default)]
pub(super) struct BotState {
    pub(super) active: Option<Arc<ActiveTask>>,
    /// 抢占等待槽：同一时刻只保留最新一条，旧任务一收尾就立刻接上。
    pub(super) pending_task: Option<PendingTask>,
    pub(super) pending: Option<Arc<PendingConfirm>>,
    pub(super) question: Option<Arc<PendingQuestion>>,
}

/// 网关会话（Resume 要用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct GatewaySession {
    pub(super) session_id: String,
    pub(super) seq: i64,
}
