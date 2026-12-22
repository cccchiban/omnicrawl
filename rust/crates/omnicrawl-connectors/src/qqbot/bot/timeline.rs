//! 单个回合的显示装配（QQ 版）。
//!
//! QQ 消息不可编辑，且回复只允许文字、图片、文件这类面向用户的正文：思考过程、执行计划、
//! 子任务进度与工具调用信息一律不下发。正文在工具边界「封口」为独立消息，最终回答收尾时
//! 只补还没发过的部分。

use std::sync::Arc;

use crate::agent::{AgentDriver, ToolCall, TurnEvent};

use super::reply::ReplyHandle;
use super::QqBot;
use crate::render::{operation_of, ASK_USER_TOOL_NAME, TODO_TOOL_NAME};
use crate::text::{clean_text, resolve_final_text};

pub(super) struct TaskTimeline<'a, D: AgentDriver> {
    _bot: &'a QqBot<D>,
    reply: Arc<ReplyHandle>,
    deltas: String,
    all_deltas: String,
    /// 已经作为正文段发出去的内容（收尾时据此只补剩余部分）。
    sent_segments: Vec<String>,
    pub(super) sent_any: bool,
}

impl<'a, D: AgentDriver> TaskTimeline<'a, D> {
    pub(super) fn new(bot: &'a QqBot<D>, reply: Arc<ReplyHandle>) -> TaskTimeline<'a, D> {
        TaskTimeline {
            _bot: bot,
            reply,
            deltas: String::new(),
            all_deltas: String::new(),
            sent_segments: Vec::new(),
            sent_any: false,
        }
    }

    pub(super) fn handle(&mut self, event: TurnEvent) {
        match event {
            TurnEvent::Delta(delta) => {
                self.deltas.push_str(&delta);
                self.all_deltas.push_str(&delta);
            }
            TurnEvent::ToolStarted { call, .. } => self.on_tool_start(&call),
            TurnEvent::StreamRollback => {
                // 模型流重试：作废的半截输出丢弃，避免把残句发给用户。
                self.deltas.clear();
                self.all_deltas.clear();
            }
            // 思考、计划、子任务与工具输出都是幕后过程，不进入 QQ 回复。
            _ => {}
        }
    }

    /// 工具边界把当前正文封口：模型往往「先说一句 → 调工具 → 再说一句」，
    /// 不封口就会把两段话粘成一句，用户看不出中间停过。
    pub(super) fn on_tool_start(&mut self, call: &ToolCall) {
        let operation = operation_of(&call.name);
        if operation == ASK_USER_TOOL_NAME || operation == TODO_TOOL_NAME {
            return;
        }
        self.flush_text();
    }

    /// 封口当前正文段：原样发一条文字消息（中间额度用尽时留到最终回答里）。
    pub(super) fn flush_text(&mut self) {
        let text = clean_text(&self.deltas);
        self.deltas.clear();
        if text.is_empty() {
            return;
        }
        if !self.reply.can_send_intermediate() {
            eprintln!("[qqbot] 中间回复额度已用尽，本段正文不再单独下发。");
            return;
        }
        if self.reply.send_intermediate(&text) > 0 {
            self.sent_segments.push(text);
            self.sent_any = true;
        }
    }

    /// 回合中段的中间输出：只发已说出口的正文。
    pub(super) fn flush_intermediate(&mut self) {
        self.flush_text();
    }

    /// 回合收尾：只补发剩余正文。
    pub(super) fn finish(&mut self, final_text: &str) {
        let streamed = clean_text(&self.deltas);
        self.deltas.clear();
        let text = resolve_final_text(&streamed, &clean_text(final_text));
        // 消息不可编辑：已经发过的正文段不再重发，只补剩下的部分。
        let tail = remaining_after(&self.sent_segments, &text);
        if tail.trim().is_empty() {
            return;
        }
        if self.reply.send_final(&tail) > 0 {
            self.sent_any = true;
        }
    }

    pub(super) fn all_deltas(&self) -> String {
        self.all_deltas.clone()
    }
}

/// 已经发过的正文段之后还剩多少：`text` 以若干已发正文段开头时返回尾部，否则原样返回。
///
/// 宿主的最终回答通常只是最后一个模型 pass 的文本，**不含**工具调用之前的正文段，因此
/// 逐段比对「已发段的尾部拼接」，而不是要求整段累计文本都出现在 `text` 里——那样一旦
/// 前几段是别的 pass 说的，前缀就匹配不上，最后一段会被整段重发一遍。
///
/// 比较时折叠空白（模型可能把两段用不同换行拼回来），但返回值取自原文，不重排内容。
pub(super) fn remaining_after(sent: &[String], text: &str) -> String {
    let squeezed = |value: &str| value.split_whitespace().collect::<String>();
    let pieces: Vec<String> = sent
        .iter()
        .map(|segment| squeezed(segment))
        .filter(|segment| !segment.is_empty())
        .collect();
    if pieces.is_empty() {
        return text.to_string();
    }
    let target = squeezed(text);
    if target.is_empty() {
        return String::new();
    }
    // 从最长到最短尝试已发段的尾部拼接：整段说过就整段跳过，部分说过只补剩余部分。
    let mut consumed_chars = 0_usize;
    for start in 0..pieces.len() {
        let joined: String = pieces[start..].concat();
        if target.starts_with(&joined) {
            consumed_chars = joined.chars().count();
            break;
        }
    }
    if consumed_chars == 0 {
        return text.to_string();
    }
    if consumed_chars == target.chars().count() {
        return String::new();
    }
    // 在原文里逐字符推进，直到折叠空白后的长度达到已发部分。
    let mut consumed = 0_usize;
    let mut seen = 0_usize;
    for (index, character) in text.char_indices() {
        if !character.is_whitespace() {
            seen += 1;
            if seen == consumed_chars {
                consumed = index + character.len_utf8();
                break;
            }
        }
    }
    text[consumed..].trim_start().to_string()
}