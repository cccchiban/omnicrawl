use super::{model_port::RuntimeBuildKey, *};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};
use tiktoken_rs::{cl100k_base_singleton, o200k_base_singleton, r50k_base_singleton};

const DAY: Duration = Duration::from_secs(86400);
type Ratios = [f64; 3];

#[derive(Deserialize, Default)]
struct Profile {
    provider: String,
    protocol: String,
    model: String,
    base_url: String,
    #[serde(default)]
    text_only_usage: bool,
    #[serde(default)]
    groups: BTreeMap<String, Baseline>,
    #[serde(default)]
    lower_models: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    behavior: Option<Behavior>,
}

#[derive(Deserialize)]
struct Baseline {
    center: Ratios,
    lo: f64,
    hi: f64,
}

#[derive(Deserialize)]
struct Behavior {
    task: String,
    high_error: f64,
    low_error: f64,
}

pub(super) struct Sample {
    model: Option<String>,
    fingerprint: Option<(String, Ratios)>,
}

impl Sample {
    pub(super) fn from_wire(
        reply: &ModelReply,
        meter: &omnicrawl_llm::ResponseMeter,
        text_only: bool,
    ) -> Option<Self> {
        if !meter.completed
            || meter.ambiguous
            || !matches!(
                reply.finish_reason.as_str(),
                "stop" | "completed" | "end_turn" | "STOP" | "tool_calls" | "tool_use"
            )
        {
            return None;
        }
        let text = observed_text(reply);
        // 用量与文本同口径：返回了思考文本就用含推理的总量；思考被隐藏（只报用量不出文本）
        // 时退回可见输出数；没有推理拆分时，只有确认纯正文口径且没观察到推理才用未拆分总数。
        let usage = if reply.reasoning.is_empty() {
            meter
                .visible_tokens
                .or_else(|| meter.unsplit_tokens.filter(|_| text_only))
        } else {
            meter.total_tokens
        };
        let fingerprint = usage
            .filter(|&n| n > 0)
            .and_then(|n| fingerprint(&text, n, reply_task(reply, &text)));
        Some(Self {
            model: meter.model.clone(),
            fingerprint,
        })
    }
}

/// 一次回复里模型经 API 返回的全部可计量文本：正文、思考、每个工具调用的名称与参数 JSON。
///
/// 指纹的分母必须与用量分子覆盖同一批 token：工具调用与思考同样是模型吐出的输出，
/// 一起计量后工具型、思考型回复也能参与检测，不必等到一条纯文本长回复。
fn observed_text(reply: &ModelReply) -> String {
    let mut text = String::new();
    for part in [reply.content.as_str(), reply.reasoning.as_str()] {
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(part);
    }
    for call in &reply.tool_calls {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&call.name);
        if let Ok(arguments) = serde_json::to_string(&call.arguments) {
            text.push(' ');
            text.push_str(&arguments);
        }
    }
    text
}

/// 回复的任务类型（分组维度）：工具调用、JSON 文档与普通文本分开计票。
fn reply_task(reply: &ModelReply, text: &str) -> &'static str {
    if !reply.tool_calls.is_empty() {
        "tool"
    } else if is_json_document(&reply.content) {
        "json"
    } else if text.contains("```") {
        "code"
    } else {
        "text"
    }
}

fn is_json_document(text: &str) -> bool {
    let trimmed = text.trim();
    (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
}

fn fingerprint(text: &str, usage: u64, task: &str) -> Option<(String, Ratios)> {
    if !(64..=262144).contains(&text.len()) {
        return None;
    }
    let counts = [
        o200k_base_singleton(),
        cl100k_base_singleton(),
        r50k_base_singleton(),
    ]
    .map(|bpe| bpe.encode_ordinary(text).len());
    if counts.iter().any(|&n| n < 64) {
        return None;
    }
    let chinese = text
        .chars()
        .filter(|c| matches!(*c, '\u{3400}'..='\u{9fff}'))
        .count();
    let language = if chinese * 5 >= text.chars().count() {
        "zh"
    } else {
        "other"
    };
    let size = if counts[0] < 512 { "short" } else { "long" };
    Some((
        format!("{language}-{task}-{size}"),
        counts.map(|n| usage as f64 / n as f64),
    ))
}

fn median<const N: usize>(mut values: [f64; N]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[N / 2]
}

#[derive(Default)]
struct Window {
    votes: VecDeque<(Instant, i8)>,
    alert: bool,
}

impl Window {
    fn expire(&mut self, now: Instant) {
        self.votes.retain(|(at, _)| now.duration_since(*at) < DAY);
    }

    fn push(&mut self, now: Instant, vote: i8) {
        self.expire(now);
        if self.votes.len() == 5 {
            self.votes.pop_front();
        }
        self.votes.push_back((now, vote));
        if self.votes.len() == 5 {
            if self.votes.iter().all(|&(_, v)| v == 0) {
                self.alert = false;
            }
            if [-1, 1]
                .iter()
                .any(|d| self.votes.iter().filter(|(_, v)| v == d).count() >= 4)
            {
                self.alert = true;
            }
        }
    }

    fn status(&self) -> u8 {
        if self.alert {
            2
        } else {
            u8::from(self.votes.iter().any(|&(_, v)| v == 1 || v == -1))
        }
    }
}

#[derive(Default)]
struct Group {
    initial: Vec<Ratios>,
    local: Option<Baseline>,
    window: Window,
}

impl Group {
    fn observe(&mut self, now: Instant, ratios: Ratios, trusted: Option<&Baseline>) {
        let Some(base) = trusted.or(self.local.as_ref()) else {
            self.initial.push(ratios);
            if self.initial.len() == 5 {
                let center = std::array::from_fn(|j| {
                    median::<5>(std::array::from_fn(|i| self.initial[i][j]))
                });
                self.local = Some(Baseline {
                    center,
                    lo: 0.90,
                    hi: 1.10,
                });
                self.initial.clear();
            }
            return;
        };
        if !(0.0 < base.lo
            && base.lo < 1.0
            && 1.0 < base.hi
            && base.center.iter().all(|&v| v > 0.0))
        {
            return;
        }
        let score = median::<3>(std::array::from_fn(|j| ratios[j] / base.center[j]));
        self.window.push(
            now,
            if score < base.lo {
                -1
            } else if score > base.hi {
                1
            } else {
                0
            },
        );
    }
}

#[derive(Default)]
struct Batches {
    start: Option<Instant>,
    previous: Option<(Instant, i8)>,
    count: usize,
    errors: usize,
    alert: bool,
}

impl Batches {
    fn observe(&mut self, now: Instant, error: bool, profile: &Behavior) {
        let (h, l) = (profile.high_error, profile.low_error);
        if !(0.0 < h && h < l && l < 1.0) {
            return;
        }
        if self
            .start
            .is_some_and(|at| now.duration_since(at) >= DAY * 7)
        {
            *self = Self {
                alert: self.alert,
                ..Self::default()
            };
        }
        let start = *self.start.get_or_insert(now);
        self.count += 1;
        self.errors += usize::from(error);
        if self.count < 50 {
            return;
        }
        let score = self.errors as f64 * (l / h).ln()
            + (50 - self.errors) as f64 * ((1.0 - l) / (1.0 - h)).ln();
        let direction = if score >= 4.0 {
            1
        } else if score <= -4.0 {
            -1
        } else {
            0
        };
        if direction != 0
            && self
                .previous
                .is_some_and(|(at, d)| d == direction && now.duration_since(at) < DAY * 7)
        {
            self.alert = direction == 1;
        }
        self.previous = Some((start, direction));
        self.start = None;
        self.count = 0;
        self.errors = 0;
    }
}

pub(super) fn behavior_sample(
    reply: &ModelReply,
    input: &ChatRequestInput<'_>,
) -> Option<(&'static str, bool)> {
    if input.options.tool_choice == "required" && !input.tools.is_empty() {
        let failed = reply.tool_calls.is_empty()
            || reply.tool_calls.iter().any(|call| {
                let Some(tool) = input.tools.iter().find(|tool| tool.name == call.name) else {
                    return true;
                };
                !omnicrawl_controllers::tool_args::validate_tool_arguments(
                    &json!(tool.parameters).to_string(),
                    &json!(call.arguments),
                )
                .is_empty()
            });
        return Some(("required_tool", failed));
    }
    if reply.tool_calls.is_empty()
        && input
            .options
            .provider_options
            .get("response_format")
            .and_then(|format| format.get("type"))
            .and_then(Value::as_str)
            == Some("json_object")
    {
        return Some((
            "json_object",
            !serde_json::from_str::<Value>(&reply.content).is_ok_and(|v| v.is_object()),
        ));
    }
    None
}

#[derive(Default)]
pub(super) struct Detector {
    profile: Profile,
    groups: BTreeMap<String, Group>,
    models: Window,
    batches: Batches,
    options: Option<(String, Option<f64>, Option<u32>, String)>,
}

impl Detector {
    pub(super) fn load(key: &RuntimeBuildKey) -> Self {
        let path =
            omnicrawl_config::core::runtime::user_config_dir(&ConfigEnvironment::from_process())
                .join("model-health-v1.json");
        let profile = std::fs::read(path)
            .ok()
            .and_then(|data| serde_json::from_slice::<Vec<Profile>>(&data).ok())
            .and_then(|profiles| {
                profiles.into_iter().find(|p| {
                    p.model == key.model
                        && p.base_url == key.base_url
                        && p.protocol == key.protocol
                        && p.provider == key.provider
                })
            })
            .unwrap_or_default();
        Self {
            profile,
            ..Self::default()
        }
    }

    pub(super) fn text_only_usage(&self) -> bool {
        self.profile.text_only_usage
    }

    pub(super) fn update(
        &mut self,
        sample: Option<Sample>,
        behavior: Option<(&str, bool)>,
        options: &GenerationOptions,
    ) -> u8 {
        let current = (
            options.reasoning_effort.clone(),
            options.temperature,
            options.max_output_tokens,
            options.tool_choice.clone(),
        );
        if self.options.as_ref() != Some(&current) {
            self.options = Some(current);
            self.groups.clear();
            self.models = Window::default();
            self.batches = Batches::default();
        }
        let now = Instant::now();
        let p = &self.profile;
        if let Some(sample) = sample {
            if let Some((key, ratios)) = sample.fingerprint {
                self.groups.entry(key.clone()).or_default().observe(
                    now,
                    ratios,
                    p.groups.get(&key),
                );
            }
            if !p.lower_models.is_empty() {
                let vote = match sample.model {
                    Some(id) if id == p.model || p.aliases.contains(&id) => 0,
                    Some(id) if p.lower_models.contains(&id) => 1,
                    _ => 2, // 未知票占窗口，但不能解除报警。
                };
                self.models.push(now, vote);
            }
            if let (Some(config), Some((task, error))) = (&p.behavior, behavior) {
                if config.task == task {
                    self.batches.observe(now, error, config);
                }
            }
        }
        self.models.expire(now);
        let mut status = self.models.status();
        for group in self.groups.values_mut() {
            group.window.expire(now);
            status = status.max(group.window.status());
        }
        if self.batches.alert {
            return 2;
        }
        if self
            .batches
            .previous
            .is_some_and(|(at, d)| d == 1 && now.duration_since(at) < DAY * 7)
        {
            status = status.max(1);
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted() -> Detector {
        let profile = serde_json::from_value(json!({
            "provider":"openai", "protocol":"openai_responses", "base_url":"", "model":"H",
            "lower_models":["L"], "aliases":["H-v1"],
            "groups":{"zh-text-short":{"center":[1.0,0.8,1.25],"lo":0.9,"hi":1.1}},
            "behavior":{"task":"required_tool", "high_error":0.02,"low_error":0.12}
        }))
        .unwrap();
        Detector {
            profile,
            ..Detector::default()
        }
    }

    fn sample(id: &str, ratio: Option<f64>) -> Option<Sample> {
        Some(Sample {
            model: Some(id.into()),
            fingerprint: ratio.map(|r| ("zh-text-short".into(), [r, 0.8 * r, 1.25 * r])),
        })
    }

    #[test]
    fn verified_baseline_replays_middle_of_conversation_and_recovers() {
        let mut detector = trusted();
        let options = GenerationOptions::default();
        for r in [1.0, 0.9, 1.1, 0.95, 1.0] {
            assert_eq!(detector.update(sample("H", Some(r)), None, &options), 0);
        }
        for (r, expected) in [
            (Some(0.80), 1),
            (Some(0.83), 1),
            (None, 1),
            (Some(0.98), 1),
            (Some(0.84), 1),
            (Some(0.81), 2),
        ] {
            assert_eq!(detector.update(sample("H", r), None, &options), expected);
        }
        for expected in [2, 2, 2, 2, 0] {
            assert_eq!(
                detector.update(sample("H", Some(1.0)), None, &options),
                expected
            );
        }
    }

    #[test]
    fn votes_need_one_direction_and_expiry_does_not_clear_alert() {
        let mut w = Window::default();
        let now = Instant::now();
        for v in [1, -1, 1, -1, 1] {
            w.push(now, v);
        }
        assert_eq!(w.status(), 1);
        w.expire(now + DAY);
        assert_eq!(w.status(), 0);
        for v in [1, 0, 1, 1, 1] {
            w.push(now + DAY, v);
        }
        w.expire(now + DAY * 2);
        assert_eq!(w.status(), 2);
    }

    #[test]
    fn missing_model_does_not_vote_high_and_switching_settings_resets() {
        let mut detector = trusted();
        let mut options = GenerationOptions::default();
        for (id, expected) in [("L", 1), ("L", 1), ("unknown", 1), ("L", 1), ("L", 2)] {
            assert_eq!(detector.update(sample(id, None), None, &options), expected);
        }
        for _ in 0..6 {
            assert_eq!(detector.update(sample("unknown", None), None, &options), 2);
        }
        for expected in [2, 2, 2, 2, 0] {
            assert_eq!(
                detector.update(sample("H-v1", None), None, &options),
                expected
            );
        }
        assert_eq!(detector.update(sample("L", None), None, &options), 1);
        options.reasoning_effort = "high".into();
        assert_eq!(detector.update(None, None, &options), 0);
    }

    #[test]
    fn two_disjoint_batches_are_required_in_both_directions() {
        let mut detector = trusted();
        let options = GenerationOptions::default();
        for (errors, expected) in [(5, 1), (4, 0), (5, 1), (6, 2), (0, 2), (0, 0)] {
            let mut status = 0;
            for i in 0..50 {
                status = detector.update(
                    sample("H", None),
                    Some(("required_tool", i < errors)),
                    &options,
                );
            }
            assert_eq!(status, expected);
        }
    }

    #[test]
    fn truncated_reply_cannot_supply_fingerprint_but_tool_call_can() {
        let mut reply = omnicrawl_protocol::aggregate_stream_events([ModelStreamEvent::TextDelta(
            omnicrawl_protocol::TextDelta::new("word ".repeat(120)),
        )]);
        let meter = omnicrawl_llm::ResponseMeter {
            visible_tokens: Some(120),
            total_tokens: Some(120),
            completed: true,
            ..Default::default()
        };
        reply.finish_reason = "length".into();
        assert!(Sample::from_wire(&reply, &meter, false).is_none());
        reply.finish_reason = "tool_calls".into();
        reply
            .tool_calls
            .push(omnicrawl_protocol::ToolCallBlock::new(
                "id",
                "read",
                Map::new(),
            ));
        let sample = Sample::from_wire(&reply, &meter, false).unwrap();
        let (key, _) = sample.fingerprint.expect("工具调用回复也该参与指纹检测");
        assert!(key.contains("-tool-"), "{key}");
    }

    #[test]
    fn reasoning_and_tool_arguments_count_together_with_total_usage() {
        let arguments = json!({"command": "echo hello world && git status --short"});
        let reply = omnicrawl_protocol::aggregate_stream_events([
            ModelStreamEvent::TextDelta(omnicrawl_protocol::TextDelta::new("ok")),
            ModelStreamEvent::ReasoningDelta(omnicrawl_protocol::ReasoningDelta::new(
                "think ".repeat(100),
            )),
            ModelStreamEvent::ToolCallCompleted(omnicrawl_protocol::ToolCallCompleted::new(
                "id-1",
                "bash",
                arguments.as_object().unwrap().clone(),
            )),
        ]);
        let text = observed_text(&reply);
        assert!(text.contains("think think"), "思考文本应进入计量文本");
        assert!(
            text.contains("bash {"),
            "工具名与参数 JSON 应进入计量文本：{text}"
        );
        assert!(text.contains("echo hello world"), "工具命令应进入计量文本");
        let counts = o200k_base_singleton().encode_ordinary(&text).len();
        assert!(counts >= 64);
        let meter = omnicrawl_llm::ResponseMeter {
            visible_tokens: Some(100),
            total_tokens: Some(400),
            completed: true,
            ..Default::default()
        };
        let (key, ratios) = Sample::from_wire(&reply, &meter, false)
            .unwrap()
            .fingerprint
            .unwrap();
        assert!(key.contains("-tool-"), "{key}");
        assert!(
            (ratios[0] - 400.0 / counts as f64).abs() < 1e-9,
            "有思考文本时用含推理总量"
        );
    }

    #[test]
    fn hidden_reasoning_falls_back_to_visible_usage() {
        // 用量报告了推理数但回复没有思考文本（隐藏推理）：只能用可见输出数，不能把总量算进去。
        let reply = omnicrawl_protocol::aggregate_stream_events([ModelStreamEvent::TextDelta(
            omnicrawl_protocol::TextDelta::new("word ".repeat(120)),
        )]);
        let counts = o200k_base_singleton()
            .encode_ordinary(&observed_text(&reply))
            .len();
        let meter = omnicrawl_llm::ResponseMeter {
            visible_tokens: Some(100),
            total_tokens: Some(400),
            completed: true,
            ..Default::default()
        };
        let (_, ratios) = Sample::from_wire(&reply, &meter, false)
            .unwrap()
            .fingerprint
            .unwrap();
        assert!((ratios[0] - 100.0 / counts as f64).abs() < 1e-9);
    }

    #[test]
    fn json_document_gets_its_own_task_group() {
        let items: Vec<Value> = (0..40)
            .map(|i| json!({"id": i, "name": format!("item-{i}"), "ok": true}))
            .collect();
        let content = json!({"items": items}).to_string();
        let reply = omnicrawl_protocol::aggregate_stream_events([ModelStreamEvent::TextDelta(
            omnicrawl_protocol::TextDelta::new(content),
        )]);
        let meter = omnicrawl_llm::ResponseMeter {
            visible_tokens: Some(300),
            total_tokens: Some(300),
            completed: true,
            ..Default::default()
        };
        let (key, _) = Sample::from_wire(&reply, &meter, false)
            .unwrap()
            .fingerprint
            .expect("JSON 文档应参与指纹检测");
        assert!(key.contains("-json-"), "{key}");
    }
}
