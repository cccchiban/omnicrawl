//! `session_context` 内核自持工具：查看当前运行会话、探查实时上下文占比、主动清理上下文。
//!
//! 清理直接改写循环当前的 `messages`（因此下一次模型请求立即生效），同时向会话转录追加
//! `context_edit` 事件并由投影层按消息指纹重放——重启、恢复历史与被动压缩都看到同一份
//! 清理后的上下文。当前正在执行的工具批次消息（末尾的 assistant tool_calls）不可编辑；
//! 选择范围碰到工具调用时会自动扩展到整组（assistant tool_calls + 全部 tool 结果），
//! 避免留下协议不完整的半截工具组。

use super::*;
use super::turn::Conn;

use omnicrawl_controllers::context_compaction::{
    conversation_breakdown, message_tokens, messages_tokens, text_tokens,
};
use omnicrawl_session::history::{message_fingerprint, CONTEXT_EDIT_EVENT_TYPE};

const PREVIEW_DEFAULT_CHARS: usize = 200;
const PREVIEW_MIN_CHARS: usize = 40;
const PREVIEW_MAX_CHARS: usize = 2000;
const VIEW_DEFAULT_PAGE: usize = 50;
const REPLACEMENT_MAX_CHARS: usize = 8000;
const REASON_MAX_CHARS: usize = 240;

/// 入口：返回 `(ok, 输出文本, 是否修改了 live_messages)`。
pub(super) fn run_session_context(
    conn: &Rc<RefCell<Conn>>,
    call: &ToolCall,
    live_messages: &mut Vec<Value>,
    prefix_len: usize,
    subagent: bool,
) -> (bool, String, bool) {
    if subagent {
        return fail("子代理会话不支持 session_context，只有主代理可以清理自己的上下文。");
    }
    let action = match call.arguments.get("action").and_then(Value::as_str) {
        Some(action) => action,
        None => return fail("缺少 action；可选值：view、usage、edit。"),
    };
    match action {
        "view" => handle_view(conn, call, live_messages, prefix_len),
        "usage" => handle_usage(conn, live_messages, prefix_len),
        "edit" => handle_edit(conn, call, live_messages, prefix_len),
        other => fail(&format!(
            "未知 action：{other}；可选值：view、usage、edit。"
        )),
    }
}

fn fail(message: &str) -> (bool, String, bool) {
    (
        false,
        json!({"ok": false, "error": message}).to_string(),
        false,
    )
}

fn handle_usage(
    conn: &Rc<RefCell<Conn>>,
    live_messages: &[Value],
    prefix_len: usize,
) -> (bool, String, bool) {
    let prefix = prefix_len.min(live_messages.len());
    let history_len = live_messages.len() - prefix;
    let editable_end = editable_end(live_messages, prefix);
    let context = context_snapshot(conn, live_messages, prefix);
    let output = json!({
        "ok": true,
        "action": "usage",
        "session_id": session_id(conn),
        "context": context,
        "history": {
            "message_count": history_len,
            "editable_messages": editable_end,
            "context_messages_count": prefix,
        },
    });
    (true, output.to_string(), false)
}

fn handle_view(
    conn: &Rc<RefCell<Conn>>,
    call: &ToolCall,
    live_messages: &[Value],
    prefix_len: usize,
) -> (bool, String, bool) {
    let prefix = prefix_len.min(live_messages.len());
    let history_len = live_messages.len() - prefix;
    let editable_end = editable_end(live_messages, prefix);

    let start = match optional_usize(&call.arguments, "start") {
        Ok(value) => value.unwrap_or(0),
        Err(message) => return fail(&message),
    };
    if start > history_len {
        return fail(&format!(
            "start={start} 超出范围：当前会话历史共 {history_len} 条消息。"
        ));
    }
    let end = match optional_usize(&call.arguments, "end") {
        Ok(Some(value)) => value.min(history_len),
        Ok(None) => start.saturating_add(VIEW_DEFAULT_PAGE).min(history_len),
        Err(message) => return fail(&message),
    };
    if end < start {
        return fail(&format!("end={end} 不能小于 start={start}。"));
    }
    let preview_chars = match optional_usize(&call.arguments, "preview_chars") {
        Ok(value) => value
            .unwrap_or(PREVIEW_DEFAULT_CHARS)
            .clamp(PREVIEW_MIN_CHARS, PREVIEW_MAX_CHARS),
        Err(message) => return fail(&message),
    };

    let history = &live_messages[prefix..];
    let messages: Vec<Value> = (start..end)
        .map(|index| {
            message_view_item(
                &history[index],
                index,
                editable_end,
                preview_chars,
            )
        })
        .collect();
    let output = json!({
        "ok": true,
        "action": "view",
        "session_id": session_id(conn),
        "total_messages": history_len,
        "editable_end": editable_end,
        "context_messages_count": prefix,
        "start": start,
        "end": end,
        "has_more": end < history_len,
        "preview_chars": preview_chars,
        "messages": messages,
        "context": context_snapshot(conn, live_messages, prefix),
        "note": "index 是会话历史内的 0 基索引（不含 context_messages）；index < editable_end 的消息可用 edit 清理，末尾进行中的工具批次不可编辑。",
    });
    (true, output.to_string(), false)
}

fn handle_edit(
    conn: &Rc<RefCell<Conn>>,
    call: &ToolCall,
    live_messages: &mut Vec<Value>,
    prefix_len: usize,
) -> (bool, String, bool) {
    let operation = match call.arguments.get("operation").and_then(Value::as_str) {
        Some(value @ ("remove" | "replace")) => value,
        _ => return fail("edit 需要 operation，且只能是 remove 或 replace。"),
    };
    let Some(start) = (match optional_usize(&call.arguments, "start") {
        Ok(value) => value,
        Err(message) => return fail(&message),
    }) else {
        return fail("edit 需要 start（0 基起始消息索引，含）。");
    };
    let Some(end) = (match optional_usize(&call.arguments, "end") {
        Ok(value) => value,
        Err(message) => return fail(&message),
    }) else {
        return fail("edit 需要 end（0 基结束消息索引，不含）。");
    };

    let prefix = prefix_len.min(live_messages.len());
    let history_len = live_messages.len() - prefix;
    let editable_end = editable_end(live_messages, prefix);
    if editable_end == 0 {
        return fail("当前没有可编辑的会话历史（末尾只有正在执行的工具批次）。");
    }
    if start >= editable_end {
        return fail(&format!(
            "start={start} 超出可编辑范围 0..{editable_end}；当前正在执行的工具批次消息不可编辑。"
        ));
    }
    if end > editable_end {
        return fail(&format!(
            "end={end} 超出可编辑范围 0..{editable_end}；当前正在执行的工具批次消息不可编辑，请缩小到更早的区间。"
        ));
    }
    if end <= start {
        return fail(&format!("end={end} 必须大于 start={start}。"));
    }
    if end > history_len {
        return fail(&format!(
            "end={end} 超出当前会话历史长度 {history_len}。"
        ));
    }

    let mut replacement: Option<Value> = None;
    if operation == "replace" {
        let content = match call.arguments.get("content").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => text,
            _ => return fail("replace 需要非空的 content（替换后的总结文本）。"),
        };
        if content.chars().count() > REPLACEMENT_MAX_CHARS {
            return fail(&format!(
                "content 过长：{} 字符，上限 {REPLACEMENT_MAX_CHARS}。",
                content.chars().count()
            ));
        }
        let role = call
            .arguments
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        if role != "assistant" && role != "user" {
            return fail("role 只能是 assistant 或 user。");
        }
        replacement = Some(json!({"role": role, "content": content}));
    }
    let reason = call
        .arguments
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or_default();
    if reason.chars().count() > REASON_MAX_CHARS {
        return fail(&format!(
            "reason 过长：{} 字符，上限 {REASON_MAX_CHARS}。",
            reason.chars().count()
        ));
    }

    let editable_history = &live_messages[prefix..prefix + editable_end];
    let (expanded_start, expanded_end) = expand_to_tool_groups(editable_history, start, end);
    let removed_count = expanded_end - expanded_start;
    if removed_count == 0 {
        return fail("选择的区间没有可移除的消息。");
    }
    let absolute_start = prefix + expanded_start;
    let absolute_end = prefix + expanded_end;
    let removed: Vec<Value> = live_messages[absolute_start..absolute_end].to_vec();
    let removed_fingerprints: Vec<String> =
        removed.iter().map(message_fingerprint).collect();

    let tokens_before = messages_tokens(&live_messages[prefix..], &text_tokens);
    let removed_tokens: i64 = removed
        .iter()
        .map(|message| message_tokens(message, &text_tokens))
        .sum();
    let replacement_tokens = replacement
        .as_ref()
        .map(|message| message_tokens(message, &text_tokens))
        .unwrap_or(0);
    let tokens_after = (tokens_before - removed_tokens + replacement_tokens).max(0);

    let mut payload = Map::new();
    payload.insert("operation".to_string(), json!(operation));
    payload.insert(
        "removed_fingerprints".to_string(),
        json!(removed_fingerprints),
    );
    payload.insert("removed_count".to_string(), json!(removed_count));
    payload.insert("tokens_before".to_string(), json!(tokens_before));
    payload.insert("tokens_after".to_string(), json!(tokens_after));
    if let Some(replacement) = &replacement {
        payload.insert("replacement".to_string(), replacement.clone());
    }
    if !reason.is_empty() {
        payload.insert("reason".to_string(), json!(reason));
    }

    {
        let mut conn_ref = conn.borrow_mut();
        let Some(session) = conn_ref.session.as_mut() else {
            return fail("当前连接没有活动会话，无法写入上下文清理事件。");
        };
        if let Err(detail) = session.append(CONTEXT_EDIT_EVENT_TYPE, Value::Object(payload)) {
            return fail(&format!("写入上下文清理事件失败：{detail}"));
        }
        if let Err(detail) = session.reload_history() {
            eprintln!("[kernel] 上下文清理后重建运行期历史失败：{detail}");
        }
        // 主动清理改变了上下文大小：旧请求的供应商 Input token 不再能当基线，下一次测量
        // 回到启发式重算，避免按清理前的大小误判触发压缩。
        conn_ref.usage.borrow_mut().invalidate_compaction_baseline();
    }

    let replaced = replacement.is_some();
    if let Some(message) = replacement {
        live_messages.splice(absolute_start..absolute_end, std::iter::once(message));
    } else {
        live_messages.drain(absolute_start..absolute_end);
    }

    let history_after = live_messages.len() - prefix;
    let output = json!({
        "ok": true,
        "action": "edit",
        "operation": operation,
        "removed_messages": removed_count,
        "removed_range": {"start": expanded_start, "end": expanded_end},
        "expanded_to_tool_group": expanded_start != start || expanded_end != end,
        "replaced_with_summary": replaced,
        "history_tokens_before": tokens_before,
        "history_tokens_after": tokens_after,
        "saved_tokens": tokens_before - tokens_after,
        "history_messages_after": history_after,
        "context": context_snapshot(conn, live_messages, prefix),
        "note": "清理已立即生效并写入会话转录，后续模型请求将使用清理后的上下文。",
    });
    (true, output.to_string(), true)
}

/// 末尾正在执行的 assistant tool_calls 消息不是历史：它和随后回填的本批观察必须成组保留。
fn editable_end(live_messages: &[Value], prefix: usize) -> usize {
    let history_len = live_messages.len().saturating_sub(prefix);
    let last_is_in_flight_batch = live_messages
        .last()
        .is_some_and(is_assistant_tool_calls_message);
    if last_is_in_flight_batch {
        history_len.saturating_sub(1)
    } else {
        history_len
    }
}

fn is_assistant_tool_calls_message(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("assistant")
        && message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
}

/// 把 [start, end) 扩展到与它相交的完整工具组（assistant tool_calls + 紧邻的全部 tool 结果）。
fn expand_to_tool_groups(messages: &[Value], start: usize, end: usize) -> (usize, usize) {
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        if is_assistant_tool_calls_message(&messages[index]) {
            let mut next = index + 1;
            while next < messages.len()
                && messages[next].get("role").and_then(Value::as_str) == Some("tool")
            {
                next += 1;
            }
            groups.push((index, next));
            index = next;
        } else {
            groups.push((index, index + 1));
            index += 1;
        }
    }
    let mut expanded_start = start;
    let mut expanded_end = end;
    loop {
        let mut changed = false;
        for (group_start, group_end) in &groups {
            if *group_start < expanded_end && *group_end > expanded_start {
                if *group_start < expanded_start {
                    expanded_start = *group_start;
                    changed = true;
                }
                if *group_end > expanded_end {
                    expanded_end = *group_end;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    (expanded_start, expanded_end)
}

fn optional_usize(arguments: &Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(|number| Some(number as usize))
            .ok_or_else(|| format!("参数 {key} 必须是非负整数。")),
    }
}

fn session_id(conn: &Rc<RefCell<Conn>>) -> Option<String> {
    conn.borrow()
        .session
        .as_ref()
        .map(|session| session.session_id.clone())
}

/// 实时上下文占比：与被动压缩同一套 token 口径（system + 注入上下文 + 工具声明 + 历史）。
fn context_snapshot(conn: &Rc<RefCell<Conn>>, live_messages: &[Value], prefix: usize) -> Value {
    let conn_ref = conn.borrow();
    let model = conn_ref.model.as_ref();
    let session = conn_ref.session.as_ref();
    let history = &live_messages[prefix..];
    let breakdown = model.map(|model| {
        conversation_breakdown(
            model.system_prompt.as_str(),
            &live_messages[..prefix],
            model.tools.as_slice(),
            history,
            &text_tokens,
        )
    });
    let total = breakdown
        .as_ref()
        .map(|item| item.total())
        .unwrap_or_else(|| messages_tokens(history, &text_tokens));
    let window = session
        .map(|session| session.config.context_window_tokens)
        .unwrap_or(0)
        .max(model.map(|model| model.context_window_tokens).unwrap_or(0))
        .max(0);
    let trigger = session
        .map(|session| session.config.trigger_context_tokens)
        .unwrap_or(0)
        .max(0);
    let ratio = if window > 0 {
        total as f64 / window as f64
    } else {
        0.0
    };
    json!({
        "total_tokens": total,
        "context_window_tokens": window,
        "ratio": round_to(ratio, 4),
        "percent": round_to(ratio * 100.0, 2),
        "trigger_context_tokens": trigger,
        "trigger_percent": if window > 0 { round_to(trigger as f64 / window as f64 * 100.0, 2) } else { 0.0 },
        "trigger_reached": trigger > 0 && total >= trigger,
        "remaining_to_trigger_tokens": if trigger > 0 { (trigger - total).max(0) } else { 0 },
        "breakdown": breakdown.map(|item| item.to_json()),
        "last_request_input_tokens": conn_ref.usage.borrow().last_request_input_tokens,
    })
}

fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    (value * factor).round() / factor
}

fn message_view_item(
    message: &Value,
    index: usize,
    editable_end: usize,
    preview_chars: usize,
) -> Value {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let content = message_content_text(message);
    let mut item = Map::new();
    item.insert("index".to_string(), json!(index));
    item.insert("role".to_string(), json!(role));
    item.insert(
        "tokens".to_string(),
        json!(message_tokens(message, &text_tokens)),
    );
    item.insert("editable".to_string(), json!(index < editable_end));
    item.insert("chars".to_string(), json!(content.chars().count()));
    item.insert(
        "preview".to_string(),
        json!(truncate_chars(&collapse_whitespace(&content), preview_chars)),
    );
    if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
        item.insert("tool_call_id".to_string(), json!(id));
    }
    if let Some(name) = message.get("name").and_then(Value::as_str) {
        item.insert("name".to_string(), json!(name));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        let calls: Vec<Value> = calls
            .iter()
            .map(|call| {
                let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = call
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let arguments = call
                    .get("function")
                    .and_then(|function| function.get("arguments"))
                    .map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                json!({
                    "id": id,
                    "name": name,
                    "arguments_preview": truncate_chars(&collapse_whitespace(&arguments), preview_chars.min(120)),
                })
            })
            .collect();
        item.insert("tool_calls".to_string(), Value::Array(calls));
    }
    Value::Object(item)
}

fn message_content_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => {
            let mut pieces: Vec<String> = Vec::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    pieces.push(text.to_string());
                } else if part.get("type").and_then(Value::as_str) == Some("image_url") {
                    pieces.push("[图片]".to_string());
                }
            }
            pieces.join(" ")
        }
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_session::history::project_session_history;

    fn tool_call(arguments: Value) -> ToolCall {
        ToolCall {
            name: omnicrawl_controllers::tool_args::SESSION_CONTEXT_TOOL_NAME.to_string(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
            id: "call-ctx".to_string(),
            function_name: omnicrawl_controllers::tool_args::SESSION_CONTEXT_TOOL_NAME.to_string(),
        }
    }

    fn session(name: &str) -> KernelSession {
        let root = std::env::temp_dir().join(format!(
            "omnicrawl-context-tool-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        crate::compaction::KernelSession::open(KernelSessionConfig {
            root: root.to_string_lossy().replace('\\', "/"),
            session_id: String::new(),
            memory_root: None,
            workspace_root: None,
            compaction: None,
        })
        .expect("打开会话")
    }

    fn conn_with_session(session: KernelSession) -> Rc<RefCell<Conn>> {
        let (sender, receiver) = mpsc::channel();
        let mut conn = Conn::new(sender, receiver, Box::new(std::io::sink()));
        conn.session = Some(session);
        Rc::new(RefCell::new(conn))
    }

    #[test]
    fn edit_removes_selected_messages_and_expands_tool_groups() {
        let mut session = session("remove");
        session
            .append("user_message", json!({"content": "任务"}))
            .unwrap();
        for (call_id, command) in [("c1", "ls a"), ("c2", "ls b")] {
            session
                .append(
                    "tool_call_requested",
                    json!({
                        "tool": "bash",
                        "tool_call_id": call_id,
                        "function_name": "bash",
                        "arguments": {"command": command},
                    }),
                )
                .unwrap();
        }
        for (call_id, output) in [("c1", "大量输出一"), ("c2", "大量输出二")] {
            session
                .append(
                    "tool_result",
                    json!({
                        "tool": "bash",
                        "tool_call_id": call_id,
                        "ok": true,
                        "output": output,
                    }),
                )
                .unwrap();
        }
        session
            .append("assistant_message", json!({"content": "已总结"}))
            .unwrap();
        session
            .append("user_message", json!({"content": "继续"}))
            .unwrap();
        session.reload_history().unwrap();
        let session_id = session.session_id.clone();
        let conn = conn_with_session(session);
        // 运行期 live 消息与宿主观察同形：tool 消息正文是原始输出（没有投影包装）。
        let mut messages = vec![
            json!({"role": "user", "content": "任务"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"ls a\"}"}},
                {"id": "c2", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"ls b\"}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "大量输出一"}),
            json!({"role": "tool", "tool_call_id": "c2", "content": "大量输出二"}),
            json!({"role": "assistant", "content": "已总结"}),
            json!({"role": "user", "content": "继续"}),
            // 当前批次尚未回填结果，末尾是进行中的 assistant tool_calls
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c3", "type": "function", "function": {"name": "session_context", "arguments": "{}"}}
            ]}),
        ];

        let (ok, output, edited) = run_session_context(
            &conn,
            &tool_call(json!({"action": "edit", "operation": "remove", "start": 2, "end": 3})),
            &mut messages,
            0,
            false,
        );
        assert!(ok, "编辑应成功：{output}");
        assert!(edited);
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["removed_messages"], 3, "工具消息应扩展到整组");
        assert_eq!(parsed["removed_range"]["start"], 1);
        assert_eq!(parsed["removed_range"]["end"], 4);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["content"], "任务");
        assert_eq!(messages[1]["content"], "已总结");
        assert_eq!(messages[2]["content"], "继续");
        assert!(is_assistant_tool_calls_message(&messages.last().unwrap()));
        {
            let borrowed = conn.borrow();
            let history = &borrowed.session.as_ref().unwrap().history;
            assert_eq!(history.len(), 3, "reload 后投影应与 live 清理结果一致：{history:?}");
            assert_eq!(history[0]["content"], "任务");
            assert_eq!(history[1]["content"], "已总结");
            assert_eq!(history[2]["content"], "继续");
        }

        // 持久化：按事件重放后同样没有旧工具组。
        let events = conn
            .borrow()
            .session
            .as_ref()
            .unwrap()
            .store
            .read_active_events(&session_id)
            .unwrap();
        let projected = project_session_history(&events);
        let projected = projected.into_iter().map(|(_, message)| message).collect::<Vec<_>>();
        assert!(
            projected
                .iter()
                .all(|message| message["content"] != "大量输出一" && message["content"] != "大量输出二"),
            "清理事件应可重放：{projected:?}"
        );
    }

    #[test]
    fn edit_replaces_range_with_summary_and_protects_current_batch() {
        let session = session("replace");
        let conn = conn_with_session(session);
        let mut messages = vec![
            json!({"role": "user", "content": "任务"}),
            json!({"role": "assistant", "content": "走错路了"}),
            json!({"role": "user", "content": "继续"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c3", "type": "function", "function": {"name": "session_context", "arguments": "{}"}}
            ]}),
        ];

        // 尝试编辑进行中的批次消息应被拒绝。
        let (ok, output, edited) = run_session_context(
            &conn,
            &tool_call(json!({"action": "edit", "operation": "remove", "start": 2, "end": 4})),
            &mut messages,
            0,
            false,
        );
        assert!(!ok, "不能编辑当前批次：{output}");
        assert!(!edited);
        assert_eq!(messages.len(), 4);

        let (ok, output, edited) = run_session_context(
            &conn,
            &tool_call(json!({
                "action": "edit",
                "operation": "replace",
                "start": 1,
                "end": 2,
                "content": "已确认原路径不通，转向方案 B。",
                "reason": "清理错误路径"
            })),
            &mut messages,
            0,
            false,
        );
        assert!(ok, "替换应成功：{output}");
        assert!(edited);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "已确认原路径不通，转向方案 B。");
        assert_eq!(messages[2]["content"], "继续");
    }

    #[test]
    fn view_and_usage_report_live_indices_and_context_ratio() {
        let session = session("view");
        let conn = conn_with_session(session);
        let mut messages = vec![
            json!({"role": "user", "content": "项目规范"}),
            json!({"role": "user", "content": "任务"}),
            json!({"role": "assistant", "content": "旧答复"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "c3", "type": "function", "function": {"name": "session_context", "arguments": "{}"}}
            ]}),
        ];
        let (ok, output, edited) = run_session_context(
            &conn,
            &tool_call(json!({"action": "view", "start": 0, "end": 10})),
            &mut messages,
            1, // 第一条是注入的上下文消息
            false,
        );
        assert!(ok, "{output}");
        assert!(!edited);
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["context_messages_count"], 1);
        assert_eq!(parsed["total_messages"], 3);
        assert_eq!(parsed["editable_end"], 2);
        assert_eq!(parsed["messages"][0]["index"], 0);
        assert_eq!(parsed["messages"][0]["preview"], "任务");
        assert_eq!(parsed["messages"][2]["editable"], false);

        let (ok, output, _) = run_session_context(
            &conn,
            &tool_call(json!({"action": "usage"})),
            &mut messages,
            1,
            false,
        );
        assert!(ok, "{output}");
        let parsed: Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["context"]["total_tokens"].as_i64().unwrap() > 0);
        assert_eq!(parsed["history"]["message_count"], 3);
        assert_eq!(parsed["history"]["editable_messages"], 2);
    }
}