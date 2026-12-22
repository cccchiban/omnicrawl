//! 任务抢占：同一时刻只跑一个任务；忙碌时收到新消息不会排队，而是像 TUI 按 ESC 一样
//! 中断当前回合，并立刻把最新消息交给 Agent。
//!
//! QQ 侧是被动回复模型，一条入站消息只有 5 条回复额度；这里不做队列积压，连续追问时
//! 最新一句优先，旧回合被取消后静默收尾，不再补发过程或「任务已取消」提示。

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use crate::agent::AgentDriver;

use crate::qqbot::dispatch::Inbound;
use super::reply::ReplyHandle;
use super::task::{ActiveTask, BotState, PendingTask};
use super::timeline::TaskTimeline;
use super::QqBot;
use crate::agent::{TurnError, TurnEvent};
use omnicrawl_session::redact_sensitive_text;
use std::thread;

impl<D: AgentDriver> QqBot<D> {
    /// 发起任务：空闲时直接执行；已有任务在跑时立即中断它（效果同 TUI ESC），
    /// 把这条最新消息放进抢占槽，当前回合一收尾就接上执行。
    ///
    /// 连续快速发来多条时只保留最新一条，旧消息不会再排队补跑。
    pub fn start_task(self: &Arc<Self>, inbound: Inbound, reply: Arc<ReplyHandle>) {
        let preempt = {
            let mut state = self.state.lock().expect("状态锁中毒");
            let busy = state
                .active
                .as_ref()
                .map(|task| task.running.load(Ordering::SeqCst))
                .unwrap_or(false);
            if busy {
                let active = state.active.clone().expect("忙碌时必有活动任务");
                state.pending_task = Some(PendingTask {
                    inbound,
                    reply: Arc::clone(&reply),
                });
                // 标记为抢占并置取消位：任务线程看到后按 ESC 撤回当前回合。
                active.preempted.store(true, Ordering::SeqCst);
                active.cancel.store(true, Ordering::SeqCst);
                Some((state.pending.clone(), state.question.clone()))
            } else {
                // 没有活动任务：直接启动；顺手丢掉任何陈旧等待槽，最新消息优先。
                state.pending_task = None;
                let _ = self.spawn_task_locked(&mut state, inbound, reply);
                None
            }
        };
        let Some((pending, question)) = preempt else {
            return;
        };
        eprintln!("[qqbot] 收到新消息，中断当前任务并切换。");
        // 与 TUI 按 ESC 同效：请求宿主取消当前回合，并释放挂起的确认/提问等待。
        self.driver.request_cancel();
        if let Some(pending) = pending {
            pending.release();
        }
        if let Some(question) = question {
            question.release();
        }
    }

    /// 在已持锁的状态上起一个任务线程（`start_task` 与抢占接替共用）。
    pub(super) fn spawn_task_locked(
        self: &Arc<Self>,
        state: &mut BotState,
        inbound: Inbound,
        reply: Arc<ReplyHandle>,
    ) -> bool {
        let task = Arc::new(ActiveTask {
            sender: inbound.sender.clone(),
            text: self.task_text_for(&inbound),
            reply: Arc::clone(&reply),
            cancel: Arc::new(AtomicBool::new(false)),
            preempted: AtomicBool::new(false),
            started_at: Instant::now(),
            running: Arc::new(AtomicBool::new(true)),
        });
        state.active = Some(Arc::clone(&task));
        let bot = self.clone();
        let spawned = thread::Builder::new()
            .name("omnicrawl-qqbot-task".to_string())
            .spawn(move || bot.execute_task(task));
        match spawned {
            Ok(_) => true,
            Err(error) => {
                eprintln!("[qqbot] 任务线程启动失败：{error}");
                state.active = None;
                reply.send_final("❌ 任务线程启动失败。");
                false
            }
        }
    }

    /// 任务线程：驱动回合，并把事件映射成按发生顺序发出的消息。
    pub(super) fn execute_task(self: &Arc<Self>, task: Arc<ActiveTask>) {
        let text = task.text.clone();
        let mut timeline = TaskTimeline::new(self, Arc::clone(&task.reply));
        let result = if task.cancel.load(Ordering::SeqCst) {
            // 线程还没开跑就已经被新消息抢占：不必再启动内核回合。
            Err(TurnError::Cancelled)
        } else {
            let mut events = |event: TurnEvent| timeline.handle(event);
            self.driver.run_turn(&text, &mut events)
        };
        let cancelled = task.cancel.load(Ordering::SeqCst);
        self.finish_task(task.as_ref(), &mut timeline, result, cancelled);
        {
            let mut state = self.state.lock().expect("状态锁中毒");
            let same = state
                .active
                .as_ref()
                .map(|active| Arc::ptr_eq(active, &task))
                .unwrap_or(false);
            if same {
                if let Some(PendingTask { inbound, reply }) = state.pending_task.take() {
                    // 最新消息接替：先起新任务（active 被替换），再结束旧任务标记。
                    let _ = self.spawn_task_locked(&mut state, inbound, reply);
                } else {
                    state.active = None;
                }
            }
            task.running.store(false, Ordering::SeqCst);
        }
    }

    pub(super) fn finish_task(
        &self,
        task: &ActiveTask,
        timeline: &mut TaskTimeline<D>,
        result: Result<String, TurnError>,
        cancelled: bool,
    ) {
        if cancelled {
            timeline.flush_intermediate();
            // 被新消息抢占：静默收尾，不占用旧消息的额度发「任务已取消」干扰新回答。
            if !task.preempted.load(Ordering::SeqCst) {
                self.abort_task(task, "⏹ 任务已取消。");
            }
            return;
        }
        match result {
            Ok(reply) => {
                let raw = if reply.is_empty() {
                    timeline.all_deltas()
                } else {
                    reply
                };
                timeline.flush_intermediate();
                timeline.finish(&raw);
                if !timeline.sent_any {
                    task.reply.send_final("（任务完成，无文本输出）");
                }
            }
            Err(TurnError::Cancelled) => {
                timeline.flush_intermediate();
                if !task.preempted.load(Ordering::SeqCst) {
                    self.abort_task(task, "⏹ 任务已取消。");
                }
            }
            Err(TurnError::Failed(message)) => {
                timeline.flush_intermediate();
                eprintln!("[qqbot] 任务执行失败：{message}");
                task.reply.send_final(&format!(
                    "❌ 任务执行失败：{}",
                    redact_sensitive_text(&message)
                ));
            }
        }
    }

    /// 保留已输出的正文段，错误或取消提示单独发送。
    pub(super) fn abort_task(&self, task: &ActiveTask, error_text: &str) {
        task.reply.send_final(error_text);
    }
}