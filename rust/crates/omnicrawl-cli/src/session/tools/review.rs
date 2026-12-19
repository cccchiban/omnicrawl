use omnicrawl_controllers::tool_args::public_tool_arguments;
use omnicrawl_core::AgentLoopObservation;
use omnicrawl_ipc::bridge::ReviewRecentEntry;
use omnicrawl_session::redaction::{redact_sensitive_text, redact_sensitive_values};
use serde_json::{Map, Value};

const MAX_ENTRIES: usize = 16;
const MAX_CHARS: usize = 2400;

#[derive(Default)]
pub(crate) struct ReviewHistory(Vec<ReviewRecentEntry>);

impl ReviewHistory {
    pub(crate) fn from_history(messages: &[Value]) -> Self {
        let mut history = Self::default();
        for (i, message) in messages.iter().enumerate().rev() {
            if message["role"] != "assistant" {
                continue;
            }
            if let Some(calls) = message["tool_calls"].as_array() {
                let results = &messages[i + 1..];
                for call in calls.iter().rev() {
                    if let Some(entry) = replayed_call(call, calls, results) {
                        history.0.push(entry);
                        if history.0.len() == MAX_ENTRIES {
                            break;
                        }
                    }
                }
            }
            if history.0.len() == MAX_ENTRIES {
                break;
            }
            let text = message["content"].as_str().unwrap_or_default();
            if !omnicrawl_session::is_turn_abort_placeholder(message)
                && !text.starts_with(omnicrawl_session::COMPACT_SUMMARY_PREFIX)
                && !text.starts_with(omnicrawl_session::naming::TOOL_CALL_SUMMARY_PREFIX)
                && !text.starts_with(omnicrawl_session::TOOL_CALL_CONTEXT_PREFIX)
                && !text.starts_with(omnicrawl_session::TOOL_RESULT_CONTEXT_PREFIX)
                && text != "（上一任务已暂停，用户发送“继续”后恢复。）"
            {
                history.assistant(message);
            }
            if history.0.len() == MAX_ENTRIES {
                break;
            }
        }
        history.0.reverse();
        history
    }

    pub(crate) fn assistant(&mut self, message: &Value) {
        if message["role"] != "assistant" {
            return;
        }
        let text = match &message["content"] {
            Value::String(s) => s.clone(),
            Value::Array(parts) => parts
                .iter()
                .filter(|part| matches!(part["type"].as_str(), Some("text" | "output_text")))
                .filter_map(|part| part["text"].as_str())
                .collect(),
            _ => return,
        };
        if !text.trim().is_empty() {
            self.push(ReviewRecentEntry::Assistant {
                text: clipped(&redact_sensitive_text(text.trim()), 500),
            });
        }
    }

    pub(crate) fn completed(&mut self, observations: &[AgentLoopObservation]) {
        for observation in observations.iter().filter(|item| item.result.ok) {
            let call = &observation.tool_call;
            self.push(tool_entry(&call.name, &call.arguments));
        }
    }

    fn push(&mut self, entry: ReviewRecentEntry) {
        if self.0.len() == MAX_ENTRIES {
            self.0.remove(0);
        }
        self.0.push(entry);
    }

    pub(crate) fn snapshot(&self) -> Vec<ReviewRecentEntry> {
        let mut remaining = MAX_CHARS - 2;
        let count = self
            .0
            .iter()
            .rev()
            .take_while(|entry| {
                let cost = serde_json::to_string(entry).unwrap().chars().count() + 1;
                if cost > remaining {
                    return false;
                }
                remaining -= cost;
                true
            })
            .count();
        self.0[self.0.len() - count..].to_vec()
    }
}

fn replayed_call(call: &Value, calls: &[Value], results: &[Value]) -> Option<ReviewRecentEntry> {
    let id = call["id"].as_str().filter(|s| !s.is_empty())?;
    let function = &call["function"];
    let tool = function["name"].as_str().filter(|s| !s.is_empty())?;
    if calls.iter().filter(|c| c["id"] == id).count() != 1 {
        return None;
    }
    let mut matches = results
        .iter()
        .take_while(|m| m["role"] == "tool")
        .filter(|m| m["tool_call_id"] == id);
    let content = matches.next()?["content"].as_str()?;
    // 回放记录由会话投影生成状态头，实时调用只看 result.ok。
    if matches.next().is_some()
        || !content.starts_with(&omnicrawl_session::format_tool_result_content(
            tool, true, "",
        ))
    {
        return None;
    }
    match &function["arguments"] {
        Value::Object(args) => Some(tool_entry(tool, args)),
        Value::String(raw) => Some(tool_entry(tool, &serde_json::from_str(raw).ok()?)),
        _ => None,
    }
}

fn tool_entry(tool: &str, arguments: &Map<String, Value>) -> ReviewRecentEntry {
    let args = redact_sensitive_values(&public_tool_arguments(tool, arguments));
    let raw = args.to_string();
    ReviewRecentEntry::ToolCall {
        tool: clipped(tool, 80),
        arguments: if raw.chars().count() <= 400 {
            args
        } else {
            Value::String(clipped(&raw, 400))
        },
    }
}

fn clipped(text: &str, max: usize) -> String {
    if text.chars().nth(max).is_none() {
        return text.to_owned();
    }
    text.chars().take(max - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnicrawl_session::tool_result_message;
    use serde_json::json;

    #[test]
    fn live_context_uses_success_flags_and_excludes_tool_output() {
        let mut history = ReviewHistory::default();
        history.assistant(&json!({"role":"assistant","content":[
            {"type":"text","text":"检查目录"}, {"type":"reasoning","text":"private"},
            {"type":"tool_result","text":"output"}],"reasoning_content":"private",
            "tool_calls":[{"id":"pending"}]}));
        let observation = |ok: bool, name: &str| {
            serde_json::from_value(json!({
            "tool_call":{"name":name,"arguments":{"path":"build", "password":"hidden"}},
            "result":{"ok":ok,"output":"状态：成功\n工具：bash\n结果：\nprivate","full_output":"private"},
            "message":{"role":"tool","content":"private"},"followup_messages":[]
        })).unwrap()
        };
        history.completed(&[observation(false, "bash"), observation(true, "read")]);
        assert_eq!(
            json!(history.snapshot()),
            json!([
                {"kind":"assistant","text":"检查目录"},
                {"kind":"tool_call","tool":"read","arguments":{"path":"build","password":"***"}}
            ])
        );
    }

    #[test]
    fn replay_pairs_only_unambiguous_success_in_the_same_batch() {
        let call = |id: &str| json!({"id":id,"function":{"name":"read","arguments":json!({"path":id}).to_string()}});
        let messages = vec![
            json!({"role":"user","content":"<runtime_context>injected"}),
            json!({"role":"assistant","content":"准备", "tool_calls":[call("ok"),call("bad"),call("dup"),call("dup"),call("wrong"),call("late")]}),
            tool_result_message("read", false, "状态：成功", "bad"),
            tool_result_message("read", true, "secret", "ok"),
            tool_result_message("read", true, "secret", "dup"),
            tool_result_message("bash", true, "secret", "wrong"),
            json!({"role":"assistant","content":"完成","reasoning_content":"private"}),
            tool_result_message("read", true, "secret", "late"),
            json!({"role":"assistant","content":"本轮工具调用概括：\nsecret"}),
            json!({"role":"assistant","content":"会话压缩摘要：\nsecret"}),
            json!({"role":"assistant","content":"工具执行结果：secret"}),
            json!({"role":"assistant","content":omnicrawl_session::INTERRUPTED_TURN_DEFAULT_SUMMARY}),
        ];
        assert_eq!(
            json!(ReviewHistory::from_history(&messages).snapshot()),
            json!([
                {"kind":"assistant","text":"准备"},
                {"kind":"tool_call","tool":"read","arguments":{"path":"ok"}},
                {"kind":"assistant","text":"完成"}
            ])
        );
    }

    #[test]
    fn recent_context_keeps_a_bounded_chronological_suffix() {
        let messages: Vec<_> = (0..40)
            .map(|i| json!({"role":"assistant","content":format!("{i}{}", "中🦀".repeat(300))}))
            .collect();
        let entries = ReviewHistory::from_history(&messages).snapshot();
        assert!(entries.len() > 1 && entries.len() < MAX_ENTRIES);
        assert!(json!(entries).to_string().chars().count() <= MAX_CHARS);
        for (i, entry) in entries.iter().enumerate() {
            let ReviewRecentEntry::Assistant { text } = entry else {
                panic!()
            };
            assert!(text.starts_with(&(40 - entries.len() + i).to_string()));
            assert_eq!(text.chars().count(), 500);
            assert!(text.ends_with('…'));
        }
        let batch: omnicrawl_ipc::ToolBatch =
            serde_json::from_value(json!({"turn_id":"t","step":1,"calls":[]})).unwrap();
        assert!(batch.recent_context.is_empty());
    }
}
