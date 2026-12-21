use serde_json::Value;

#[derive(Default)]
pub struct ResponseMeter {
    pub model: Option<String>,
    pub visible_tokens: Option<u64>,
    pub unsplit_tokens: Option<u64>,
    /// 含推理的输出总量（正文 + 工具调用 + 推理）：只有用量明确拆分推理，或 Gemini 的
    /// 用量元数据给出候选输出与思考计数时才有值。用于覆盖思考文本的全量指纹。
    pub total_tokens: Option<u64>,
    pub completed: bool,
    pub ambiguous: bool,
}

impl ResponseMeter {
    pub(crate) fn observe(&mut self, chunk: &Value) {
        let body = chunk
            .get("response")
            .or_else(|| chunk.get("message"))
            .unwrap_or(chunk);
        if let Some(model) = body
            .get("model")
            .or_else(|| body.get("modelVersion"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(previous) = &self.model {
                self.ambiguous |= previous != model;
            } else {
                self.model = Some(model.to_owned());
            }
        }
        if let Some(choices) = chunk
            .get("choices")
            .or_else(|| chunk.get("candidates"))
            .and_then(Value::as_array)
        {
            self.ambiguous |= choices.len() > 1;
            if let Some(choice) = choices.first() {
                self.ambiguous |= choice.get("index").and_then(Value::as_u64).unwrap_or(0) != 0;
                self.completed |= choice
                    .get("finish_reason")
                    .or_else(|| choice.get("finishReason"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
            }
        }
        self.completed |= matches!(
            chunk.get("type").and_then(Value::as_str),
            Some("response.completed" | "message_stop")
        );
        if let Some(usage) = body.get("usage").filter(|v| v.is_object()) {
            let (visible, total) = output_counts(usage, false);
            self.visible_tokens = visible;
            self.total_tokens = total;
            self.unsplit_tokens = visible
                .is_none()
                .then(|| output_counts(usage, true).0)
                .flatten();
        }
        if let Some(usage) = chunk
            .get("usageMetadata")
            .or_else(|| chunk.get("usage_metadata"))
        {
            self.unsplit_tokens = None;
            let candidates = usage
                .get("candidatesTokenCount")
                .or_else(|| usage.get("candidates_token_count"))
                .and_then(Value::as_u64);
            self.visible_tokens = candidates;
            // Gemini 的候选输出数不含思考，思考计数单独给出时并进全量口径。
            let thoughts = usage
                .get("thoughtsTokenCount")
                .or_else(|| usage.get("thoughts_token_count"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.total_tokens = candidates.map(|count| count + thoughts);
        }
    }
}

/// 解析一份 OpenAI 风格 usage：返回（可见输出，含推理的输出总量）。
///
/// 用量明确拆分推理时，可见输出是「总量 − 推理数」，全量口径可用；
/// 没有推理拆分时全量口径不可用（判断不了总量是否含隐藏推理），
/// 只有 `text_only` 为真才把总量当可见输出。
fn output_counts(usage: &Value, text_only: bool) -> (Option<u64>, Option<u64>) {
    let Some(total) = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
    else {
        return (None, None);
    };
    let mut reasoning = None;
    for value in [
        usage.get("reasoning_tokens"),
        usage.get("output_reasoning_tokens"),
        usage.pointer("/output_tokens_details/reasoning_tokens"),
        usage.pointer("/completion_tokens_details/reasoning_tokens"),
    ]
    .into_iter()
    .flatten()
    {
        let Some(n) = value.as_u64() else {
            return (None, None);
        };
        if reasoning.replace(n).is_some_and(|previous| previous != n) {
            return (None, None);
        }
    }
    if usage
        .pointer("/completion_tokens_details/audio_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        != 0
    {
        return (None, None);
    }
    match reasoning {
        Some(reasoning) if total < reasoning => (None, None),
        Some(reasoning) => (total.checked_sub(reasoning).filter(|n| *n > 0), Some(total)),
        None if text_only => (Some(total), None),
        None => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_meter_requires_explicit_reasoning_split() {
        for usage in [
            json!({"output_tokens":100}),
            json!({"output_tokens":100,"reasoning_tokens":110}),
            json!({"output_tokens":100,"reasoning_tokens":0,"output_tokens_details":{"reasoning_tokens":10}}),
        ] {
            assert_eq!(output_counts(&usage, false), (None, None));
        }
        assert_eq!(
            output_counts(&json!({"output_tokens":105,"reasoning_tokens":5}), false),
            (Some(100), Some(105))
        );
        assert_eq!(
            output_counts(&json!({"completion_tokens":90}), true),
            (Some(90), None)
        );
        let mut m = ResponseMeter::default();
        m.observe(&json!({"type":"response.completed","response":{"model":"H","usage":{"output_tokens":105,"output_tokens_details":{"reasoning_tokens":5}}}}));
        assert_eq!(m.visible_tokens, Some(100));
        assert_eq!(m.total_tokens, Some(105));
        assert!(m.completed && !m.ambiguous);
        assert_eq!(m.model.as_deref(), Some("H"));
    }

    #[test]
    fn missing_reasoning_can_only_use_verified_text_only_counts() {
        let mut m = ResponseMeter::default();
        m.observe(&json!({"usage":{"output_tokens":99}}));
        assert_eq!(
            (m.visible_tokens, m.unsplit_tokens, m.total_tokens),
            (None, Some(99), None)
        );
        m.observe(&json!({"usage":{"output_tokens":99,"reasoning_tokens":101}}));
        assert_eq!(
            (m.visible_tokens, m.unsplit_tokens, m.total_tokens),
            (None, None, None)
        );
    }

    #[test]
    fn model_meter_preserves_chat_finish_until_usage_trailer() {
        let mut m = ResponseMeter::default();
        m.observe(&json!({"model":"L","choices":[{"finish_reason":"stop"}]}));
        m.observe(&json!({"choices":[],"usage":{"completion_tokens":90,"completion_tokens_details":{"reasoning_tokens":0}}}));
        assert!(m.completed && !m.ambiguous);
        assert_eq!(m.visible_tokens, Some(90));
        assert_eq!(m.total_tokens, Some(90));
        m.observe(&json!({"choices":[{},{}]}));
        assert!(m.ambiguous);
    }

    #[test]
    fn gemini_total_tokens_include_thought_count() {
        let mut m = ResponseMeter::default();
        m.observe(&json!({
            "usageMetadata": {"candidatesTokenCount": 20, "thoughtsTokenCount": 7}
        }));
        assert_eq!(m.visible_tokens, Some(20));
        assert_eq!(m.total_tokens, Some(27));
    }
}
