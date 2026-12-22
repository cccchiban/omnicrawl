//! `omnicrawl/agent/controllers/turn/compaction.py` 的会话与记忆编排。
//!
//! 顺序与 Python 一致：测量 → 触发判定 → 摘要 → 归档被压缩窗口 → 落盘压缩事件与摘要 →
//! 记忆回写与自动召回 → 重建运行期历史 → 生成可见的压缩边界提示。

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use omnicrawl_controllers::compression::{
    collect_assistant_replies, collect_tool_calls, join_tool_and_summary_sections,
    saved_tokens_notice, DualCompactionInput, DualCompactionPort, ToolCompactionInput,
    ToolCompactionPort,
};
use omnicrawl_controllers::context_compaction::{
    estimate_messages_tokens, ContextCompactionService, MeasureInput, SourceEvent, TokenUsageSample,
};
use omnicrawl_controllers::context_compaction::{event_to_model_message, latest_final_reply_event};
use omnicrawl_controllers::shared::CONTEXT_OVERFLOW_RECOVERY_PROMPT;
use omnicrawl_controllers::turn::compaction::{
    archive_compacted_event_ids, compaction_memory_requests, compaction_recall_event_payload,
    compaction_recall_hits, compaction_recall_query, compaction_recall_text,
    format_compaction_notice, format_compaction_savings_option, RECALL_MAX_RESULTS,
};
use omnicrawl_session::{
    project_compaction_boundary_history, utc_now, MemoryStore, SessionEvent, SessionStore,
};

/// 压缩策略与阈值：对应 Python 的 `config.context_compaction` 加模型上下文窗口。
#[derive(Debug, Clone)]
pub struct CompactionConfig {
    pub native_gpt: bool,
    pub recent_turns: i64,
    pub target_summary_tokens: i64,
    pub next_user_reserve_tokens: i64,
    pub trigger_context_tokens: i64,
    pub context_window_tokens: i64,
    pub emergency_context_ratio: f64,
    pub reasoning_effort: String,
    pub preserve_exact_evidence: bool,
    pub archive_compacted_events: bool,
    pub auto_memory_recall: bool,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            native_gpt: true,
            recent_turns: 3,
            target_summary_tokens: 2000,
            next_user_reserve_tokens: 4000,
            trigger_context_tokens: 100_000,
            context_window_tokens: 128_000,
            emergency_context_ratio: 0.9,
            reasoning_effort: "medium".to_string(),
            preserve_exact_evidence: true,
            archive_compacted_events: true,
            auto_memory_recall: true,
        }
    }
}

/// 一次回合结束边界的事实源，由宿主提供。
pub struct TurnBoundary<'a> {
    pub session_id: &'a str,
    pub system_prompt: &'a str,
    pub context_messages: &'a [Value],
    pub history_messages: &'a [Value],
    pub tool_schemas: &'a [Value],
    pub usage: TokenUsageSample,
    pub last_request_input_tokens: i64,
    /// 工作区根：双段压缩的原文落盘到它下面的临时目录。
    pub workspace_root: &'a str,
    /// 本轮任务文本：作为两段压缩请求的任务背景。
    pub task_hint: &'a str,
}

/// 回合结束边界的处理结果。
#[derive(Debug, Clone, Default)]
pub struct AfterTurnReport {
    pub measurement_payload: Value,
    pub compacted: bool,
    /// 会话区计量行（按链路顺序）：工具段一行、非工具段一行，没有净省的段不出现。
    pub notices: Vec<String>,
    /// 压缩发生时的运行期历史（摘要 + 召回注入 + 保留窗口）。
    pub history: Option<Vec<Value>>,
    pub diagnostic: String,
    /// 摘要正文（`compact_summary` 载荷的 `content`）：显式压缩要回给客户端。
    pub summary: String,
}

/// 工具段压缩的产出与计量事实。
struct ToolSegment {
    /// 概括正文（含末尾的落盘说明）。
    text: String,
    /// 工具段净省量的会话区计量；没有净省时为 `None`。
    notice: Option<String>,
    /// 被概括原文的 Token 估算：非工具段计量要从压缩前上下文里扣掉它。
    raw_tokens: i64,
}

/// 逐事件价格账：按模型可见投影计价，供预算测量与范围选择共用。
///
/// 顺序即模型可见顺序；非模型上下文事件（淘汰标注、压缩记账等）不入账。
fn metered_nodes(
    events: &[SourceEvent],
) -> Vec<omnicrawl_controllers::context_compaction::TokenNode> {
    events
        .iter()
        .filter(|event| {
            matches!(
                event.event_type.as_str(),
                "user_message"
                    | "assistant_message"
                    | "tool_call_requested"
                    | "tool_call_denied"
                    | "tool_result"
                    | "compact_summary"
            )
        })
        .map(
            |event| omnicrawl_controllers::context_compaction::TokenNode {
                event_id: event.event_id.clone(),
                event_type: event.event_type.clone(),
                tokens: omnicrawl_controllers::context_compaction::event_tokens(
                    event,
                    &omnicrawl_controllers::context_compaction::text_tokens,
                ),
            },
        )
        .collect()
}

/// 被概括工具事件在上下文里的 Token 估算：与「压缩前上下文」同一套折算。
fn tool_events_tokens(events: &[SourceEvent]) -> i64 {
    let messages: Vec<Value> = events
        .iter()
        .filter(|event| {
            matches!(
                event.event_type.as_str(),
                "tool_call_requested" | "tool_result" | "tool_call_denied"
            )
        })
        .filter_map(event_to_model_message)
        .collect();
    omnicrawl_controllers::context_compaction::estimate_messages_tokens(&messages)
}

/// 上下文压缩驱动：测量、压缩、归档、记忆回写、自动召回与历史重建。
pub struct CompactionDriver {
    store: Arc<SessionStore>,
    service: ContextCompactionService,
    config: CompactionConfig,
    memory: Option<MemoryStore>,
    /// 阈值触发的工具段压缩端口：接上时先压工具调用，再交给上下文压缩压非工具部分。
    tools: Option<Box<dyn ToolCompactionPort>>,
    /// 保留的双段压缩端口（工具段 + 模型回复段并发）：当前压缩链不接它，实现保留备用。
    dual: Option<Box<dyn DualCompactionPort>>,
    /// 压缩开始前的回调：工具段在请求发出前触发（非工具段那条由服务自己触发）。
    progress: Option<std::rc::Rc<dyn Fn()>>,
}

impl CompactionDriver {
    pub fn new(
        store: Arc<SessionStore>,
        service: ContextCompactionService,
        config: CompactionConfig,
    ) -> Self {
        Self {
            store,
            service,
            config,
            memory: None,
            tools: None,
            dual: None,
            progress: None,
        }
    }

    /// 压缩开始前的回调：接上后工具段压缩也会在请求发出前报一次进度。
    pub fn with_progress(mut self, progress: std::rc::Rc<dyn Fn()>) -> Self {
        self.progress = Some(progress);
        self
    }

    /// 通报一次「即将开始压缩」。
    fn notify_progress(&self) {
        if let Some(progress) = self.progress.as_ref() {
            progress();
        }
    }

    /// 记忆落点：会话级记忆（缺省时由宿主换成项目级）。
    pub fn with_memory(mut self, memory: MemoryStore) -> Self {
        self.memory = Some(memory);
        self
    }

    /// 工具段压缩端口：接上后阈值触发先压工具调用，非工具部分仍走上下文压缩。
    pub fn with_tool_compaction(mut self, tools: Box<dyn ToolCompactionPort>) -> Self {
        self.tools = Some(tools);
        self
    }

    /// 保留的双段压缩端口（工具段 + 模型回复段并发）：当前压缩链不接它。
    pub fn with_dual_compaction(mut self, dual: Box<dyn DualCompactionPort>) -> Self {
        self.dual = Some(dual);
        self
    }

    /// 阈值触发的工具段压缩：整轮工具调用压成一段，供与摘要段拼接。
    ///
    /// 失败（端口不可用、没有可压调用、请求失败）返回 `None`：拼装退回「只有摘要段」，
    /// 压缩不会因为少了一段而整体失败。
    fn tool_segment(
        &self,
        boundary: &TurnBoundary<'_>,
        events: &[SourceEvent],
    ) -> Option<ToolSegment> {
        let tools = self.tools.as_ref()?;
        let calls = collect_tool_calls(events);
        if calls.is_empty() {
            return None;
        }
        // 工具段请求是这条链路里的秒级操作：发出去之前先报一次进度。
        self.notify_progress();
        let input = ToolCompactionInput {
            tool_calls: calls,
            task_hint: boundary.task_hint.to_string(),
            workspace_root: boundary.workspace_root.to_string(),
            session_id: boundary.session_id.to_string(),
        };
        match tools.compact(&input) {
            Ok(output) if !output.text.trim().is_empty() => Some(ToolSegment {
                notice: saved_tokens_notice(output.raw_chars, output.summary_chars),
                // 工具段参与「非工具段净省」的扣减：它的原文已不再由摘要承担。
                // 口径与压缩前后一致（同一个估算器），否则两行相加不等于整链净省。
                raw_tokens: tool_events_tokens(events),
                text: output.text,
            }),
            Ok(_) => None,
            Err(detail) => {
                eprintln!("[kernel] 工具段压缩失败，本回合只注入摘要段：{detail}");
                None
            }
        }
    }

    /// 阈值触发的双段压缩：两段正文拼接后作为一条 assistant 消息注入历史。
    ///
    /// 历史整体清空、只保留最后一段模型输出（结果报告）：用户要求「最后一段模型输出不被压缩
    /// 并且带进上下文的最后一段」。
    fn dual_compaction_history(
        &self,
        boundary: &TurnBoundary<'_>,
        events: &[SourceEvent],
        report: &mut AfterTurnReport,
    ) -> Result<bool, String> {
        let Some(dual) = self.dual.as_ref() else {
            return Ok(false);
        };
        // 两段摘要请求是这条路径上的秒级操作：发出去之前先报一次进度。
        self.notify_progress();
        let input = DualCompactionInput {
            tool_calls: collect_tool_calls(events),
            replies: collect_assistant_replies(events),
            task_hint: boundary.task_hint.to_string(),
            workspace_root: boundary.workspace_root.to_string(),
            session_id: boundary.session_id.to_string(),
        };
        let output = match dual.compact(&input) {
            Ok(output) => output,
            Err(detail) => {
                report.diagnostic = detail;
                return Ok(false);
            }
        };
        // 历史只留两段：拼接后的压缩正文，以及压缩触发前最后一段模型输出（结果报告）。
        let mut history: Vec<Value> = vec![json!({"role": "assistant", "content": output.text})];
        if let Some(final_reply) = latest_final_reply_event(events) {
            if let Some(message) = event_to_model_message(final_reply) {
                history.push(message);
            }
        }
        report.compacted = true;
        report.history = Some(history);
        report.summary = String::new();
        Ok(true)
    }

    /// 回合结束边界：实际上下文达到阈值时压缩，并返回可见提示与重建后的历史。
    ///
    /// 链路顺序（用户指定）：决策模型淘汰（已在回合收尾先做过）→ 工具调用压缩 →
    /// 非工具部分交给上下文压缩 → 两段拼接成一条 assistant 消息注入历史。
    pub fn after_turn(&self, boundary: &TurnBoundary<'_>) -> Result<AfterTurnReport, String> {
        // 事件流在这里读一次，压缩全链路（测量、摘要、归档、历史重建）共用它。
        let events = self
            .store
            .read_active_events(boundary.session_id)
            .map_err(|error| error.message().to_string())?;
        let source_events = to_source_events(&events);
        let measure = MeasureInput {
            system_prompt: boundary.system_prompt.to_string(),
            context_messages: boundary.context_messages.to_vec(),
            history_messages: boundary.history_messages.to_vec(),
            tool_schemas: boundary.tool_schemas.to_vec(),
            recent_turns: self.config.recent_turns,
            target_summary_tokens: self.config.target_summary_tokens,
            next_user_reserve_tokens: self.config.next_user_reserve_tokens,
            trigger_context_tokens: self.config.trigger_context_tokens,
            context_window_tokens: self.config.context_window_tokens,
            usage: boundary.usage,
            provider_input_tokens: std::cmp::max(0, boundary.last_request_input_tokens),
            emergency_context_ratio: self.config.emergency_context_ratio,
            nodes: metered_nodes(&source_events),
        };
        // 工具段必须赶在摘要请求之前发出（用户指定的顺序），因此用一次性槽把它接进
        // 服务层的「决策之后、摘要请求之前」钩子，而不是在 `after_complete_turn` 返回后才压。
        let segment_slot: std::cell::RefCell<Option<ToolSegment>> = std::cell::RefCell::new(None);
        let outcome = self
            .service
            .after_complete_turn_with_pre_compaction(
                &source_events,
                measure,
                self.config.reasoning_effort.as_str(),
                self.config.preserve_exact_evidence,
                &|| {
                    *segment_slot.borrow_mut() = self.tool_segment(boundary, &source_events);
                },
            )
            .map_err(|error| error.message().to_string())?;
        let mut report = AfterTurnReport {
            measurement_payload: outcome.measurement_payload.clone(),
            diagnostic: outcome.diagnostic.clone(),
            ..AfterTurnReport::default()
        };
        // 接上双段端口后阈值触发走的是另一条产出口径（工具段 + 回复段并发，不请求结构化摘要）。
        if self.dual.is_some() {
            let triggered = report
                .measurement_payload
                .get("trigger_reached")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !triggered || !self.dual_compaction_history(boundary, &source_events, &mut report)? {
                report.history = None;
            }
            self.append_event(
                boundary.session_id,
                "context_compaction_measurement",
                &report.measurement_payload,
            )?;
            return Ok(report);
        }
        let segment = segment_slot.into_inner();

        let Some(compact_payload) = outcome.compact_payload.clone() else {
            // 未触发压缩的回合同样写入测量事件：转录与投影依赖逐回合的上下文计量。
            self.append_event(
                boundary.session_id,
                "context_compaction_measurement",
                &report.measurement_payload,
            )?;
            if outcome.fallback_required {
                // 模型摘要失败：记一条失败事件，让转录留下「本回合曾经尝试压缩」。
                self.append_event(
                    boundary.session_id,
                    "context_compaction_failed",
                    &json!({"mode": "automatic_model", "reason": outcome.diagnostic}),
                )?;
            }
            // 工具段已经压好、摘要段却失败：整条链按未压缩处理。只把工具段写进会话区、
            // 却不动模型上下文，会出现「报了省 N Token 但上下文没变」的矛盾。
            return Ok(report);
        };

        self.apply_compaction(
            boundary.session_id,
            &events,
            &compact_payload,
            boundary.history_messages,
            &mut report,
            segment,
        )?;
        Ok(report)
    }

    /// 显式压缩（`session.compact` 命令）：不做阈值判定，直接请求一次模型摘要。
    ///
    /// 与回合结束边界的差别只有触发方式；载荷落盘、归档、记忆回写、召回与历史重建共用
    /// [`CompactionDriver::apply_compaction`]，两条路径不会漂移。摘要在 `report.summary`。
    pub fn manual_compact(&self, session_id: &str) -> Result<AfterTurnReport, String> {
        let events = self
            .store
            .read_active_events(session_id)
            .map_err(|error| error.message().to_string())?;
        let outcome = self
            .service
            .manual_compact(
                &to_source_events(&events),
                self.config.target_summary_tokens,
                self.config.reasoning_effort.as_str(),
                self.config.preserve_exact_evidence,
            )
            .map_err(|error| error.message().to_string())?;

        let mut report = AfterTurnReport {
            measurement_payload: outcome.measurement_payload.clone(),
            diagnostic: outcome.diagnostic.clone(),
            ..AfterTurnReport::default()
        };
        let Some(compact_payload) = outcome.compact_payload.clone() else {
            let reason = if outcome.diagnostic.is_empty() {
                "当前会话内容太少，暂不需要压缩。".to_string()
            } else {
                outcome.diagnostic.clone()
            };
            // 与 Python 的 `manual_model` 模式一致：失败也留事件，便于诊断。
            self.append_event(
                session_id,
                "context_compaction_failed",
                &json!({"mode": "manual_model", "reason": reason}),
            )?;
            return Err(reason);
        };
        self.apply_compaction(
            session_id,
            &events,
            &compact_payload,
            &[],
            &mut report,
            None,
        )?;
        Ok(report)
    }

    /// 压缩载荷的收尾：归档、事件、记忆回写、召回、历史重建与提示文案。
    ///
    /// `history_messages` 只在测量载荷缺少 `estimated_next_input_tokens` 时用于估算压缩前的
    /// Token 数（回合结束边界传当轮历史；显式压缩没有当轮历史，传空）。
    ///
    /// `segment` 是本轮先压好的工具段：它与摘要段拼成一条 assistant 消息进历史，
    /// 并各自记一行会话区计量（没有净省的段不记）。
    fn apply_compaction(
        &self,
        session_id: &str,
        events: &[SessionEvent],
        compact_payload: &Value,
        history_messages: &[Value],
        report: &mut AfterTurnReport,
        segment: Option<ToolSegment>,
    ) -> Result<(), String> {
        let mut payload = compact_payload.as_object().cloned().unwrap_or_default();
        // 归档被压缩窗口的原始事件（二级存储），并把 archive_id 回写事件。
        if let Some((archive_id, archived_count)) =
            self.archive_events(session_id, &payload, events)?
        {
            payload.insert("archive_id".to_string(), Value::from(archive_id.clone()));
            if let Some(measurement) = report.measurement_payload.as_object_mut() {
                measurement.insert("archive_id".to_string(), Value::from(archive_id));
                measurement.insert(
                    "archived_event_count".to_string(),
                    Value::from(archived_count),
                );
            }
        }
        if let Some(coverage) = payload.get("coverage").cloned() {
            if coverage.is_object() {
                if let Some(measurement) = report.measurement_payload.as_object_mut() {
                    measurement.insert("coverage".to_string(), coverage);
                }
            }
        }
        let payload = Value::Object(payload);
        self.append_event(
            session_id,
            "context_compaction_measurement",
            &report.measurement_payload,
        )?;
        self.append_event(session_id, "compact_summary", &payload)?;
        self.write_memories(&payload);
        let recall_text = self.remember_recall(&payload, session_id);
        let history = self.rebuild_history(&payload, events, recall_text.as_deref());
        let summary_text = payload
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let before_tokens = report
            .measurement_payload
            .get("estimated_next_input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| estimate_messages_tokens(history_messages));

        // 两段拼接：摘要边界的第一条消息就是摘要本身，把它的正文换成「工具段 + 摘要段」，
        // 保留窗口与召回注入照旧接在后面（用户要求两段拼成一条 assistant 消息）。
        //
        // 只在工具段**确实压小**时才拼进去：否则这一步会把上下文变长，而「压缩」不该让
        // 上下文变大——这也是它的计量行不出现的那种情形。
        let segment = segment.filter(|segment| segment.notice.is_some());
        let tool_notice = segment.as_ref().and_then(|segment| segment.notice.clone());
        let tool_raw_tokens = segment
            .as_ref()
            .map(|segment| segment.raw_tokens)
            .unwrap_or(0);
        let history = match segment {
            Some(segment) => match join_tool_and_summary_sections(&segment.text, &summary_text) {
                Some(joined) => {
                    let mut combined: Vec<Value> = history;
                    if let Some(first) = combined.first_mut() {
                        if let Some(object) = first.as_object_mut() {
                            object.insert("content".to_string(), Value::from(joined));
                        }
                    }
                    combined
                }
                // 摘要为空：没有可拼接的第二段，历史保持摘要边界原样。
                None => history,
            },
            None => history,
        };
        // 非工具段只报自己省下的那一份：从压缩前扣掉工具段原文，两行相加才等于整链净省。
        let after_tokens = estimate_messages_tokens(&history);
        let summary_saved = (before_tokens - tool_raw_tokens) - after_tokens;
        let mut notices: Vec<String> = Vec::new();
        if let Some(text) = tool_notice {
            notices.push(text);
        }
        if let Some(text) = format_compaction_savings_option(summary_saved) {
            notices.push(text);
        }
        report.notices = notices;
        report.summary = summary_text;
        report.history = Some(history);
        report.compacted = true;
        Ok(())
    }

    /// 上下文超限后的恢复：压缩当前未完成回合，返回可直接重试的历史。
    ///
    /// 与回合结束边界不同：这里额外落「恢复提示」用户消息与
    /// `context_overflow_recovery` 事件，历史末尾追加该提示，让模型基于摘要继续。
    pub fn recover_after_overflow(
        &self,
        session_id: &str,
        previous_history: &[Value],
    ) -> Result<AfterTurnReport, String> {
        self.compact_incomplete_turn(session_id, previous_history, "context_overflow_recovery")
    }

    pub fn compact_incomplete_turn(
        &self,
        session_id: &str,
        previous_history: &[Value],
        reason: &str,
    ) -> Result<AfterTurnReport, String> {
        let events = self
            .store
            .read_active_events(session_id)
            .map_err(|error| error.message().to_string())?;
        let outcome = self
            .service
            .recover_from_context_overflow(
                &to_source_events(&events),
                self.config.target_summary_tokens,
                &self.config.reasoning_effort,
                self.config.preserve_exact_evidence,
            )
            .map_err(|error| error.message().to_string())?;
        let Some(compact_payload) = outcome.compact_payload.clone() else {
            let diagnostic = if outcome.diagnostic.is_empty() {
                "模型摘要未生成可用投影。".to_string()
            } else {
                outcome.diagnostic.clone()
            };
            self.append_event(
                session_id,
                if reason == "context_overflow_recovery" {
                    "context_overflow_recovery_failed"
                } else {
                    "context_compaction_failed"
                },
                &json!({"reason": diagnostic}),
            )?;
            return Ok(AfterTurnReport {
                measurement_payload: Value::Null,
                compacted: false,
                notices: Vec::new(),
                history: None,
                diagnostic,
                summary: String::new(),
            });
        };

        let mut payload = compact_payload.as_object().cloned().unwrap_or_default();
        payload.insert("decision_reason".to_string(), Value::from(reason));
        let archive_id = match self.archive_events(session_id, &payload, &events)? {
            Some((archive_id, _count)) => {
                payload.insert("archive_id".to_string(), Value::from(archive_id.clone()));
                archive_id
            }
            None => String::new(),
        };
        let single_large_turn = payload
            .get("single_large_turn")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let payload = Value::Object(payload);
        self.append_event(session_id, "compact_summary", &payload)?;
        self.write_memories(&payload);
        let recall_text = self.remember_recall(&payload, session_id);
        self.append_event(
            session_id,
            reason,
            &json!({
                "mode": "model_summary",
                "decision_reason": reason,
                "single_large_turn": single_large_turn,
                "archive_id": archive_id,
            }),
        )?;
        self.append_event(
            session_id,
            "user_message",
            &json!({"content": CONTEXT_OVERFLOW_RECOVERY_PROMPT}),
        )?;

        let mut history = self.rebuild_history(&payload, &events, recall_text.as_deref());
        history.push(json!({"role": "user", "content": CONTEXT_OVERFLOW_RECOVERY_PROMPT}));
        let before_tokens = estimate_messages_tokens(previous_history);
        let after_tokens = estimate_messages_tokens(&history);
        Ok(AfterTurnReport {
            measurement_payload: Value::Null,
            compacted: true,
            notices: format_compaction_notice(Some(before_tokens), Some(after_tokens))
                .into_iter()
                .collect(),
            history: Some(history),
            diagnostic: String::new(),
            summary: String::new(),
        })
    }

    fn append_event(
        &self,
        session_id: &str,
        event_type: &str,
        payload: &Value,
    ) -> Result<(), String> {
        let payload = payload.as_object().cloned().unwrap_or_default();
        self.store
            .append_event(session_id, event_type, payload, None, utc_now())
            .map(|_| ())
            .map_err(|error| error.message().to_string())
    }

    /// 归档本次被压缩的事件；未启用、没有事件或事件流里找不到目标时返回 None。
    ///
    /// `events` 是调用方已经读好的有效事件流：这里不再重读一遍转录（归档多少条就复制多少条，
    /// 重读等于把整份转录再复制一次），命中判定也改成按集合查。
    fn archive_events(
        &self,
        session_id: &str,
        payload: &Map<String, Value>,
        events: &[SessionEvent],
    ) -> Result<Option<(String, i64)>, String> {
        let wanted = archive_compacted_event_ids(
            self.config.archive_compacted_events,
            &Value::Object(payload.clone()),
        );
        if wanted.is_empty() {
            return Ok(None);
        }
        let wanted: BTreeSet<&str> = wanted.iter().map(String::as_str).collect();
        let archived = events
            .iter()
            .filter(|event| wanted.contains(event.event_id.as_str()))
            .count();
        if archived == 0 {
            return Ok(None);
        }
        let raw: Vec<Value> = events
            .iter()
            .filter(|event| wanted.contains(event.event_id.as_str()))
            .map(|event| event.to_dict())
            .collect();
        let archive_id = self
            .store
            .archive_compacted_events(session_id, &raw, None, utc_now())
            .map_err(|error| error.message().to_string())?;
        Ok(Some((archive_id, archived as i64)))
    }

    /// 压缩结果写入当前会话级记忆；失败不影响压缩。
    fn write_memories(&self, payload: &Value) {
        let Some(memory) = self.memory.as_ref() else {
            return;
        };
        let requests = compaction_memory_requests(payload);
        if requests.is_empty() {
            return;
        }
        let _ = memory.write(&requests);
    }

    /// 压缩后自动检索长期记忆：命中即记录事件并返回要注入的文本。
    ///
    /// 与 Python 一致的两条提前返回：没有结构化摘要，或检索结果为空。
    fn remember_recall(&self, payload: &Value, session_id: &str) -> Option<String> {
        if !self.config.auto_memory_recall {
            return None;
        }
        let memory = self.memory.as_ref()?;
        let query = compaction_recall_query(payload)?;
        let results = memory.search(&query, &[], RECALL_MAX_RESULTS as u32).ok()?;
        if results.is_empty() {
            return None;
        }
        let hits = compaction_recall_hits(&results);
        let event_payload = compaction_recall_event_payload(&query, &hits);
        let _ = self.append_event(session_id, "compaction_memory_recall", &event_payload);
        let text = compaction_recall_text(&results);
        if text.is_empty() {
            return None;
        }
        Some(text)
    }

    /// 用压缩边界重建运行期历史，并把召回结果紧跟摘要注入。
    ///
    /// `events` 是调用方已读好的有效事件流：这里不再重读转录。
    fn rebuild_history(
        &self,
        payload: &Value,
        events: &[SessionEvent],
        recall_text: Option<&str>,
    ) -> Vec<Value> {
        let summary = payload.as_object().cloned().unwrap_or_default();
        let mut history = project_compaction_boundary_history(&summary, events);
        if let Some(text) = recall_text {
            if !history.is_empty() {
                let mut message = Map::new();
                message.insert("role".to_string(), Value::from("assistant"));
                message.insert("content".to_string(), Value::from(text));
                history.insert(1, Value::Object(message));
            }
        }
        history
    }
}

/// 会话事件 → 压缩链路使用的只读事件视图。
///
/// 模型用 `session_context` 主动清理掉的消息对应事件不再进入压缩链路：否则被动压缩时
/// 摘要模型会再次读到这些已被清理的旧内容，把它们重新写回压缩摘要。
fn to_source_events(events: &[SessionEvent]) -> Vec<SourceEvent> {
    let edited = omnicrawl_session::context_edited_event_ids(events);
    events
        .iter()
        .filter(|event| !edited.contains(&event.event_id))
        .map(|event| SourceEvent {
            event_id: event.event_id.clone(),
            event_type: event.event_type.clone(),
            payload: Value::Object(event.payload.clone()),
        })
        .collect()
}
