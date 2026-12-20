use serde_json::Value;

#[derive(Default)]
pub struct ResponseMeter {
    pub model: Option<String>,
    pub visible_tokens: Option<u64>,
    pub unsplit_tokens: Option<u64>,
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
            self.visible_tokens = visible_output(usage, false);
            self.unsplit_tokens = self
                .visible_tokens
                .is_none()
                .then(|| visible_output(usage, true))
                .flatten();
        }
        if let Some(usage) = chunk
            .get("usageMetadata")
            .or_else(|| chunk.get("usage_metadata"))
        {
            self.unsplit_tokens = None;
            self.visible_tokens = usage
                .get("candidatesTokenCount")
                .or_else(|| usage.get("candidates_token_count"))
                .and_then(Value::as_u64);
        }
    }
}

fn visible_output(usage: &Value, text_only: bool) -> Option<u64> {
    let total = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))?
        .as_u64()?;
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
        let n = value.as_u64()?;
        if reasoning.replace(n).is_some_and(|previous| previous != n) {
            return None;
        }
    }
    if usage
        .pointer("/completion_tokens_details/audio_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        != 0
    {
        return None;
    }
    if text_only && reasoning.is_none() {
        return Some(total);
    }
    total.checked_sub(reasoning?).filter(|n| *n > 0)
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
            assert_eq!(visible_output(&usage, false), None);
        }
        let mut m = ResponseMeter::default();
        m.observe(&json!({"type":"response.completed","response":{"model":"H","usage":{"output_tokens":105,"output_tokens_details":{"reasoning_tokens":5}}}}));
        assert_eq!(m.visible_tokens, Some(100));
        assert!(m.completed && !m.ambiguous);
        assert_eq!(m.model.as_deref(), Some("H"));
    }

    #[test]
    fn missing_reasoning_can_only_use_verified_text_only_counts() {
        let mut m = ResponseMeter::default();
        m.observe(&json!({"usage":{"output_tokens":99}}));
        assert_eq!((m.visible_tokens, m.unsplit_tokens), (None, Some(99)));
        m.observe(&json!({"usage":{"output_tokens":99,"reasoning_tokens":101}}));
        assert_eq!((m.visible_tokens, m.unsplit_tokens), (None, None));
    }

    #[test]
    fn model_meter_preserves_chat_finish_until_usage_trailer() {
        let mut m = ResponseMeter::default();
        m.observe(&json!({"model":"L","choices":[{"finish_reason":"stop"}]}));
        m.observe(&json!({"choices":[],"usage":{"completion_tokens":90,"completion_tokens_details":{"reasoning_tokens":0}}}));
        assert!(m.completed && !m.ambiguous);
        assert_eq!(m.visible_tokens, Some(90));
        m.observe(&json!({"choices":[{},{}]}));
        assert!(m.ambiguous);
    }
}
