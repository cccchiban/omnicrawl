//! 后台任务完成后的自动唤醒：回合标记、唤醒提示与前台通知的公共口径。
//!
//! 后台批次完成时，宿主不能直接把子代理的原始输出灌进主会话；它只提交一个
//! **后台回合**，让主代理自己读论坛/任务快照，再决定要不要通过 `notify_user`
//! 给用户推一条消息。所有宿主（TUI / HTTP API）共用这里的判定与文案，避免两边
//! 各自长出不同的“完成后该做什么”。

use serde_json::{Map, Value};

// 前缀与工具名是协议级约定，定义在 IPC：内核（CLI）不能反向依赖宿主，但必须按同一份
// 常量收紧行为。这里只做转出，宿主侧调用点不必改路径。
pub use omnicrawl_ipc::bridge::{is_background_turn, BACKGROUND_TURN_PREFIX, NOTIFY_USER_TOOL};

/// 后台触发消息的固定开头：回放时据此把整条触发消息从用户视图里滤掉。
pub const BACKGROUND_EVENT_PREFIX: &str = "[后台任务完成]";

/// 这条子代理事件是否应触发一次主代理后台回合。
///
/// 只认后台批次收尾：`computer_use` 与前台 `subagent_run` 的批次虽然也发
/// `subagent.batch.finished`，但它们的 `background` 为假，不应反过来唤醒主代理。
pub fn should_wake(name: &str, payload: &Value) -> bool {
    name == "subagent.batch.finished"
        && payload.get("background").and_then(Value::as_bool) == Some(true)
        && payload.get("status").and_then(Value::as_str) == Some("finished")
}

/// 后台回合的触发文案。它会被内核落成一条 `visibility=background` 的用户消息：
/// 模型看得到，用户回放时看不到。
pub fn prompt(payload: &Value) -> String {
    let batch_id = payload
        .get("batch_id")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let open = payload
        .get("issues_open")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let pending = payload
        .get("issues_pending_review")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut lines = vec![
        format!("{BACKGROUND_EVENT_PREFIX}批次 {batch_id} 已完成。"),
        format!("论坛欠账：待审 Issue {pending} 条，未关 Issue {open} 条。"),
    ];
    if let Some(threads) = payload.get("threads").and_then(Value::as_array) {
        if !threads.is_empty() {
            lines.push("相关 Thread：".to_string());
            for thread in threads.iter().take(5) {
                let id = thread
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>");
                let title = thread
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let status = thread
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                lines.push(format!("- {id} [{status}] {title}"));
            }
        }
        if threads.len() > 5 {
            lines.push(format!("（另有 {} 张 Thread 未列出）", threads.len() - 5));
        }
    }
    lines.push(
        "请先调用 subagent(action=\"list\")（可带 batch_id）和 forum 的 read 动作核对任务与 Issue；\
         需要审核、退回或继续派发时按论坛规则处理。"
            .to_string(),
    );
    lines.push(
        "这是后台回合：你的普通最终回复不会展示给用户，也不会留在会话转录里。只有确实需要\
         用户知道结论时，才调用 notify_user 推送一条简短消息（它会成为对话里唯一可见的正文）；\
         不需要就结束。"
            .to_string(),
    );
    lines.push(
        "后台回合只做协调：不要直接改文件、跑命令、操作桌面，也不要应用或丢弃隔离 worktree；\
         需要实际改动时用 subagent(action=\"run\") 派给子代理，应用结果留给用户确认后的前台回合。"
            .to_string(),
    );
    lines.join("\n")
}

/// 从 `notify_user` 的参数里取一条可展示的消息；空串按“没有推送”处理。
pub fn notification_message(arguments: &Map<String, Value>) -> Option<String> {
    let message = arguments.get("message")?.as_str()?.trim();
    if message.is_empty() {
        return None;
    }
    // 通知是给人看的短消息：限制长度，避免把整篇报告塞进输入框上方。
    const MAX_CHARS: usize = 4000;
    let message: String = message.chars().take(MAX_CHARS).collect();
    Some(message)
}

/// 后台回合允许调用的工具：协调面 + 推送，不允许直接改文件/跑命令/操作桌面。
///
/// 这是硬闸，不依赖提示词自觉。真正的代码改动仍由子代理在隔离 worktree 里完成；
/// `subagent(action="apply_worktree")` 会把隔离改动写回主树，属于用户授权边界，必须留给
/// 用户确认后的前台回合，不能在无人值守的后台回合里自动执行（`discard_worktree` 同理）。
pub fn background_tool_allowed(name: &str, arguments: &Map<String, Value>) -> bool {
    if name == "subagent" {
        return arguments
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| matches!(action, "run" | "list" | "wait" | "cancel"));
    }
    matches!(
        name,
        NOTIFY_USER_TOOL | "forum" | "update_todos"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_background_batch_finish_wakes() {
        assert!(should_wake(
            "subagent.batch.finished",
            &json!({"background": true, "status": "finished"})
        ));
        assert!(!should_wake(
            "subagent.batch.finished",
            &json!({"background": false, "status": "finished"})
        ));
        assert!(!should_wake(
            "subagent.task.completed",
            &json!({"background": true, "status": "completed"})
        ));
    }

    #[test]
    fn prompt_carries_batch_and_forum_debt() {
        let prompt = prompt(&json!({
            "batch_id": "batch-1",
            "issues_open": 2,
            "issues_pending_review": 1,
            "threads": [{"id": "thread-1", "title": "修复登录", "status": "open"}],
        }));
        assert!(prompt.starts_with(BACKGROUND_EVENT_PREFIX));
        assert!(prompt.contains("batch-1"));
        assert!(prompt.contains("待审 Issue 1 条"));
        assert!(prompt.contains("thread-1"));
        assert!(prompt.contains(NOTIFY_USER_TOOL));
    }

    #[test]
    fn notification_is_trimmed_and_bounded() {
        let mut args = Map::new();
        args.insert("message".to_string(), json!("  结论  "));
        assert_eq!(notification_message(&args).as_deref(), Some("结论"));
        args.insert("message".to_string(), json!("   "));
        assert!(notification_message(&args).is_none());
    }

    #[test]
    fn background_tools_stay_on_the_coordination_surface() {
        for (name, arguments) in [
            ("forum", json!({"action": "list"})),
            ("subagent", json!({"action": "run", "tasks": []})),
            ("subagent", json!({"action": "list"})),
            ("subagent", json!({"action": "wait", "batch_id": "b"})),
            ("subagent", json!({"action": "cancel", "task_id": "t"})),
            ("notify_user", json!({})),
            ("update_todos", json!({})),
        ] {
            assert!(
                background_tool_allowed(name, arguments.as_object().unwrap()),
                "{name} {arguments}"
            );
        }
        for name in [
            "bash",
            "powershell",
            "write_file",
            "Edit_file",
            "computer_use",
        ] {
            assert!(!background_tool_allowed(name, &Map::new()), "{name}");
        }
        // 应用或丢弃隔离改动都会动主树，必须等用户确认后的前台回合；缺 action 也不放行。
        for arguments in [
            json!({"action": "apply_worktree", "task_id": "t"}),
            json!({"action": "discard_worktree", "task_id": "t"}),
            json!({}),
        ] {
            assert!(
                !background_tool_allowed("subagent", arguments.as_object().unwrap()),
                "{arguments}"
            );
        }
    }
}
