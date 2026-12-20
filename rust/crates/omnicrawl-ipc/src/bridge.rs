//! 方法语义：宿主 → 内核的命令、内核 → 宿主的请求与notifications。
//!
//! 方法名与负载字段是协议的一部分；改动即破坏性变更，必须同步 `docs/protocol-v1.md`
//! 与宿主实现。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::frame::{error_code, ErrorObject, Frame, Id};
use crate::version::PROTOCOL_VERSION;
use omnicrawl_core::{AgentLoopObservation, ToolCall, ToolResult};

/// 协议 v1 的方法名。
pub mod method {
    // 宿主 → 内核
    pub const INITIALIZE: &str = "initialize";
    pub const TURN_SUBMIT: &str = "turn.submit";
    pub const TURN_CANCEL: &str = "turn.cancel";
    pub const TURN_UNDO: &str = "turn.undo";
    /// 运行期更新内核对后续回合生效的设置（模型、工具声明、上下文与压缩阈值）。
    pub const SESSION_SETTINGS: &str = "session.settings";
    /// 显式压缩当前会话：不做阈值判定，直接请求一次模型摘要。
    pub const SESSION_COMPACT: &str = "session.compact";
    /// 查询／取消内核持有的后台 SubAgent 任务（不做任务创建与分发）。
    pub const SUBAGENT_QUERY: &str = "subagent.query";
    /// 列出当前工作区最近的会话（`archived=false`）或已归档会话（`archived=true`）。
    pub const SESSION_LIST: &str = "session.list";
    /// 重命名当前会话。
    pub const SESSION_RENAME: &str = "session.rename";
    /// 归档当前会话，并立即开启一个新的空会话。
    pub const SESSION_ARCHIVE: &str = "session.archive";
    /// 彻底删除指定会话（不可逆，移除转录与关联 artifact）。
    pub const SESSION_DELETE: &str = "session.delete";
    /// 查询用户提示历史（只读展示，不注入模型上下文）。
    pub const SESSION_HISTORY: &str = "session.history";
    /// 读取当前会话的有效事件流（只读回放，供宿主重建对话视图）。
    pub const SESSION_EVENTS: &str = "session.events";
    /// 清空当前对话并开启新会话。
    pub const SESSION_NEW: &str = "session.new";
    /// 把当前会话的运行期历史换出内存（闲置回收）：下一次回合提交时从转录重放。
    ///
    /// 只释放内核里的历史缓冲，不动转录与索引，因此不影响任何可见结果。
    pub const SESSION_RELEASE: &str = "session.release";
    /// 恢复指定会话：内核切到该会话并用转录重建运行期历史。
    pub const SESSION_RESUME: &str = "session.resume";
    /// 派生一个子 Agent 任务并等它结束，返回子 Agent 的原始输出文本。
    pub const SUBAGENT_RUN: &str = "subagent.run";
    /// 把宿主产生的文本作为 assistant 消息注入内核会话历史（下一轮请求可见）。
    pub const SESSION_APPEND: &str = "session.append";
    /// 运行中切换工作区：内核把自持会话的工作区切到新根并转录 `workspace_switched`。
    pub const WORKSPACE_SWITCH: &str = "workspace.switch";
    pub const SHUTDOWN: &str = "shutdown";

    // 内核 → 宿主（请求，需要宿主回响应）
    pub const TOOL_BATCH: &str = "tool.batch";
    /// 过渡期：内核把模型请求转交宿主代答；内核自带 provider runtime 后不再使用。
    pub const MODEL_REPLY: &str = "model.reply";

    // 内核 → 宿主（通知，宿主不需要回响应）
    pub const TURN_DELTA: &str = "turn.delta";
    pub const TURN_REASONING_DELTA: &str = "turn.reasoning_delta";
    pub const TURN_STATUS: &str = "turn.status";
    /// 会话区提示（不是运行状态行）：宿主应把它作为一条提示追加进对话流。
    pub const TURN_NOTICE: &str = "turn.notice";
    pub const TURN_RETRY_STATUS: &str = "turn.retry_status";
    pub const TURN_PROTOCOL_WAIT: &str = "turn.protocol_wait";
    pub const TURN_STREAM_ROLLBACK: &str = "turn.stream_rollback";
    pub const TURN_TOKEN_USAGE: &str = "turn.token_usage";
    pub const TURN_FINISHED: &str = "turn.finished";
    /// 回合收尾触发了上下文压缩时的计量通知（宿主据此分发 `context.compaction.after_turn`）。
    pub const TURN_CONTEXT_COMPACTION: &str = "turn.context_compaction";
    /// 一次模型请求成功返回（宿主据此分发 `model.response.after`）。
    pub const TURN_MODEL_RESPONSE_AFTER: &str = "turn.model_response_after";
    /// 一次模型请求以协议错误终结（宿主据此分发 `model.request.error`）。
    pub const TURN_MODEL_REQUEST_ERROR: &str = "turn.model_request_error";
    pub const TURN_TOOL_CALL_STARTED: &str = "turn.tool_call_started";
    pub const TURN_TOOL_CALL_ARGUMENTS: &str = "turn.tool_call_arguments";
    pub const TURN_TOOL_OUTPUT_COMPRESSION: &str = "turn.tool_output_compression";

    /// 内核请宿主裁决「刚变老的那一批」工具调用里哪些已无用、可以从上下文里移除。
    ///
    /// 只在宿主于 `initialize` 声明 `tool_call_prune` 时使用；未声明的宿主永远收不到。
    ///
    /// 宿主判为无用的调用**不会立刻离开上下文**：内核先把它当成一次「标注」落进转录
    /// （`tool_call_evicted` 事件），本回合的上下文原样保留，到**回合收尾**才把所有标注
    /// 一次性移出（先于工具调用概括与上下文压缩，见内核 `run_session_tail`）。
    pub const CONTEXT_PRUNE: &str = "context.prune";
    pub const TOOL_STARTED: &str = "tool.started";
    pub const TOOL_FINISHED: &str = "tool.finished";
    pub const TOOL_OUTPUT_UPDATE: &str = "tool.output_update";
    pub const SUBAGENT_EVENT: &str = "subagent.event";
    pub const TODO_UPDATE: &str = "todo.update";
}

/// 桥接层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    /// 该方法要求带 `id` 的请求，收到的却是通知。
    NotARequest,
    /// 该方法要求通知，收到的却是带 `id` 的请求。
    NotANotification,
    /// 方法名不在协议 v1 里。
    UnknownMethod(String),
    /// 方法名对，但负载字段不符合约定。
    InvalidParams(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotARequest => write!(formatter, "该方法必须是带 id 的请求。"),
            Self::NotANotification => write!(formatter, "该方法必须是通知。"),
            Self::UnknownMethod(method) => write!(formatter, "未知方法：{method}"),
            Self::InvalidParams(detail) => write!(formatter, "负载字段不符：{detail}"),
        }
    }
}

impl std::error::Error for BridgeError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextPayload {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePayload {
    pub message: String,
}

/// `turn.token_usage` 的载荷：与 Python 的用量字段同为有符号整数（负值原样透传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsagePayload {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_input_tokens: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolStartedPayload {
    pub step: usize,
    pub call: ToolCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolEventPayload {
    pub call: ToolCall,
    pub result: ToolResult,
}

/// 模型开始吐一个工具调用（尚未执行）。
///
/// 与执行期的 `tool.started` 不同：这条发生在**模型还在写参数**的时候，宿主据此先把卡片
/// 立起来，后续用 [`ToolCallArgumentsPayload`] 逐段补参数，做到「调用随 API 流一起长大」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallStartedPayload {
    pub call_id: String,
    pub tool: String,
}

/// 工具调用参数的增量（模型流里的 arguments 分片，可能是半截 JSON）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallArgumentsPayload {
    pub call_id: String,
    pub delta: String,
}

/// 工具输出压缩的阶段通知：`started` 表示正在压缩，`finished` 带上压缩前后的字符数。
///
/// 字符数用 `usize`：与内核 `compression` 旁路里 `chars().count()` 同口径（字符，不是字节）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutputCompressionPayload {
    pub call_id: String,
    pub tool: String,
    /// `started` / `finished` / `failed`。
    pub phase: String,
    #[serde(default)]
    pub before_chars: usize,
    #[serde(default)]
    pub after_chars: usize,
    /// 压缩后的正文（只有 `phase = finished` 才带）：宿主用它替换卡片里的原始输出。
    #[serde(default)]
    pub output: String,
    /// 失败文案（只有 `phase = failed` 才带）：已备好展示的文本，宿主直接显示在工具卡上。
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentEventPayload {
    pub name: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoUpdatePayload {
    pub todos: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnFinishedPayload {
    pub turn_id: String,
    pub final_text: String,
    pub reasoning: String,
    pub model_turns: usize,
    pub tool_calls: usize,
    pub paused: bool,
    /// 本回合收尾的工具调用压缩**之后**的上下文 Token 估算；没发生压缩时为 `None`。
    ///
    /// 工具调用压缩在回合末把整轮工具调用概括替换，运行期历史随之变小，但此后不会再有模型
    /// 请求，`turn.token_usage` 会一直停在压缩前那次的用量上。宿主据此把底部遥测刷新成压缩后的
    /// 真实上下文大小。旧内核不发该字段，缺省 `None` 表示「本回合没有可用的压缩后计量」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_compaction_context_tokens: Option<i64>,
}

/// 回合收尾的上下文压缩计量：对应 Python `_trigger_context_compaction_after_turn`
/// 在 `snapshot.trigger_reached` 时发给宿主的载荷。只在真正触发压缩的回合发出。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextCompactionPayload {
    /// 压缩前测得的回合结束后实际上下文 Token。
    pub post_turn_context_tokens: i64,
    /// 触发压缩的阈值 Token。
    pub trigger_context_tokens: i64,
    /// 触发压缩的回合 id；缺省为空串。
    #[serde(default)]
    pub turn_id: String,
    /// 压缩**之后**的运行期历史 Token 估算；压缩未落地或估算不出时为 `None`。
    ///
    /// 压缩后不会再发模型请求，`turn.token_usage` 会停在压缩前那次用量上，宿主据此把底部遥测
    /// 换成压缩后的真实上下文大小。旧内核不发该字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_compaction_context_tokens: Option<i64>,
}

/// 一次模型请求成功返回的通知：对应 Python `model.response.after` 的载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponseAfterPayload {
    pub model: String,
    pub content: String,
    pub tool_call_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_health: Option<u8>,
}

/// 一次模型请求以协议错误终结的通知：对应 Python `model.request.error` 的载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRequestErrorPayload {
    pub error: String,
    pub model: String,
}

/// 内核发给宿主的notifications。
///
/// 每个变体对应 Python 侧 `loop.py` 的一个 `run_stream` 回调（`turn.finished` 对应其返回值），
/// 映射表见 `docs/protocol-v1.md`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HostEvent {
    /// 可见文本增量。
    Delta(TextPayload),
    /// 思考文本增量。
    ReasoningDelta(TextPayload),
    /// 状态提示。
    Status(MessagePayload),
    /// 会话区提示：与 [`Self::Status`] 的区别在于落点——宿主把它写进对话流而不是状态行。
    Notice(MessagePayload),
    /// 重试状态提示。
    RetryStatus(MessagePayload),
    /// 协议等待（宿主可忽略，用于界面提示）。
    ProtocolWait,
    /// 已展示的半截流式输出需要撤销。
    StreamRollback,
    /// 本回合最近一次模型请求的用量。
    TokenUsage(TokenUsagePayload),
    /// 某个工具调用开始。
    ToolStarted(ToolStartedPayload),
    /// 某个工具调用结束。
    ToolFinished(ToolEventPayload),
    /// 工具输出被压缩等操作改写后的更新。
    ToolOutputUpdate(ToolEventPayload),
    /// 子代理事件。
    SubagentEvent(SubagentEventPayload),
    /// 任务清单更新。
    TodoUpdate(TodoUpdatePayload),
    /// 回合结束。
    TurnFinished(TurnFinishedPayload),
    /// 回合收尾触发了上下文压缩（携带计量）。
    ContextCompaction(ContextCompactionPayload),
    /// 一次模型请求成功返回（宿主据此分发 `model.response.after`）。
    ModelResponseAfter(ModelResponseAfterPayload),
    /// 一次模型请求以协议错误终结（宿主据此分发 `model.request.error`）。
    ModelRequestError(ModelRequestErrorPayload),
    /// 模型开始吐一个工具调用（参数还在流里）。
    ToolCallStarted(ToolCallStartedPayload),
    /// 工具调用参数的增量。
    ToolCallArguments(ToolCallArgumentsPayload),
    /// 工具输出压缩的阶段通知。
    ToolOutputCompression(ToolOutputCompressionPayload),
}

impl HostEvent {
    /// 协议 v1 里内核可能发出的全部通知方法名。
    pub const METHODS: &'static [&'static str] = &[
        method::TURN_DELTA,
        method::TURN_REASONING_DELTA,
        method::TURN_STATUS,
        method::TURN_NOTICE,
        method::TURN_RETRY_STATUS,
        method::TURN_PROTOCOL_WAIT,
        method::TURN_STREAM_ROLLBACK,
        method::TURN_TOKEN_USAGE,
        method::TURN_FINISHED,
        method::TURN_CONTEXT_COMPACTION,
        method::TURN_MODEL_RESPONSE_AFTER,
        method::TURN_MODEL_REQUEST_ERROR,
        method::TURN_TOOL_CALL_STARTED,
        method::TURN_TOOL_CALL_ARGUMENTS,
        method::TURN_TOOL_OUTPUT_COMPRESSION,
        method::TOOL_STARTED,
        method::TOOL_FINISHED,
        method::TOOL_OUTPUT_UPDATE,
        method::SUBAGENT_EVENT,
        method::TODO_UPDATE,
    ];

    pub fn method(&self) -> &'static str {
        match self {
            Self::Delta(_) => method::TURN_DELTA,
            Self::ReasoningDelta(_) => method::TURN_REASONING_DELTA,
            Self::Status(_) => method::TURN_STATUS,
            Self::Notice(_) => method::TURN_NOTICE,
            Self::RetryStatus(_) => method::TURN_RETRY_STATUS,
            Self::ProtocolWait => method::TURN_PROTOCOL_WAIT,
            Self::StreamRollback => method::TURN_STREAM_ROLLBACK,
            Self::TokenUsage(_) => method::TURN_TOKEN_USAGE,
            Self::ToolStarted(_) => method::TOOL_STARTED,
            Self::ToolFinished(_) => method::TOOL_FINISHED,
            Self::ToolOutputUpdate(_) => method::TOOL_OUTPUT_UPDATE,
            Self::SubagentEvent(_) => method::SUBAGENT_EVENT,
            Self::TodoUpdate(_) => method::TODO_UPDATE,
            Self::TurnFinished(_) => method::TURN_FINISHED,
            Self::ContextCompaction(_) => method::TURN_CONTEXT_COMPACTION,
            Self::ModelResponseAfter(_) => method::TURN_MODEL_RESPONSE_AFTER,
            Self::ModelRequestError(_) => method::TURN_MODEL_REQUEST_ERROR,
            Self::ToolCallStarted(_) => method::TURN_TOOL_CALL_STARTED,
            Self::ToolCallArguments(_) => method::TURN_TOOL_CALL_ARGUMENTS,
            Self::ToolOutputCompression(_) => method::TURN_TOOL_OUTPUT_COMPRESSION,
        }
    }

    pub fn params(&self) -> Value {
        match self {
            Self::Delta(payload) | Self::ReasoningDelta(payload) => payload_value(payload),
            Self::Status(payload) | Self::RetryStatus(payload) | Self::Notice(payload) => {
                payload_value(payload)
            }
            Self::ProtocolWait | Self::StreamRollback => json!({}),
            Self::TokenUsage(payload) => payload_value(payload),
            Self::ToolStarted(payload) => payload_value(payload),
            Self::ToolFinished(payload) | Self::ToolOutputUpdate(payload) => payload_value(payload),
            Self::SubagentEvent(payload) => payload_value(payload),
            Self::TodoUpdate(payload) => payload_value(payload),
            Self::TurnFinished(payload) => payload_value(payload),
            Self::ContextCompaction(payload) => payload_value(payload),
            Self::ModelResponseAfter(payload) => payload_value(payload),
            Self::ModelRequestError(payload) => payload_value(payload),
            Self::ToolCallStarted(payload) => payload_value(payload),
            Self::ToolCallArguments(payload) => payload_value(payload),
            Self::ToolOutputCompression(payload) => payload_value(payload),
        }
    }

    /// 组帧。
    pub fn to_frame(&self) -> Frame {
        Frame::notification(self.method(), self.params())
    }

    /// 解帧。
    pub fn from_frame(frame: &Frame) -> Result<Self, BridgeError> {
        if !frame.is_notification() {
            return Err(BridgeError::NotANotification);
        }
        let params = frame.params.clone().unwrap_or_else(|| json!({}));
        match frame.method().unwrap_or_default() {
            method::TURN_DELTA => Ok(Self::Delta(from_params(params)?)),
            method::TURN_REASONING_DELTA => Ok(Self::ReasoningDelta(from_params(params)?)),
            method::TURN_STATUS => Ok(Self::Status(from_params(params)?)),
            method::TURN_NOTICE => Ok(Self::Notice(from_params(params)?)),
            method::TURN_RETRY_STATUS => Ok(Self::RetryStatus(from_params(params)?)),
            method::TURN_PROTOCOL_WAIT => Ok(Self::ProtocolWait),
            method::TURN_STREAM_ROLLBACK => Ok(Self::StreamRollback),
            method::TURN_TOKEN_USAGE => Ok(Self::TokenUsage(from_params(params)?)),
            method::TOOL_STARTED => Ok(Self::ToolStarted(from_params(params)?)),
            method::TOOL_FINISHED => Ok(Self::ToolFinished(from_params(params)?)),
            method::TOOL_OUTPUT_UPDATE => Ok(Self::ToolOutputUpdate(from_params(params)?)),
            method::SUBAGENT_EVENT => Ok(Self::SubagentEvent(from_params(params)?)),
            method::TODO_UPDATE => Ok(Self::TodoUpdate(from_params(params)?)),
            method::TURN_FINISHED => Ok(Self::TurnFinished(from_params(params)?)),
            method::TURN_CONTEXT_COMPACTION => Ok(Self::ContextCompaction(from_params(params)?)),
            method::TURN_MODEL_RESPONSE_AFTER => Ok(Self::ModelResponseAfter(from_params(params)?)),
            method::TURN_MODEL_REQUEST_ERROR => Ok(Self::ModelRequestError(from_params(params)?)),
            method::TURN_TOOL_CALL_STARTED => Ok(Self::ToolCallStarted(from_params(params)?)),
            method::TURN_TOOL_CALL_ARGUMENTS => Ok(Self::ToolCallArguments(from_params(params)?)),
            method::TURN_TOOL_OUTPUT_COMPRESSION => {
                Ok(Self::ToolOutputCompression(from_params(params)?))
            }
            other => Err(BridgeError::UnknownMethod(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_version: String,
    /// 宿主自报的客户端信息，内核不解释，只用于日志与诊断。
    #[serde(default)]
    pub client: Value,
    /// 可选的模型配置：给了就由内核自己发模型请求，不给则退回 `model.reply` 代答。
    ///
    /// 装箱是因为它比同枚举里其他命令大一个量级，内联会让 Channel 每次投递都搬整块配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Box<KernelModelConfig>>,
    /// 可选的会话配置：给了就让内核自己持有会话（多轮历史、转录落盘与回合结束后的压缩）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Box<KernelSessionConfig>>,
    /// 宿主是否支持工具调用淘汰裁决（内核据此决定是否发 `context.prune` 请求）。
    ///
    /// 缺省 false：未声明的宿主收不到，内核也就不会为此阻住回合。
    /// false 时不序列化，旧宿主的帧形状逐字不变。
    #[serde(default, skip_serializing_if = "is_false")]
    pub tool_call_prune: bool,
}

/// `skip_serializing_if` 辅助：false 时省掉该字段。
fn is_false(value: &bool) -> bool {
    !*value
}

/// 内核自己持有会话时需要的配置（与 Python 侧 `.agent_sessions` 同一套布局）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelSessionConfig {
    /// 会话目录。
    pub root: String,
    /// 续跑已有会话；空则由内核新建。
    #[serde(default)]
    pub session_id: String,
    /// 会话级记忆目录；空则不写记忆、不自动召回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_root: Option<String>,
    /// 宿主工作区根：内核据此在回合内拍工作区快照，供 `/undo` 回滚副作用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    /// 压缩策略；缺省用内核默认值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<KernelCompactionConfig>,
}

/// 压缩策略（对应 Python 侧 `config.context_compaction` 的关键字段）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct KernelCompactionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_gpt: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_turns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_summary_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_user_reserve_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_context_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_context_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_exact_evidence: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_compacted_events: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_memory_recall: Option<bool>,
}

/// 宿主在运行期更新内核持有的设置（协议 v1 `session.settings`）。
///
/// 只覆盖给出的字段，其余保持原值；任一字段非法时整体不生效（原子），
/// 错误响应的 `data.kind` 给出可判定原因（见 `docs/protocol-v1.md`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionSettingsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Box<SessionModelSettings>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<KernelCompactionConfig>,
}

/// `session.settings.model` 的可改字段：`None` 表示不动该字段。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionModelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 生成选项（`GenerationOptions` 的 JSON 形状），整体替换。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    /// 推理强度：只写进生成选项的 `reasoning_effort` 字段，不整体替换 `options`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// system prompt，整体替换（模式切换会改写它）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// system 之外的上下文消息，整体替换（Skill 重扫、工作区切换后用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_messages: Option<Vec<Value>>,
    /// 静态工具声明，整体替换；工具仍由宿主执行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    /// 工具调用淘汰能力：宿主声明「是否支持把老一批调用送回裁决」。
    ///
    /// 它不是模型配置的一部分，而是宿主运行期的能力开关（设置面板改开关后即时下发）：
    /// 内核据此决定要不要发起 `context.prune`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_prune: Option<bool>,
    /// 主模型是否用原生视觉：为真时带图观察直送主模型，不再走 `[vision]` 代理。
    ///
    /// 与 `tool_call_prune` 一样是宿主运行期的能力开关（设置面板改视觉配置后即时下发）：
    /// 模型配置里那份只在握手时给一次，改配置要能当场生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_vision: Option<bool>,
    /// 新模型自身声明的视觉能力（`capabilities.vision`）。
    ///
    /// 换模型时必须与 `native_vision` 一起下发：内核的能力回落读的是握手时那份
    /// `initialize.model.vision_capability`，只换模型不换能力，带图观察仍按旧模型判定。
    /// 给了这个字段就表示「这是一次模型切换」，同帧里的 `native_vision` 即使是 `None`
    /// 也按「该模型未配置开关」写回，让能力回落生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_capability: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<i64>,
    // ---- 渠道字段：切换模型渠道时一并下发，空串视作不改 ----
    /// Provider 名（`openai` / `anthropic` / `gemini`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 协议名（如 `openai_responses`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// 渠道的基地址；空则沿用运行时默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// API Key 明文；空串视作不改。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

/// 宿主交给内核的模型配置，内核据此自己发起 Chat Completions 请求。
///
/// 凭据随帧明文本机传递：宿主把 `config.toml` 里那条渠道的 `api_key` 直接放进来，
/// 内核发请求时原样使用，不再绕环境变量。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelModelConfig {
    pub model: String,
    /// Provider 名（`openai` / `anthropic` / `gemini`）；留空按 `openai` 处理，兼容旧宿主。
    #[serde(default)]
    pub provider: String,
    /// 协议名（如 `openai_responses` / `anthropic_messages` / `gemini_generate_content`）；
    /// 留空时用 Provider 的默认协议。
    #[serde(default)]
    pub protocol: String,
    /// 空则用运行时的默认地址。
    #[serde(default)]
    pub base_url: String,
    /// API Key 明文。空表示未配置凭据，内核会在请求时报鉴权缺失。
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub user_agent: String,
    /// 系统提示词。请求改由内核组装后，这份文本必须由宿主交进来。
    #[serde(default)]
    pub system_prompt: String,
    /// system 之外的上下文消息（项目规范、Skill 索引、工具能力说明、运行环境）。
    ///
    /// 这些消息由宿主按「稳定 → 动态」组装好整段交进来，内核每轮把它们原样插在历史之前；
    /// 空数组表示旧宿主不给（行为与迁移前一致）。
    #[serde(default)]
    pub context_messages: Vec<Value>,
    /// 静态工具声明（OpenAI functions 形状）；工具仍由宿主执行，内核只负责声明。
    #[serde(default)]
    pub tools: Vec<Value>,
    /// 生成选项，`GenerationOptions` 的 JSON 形状；缺省用默认值。
    #[serde(default)]
    pub options: Value,
    /// 单次请求的超时秒数；缺省或非正数时用运行时默认。
    #[serde(default)]
    pub request_timeout_seconds: Option<f64>,
    /// 模型声明的上下文窗口；正数时参与能力合并。
    #[serde(default)]
    pub context_window_tokens: i64,
    #[serde(default)]
    pub prompt_cache_capable: bool,
    #[serde(default)]
    pub prompt_cache_identity: BTreeMap<String, String>,
    /// 主模型是否用原生视觉。为真时内核**不**启用独立视觉模型代理——带图观察直送主模型；
    /// 为假时交给 `[vision].models` 代理；两者都不可用时内核把图片观察摄掉。
    ///
    /// 三态与配置域 `resolve_native_vision` 同口径：`Some(true)` 明确开启、`Some(false)`
    /// 明确关闭、`None` 未配置（按模型自身能力回落）。宿主不能把未配置压成 `false`——
    /// 那会让「模型本身支持视觉、用户没动过开关」的场景错误地走代理，与「原生视觉优先」
    /// 相反。旧宿主不给这个字段时按 `None` 处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_vision: Option<bool>,
    /// 主模型自身声明的视觉能力（对应配置域 `capabilities.vision`）。
    ///
    /// 只在 `native_vision` 为 `None`（未配置）时参与判定：能力为真就按原生视觉走。
    /// 宿主从模型目录读出后下发，内核不自己去猜——它读不到用户配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_capability: Option<bool>,
    /// 空响应与可重试错误的最大请求次数，默认 1（与 Python 侧主循环的默认一致）。
    #[serde(default = "default_request_retry_count")]
    pub request_retry_count: u32,
}

fn default_request_retry_count() -> u32 {
    1
}

/// 宿主随 `turn.submit` 一并送来的图片（`Ctrl+V` 粘贴的剪贴板位图）。
///
/// 与工具产出的视觉附件同形状（`ToolImageAttachment`），但**不带文件名**：这些图不在
/// 磁盘上，只有内存里的 Base64。走这条路的图是**用户消息的一部分**，会随用户消息一起
/// 落盘进转录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnImageAttachment {
    pub media_type: String,
    pub data_base64: String,
    #[serde(default)]
    pub detail: String,
}

/// 后台唤醒回合的 `turn_id` 前缀。
///
/// 宿主在后台批次完成后自动提交回合时用它给 `turn_id` 加前缀；内核按同一前缀收紧
/// 工具闸（只放行协调面）并隐藏这一轮在界面上的过程正文。这是**协议级约定**：
/// TUI、HTTP API 与内核必须按同一份常量化，不能各自写死字符串。
pub const BACKGROUND_TURN_PREFIX: &str = "background-";

/// 主代理向用户前台推送消息的工具名（只在后台回合有意义）。
pub const NOTIFY_USER_TOOL: &str = "notify_user";

/// 是否为后台唤醒回合的 `turn_id`。
pub fn is_background_turn(turn_id: &str) -> bool {
    turn_id.starts_with(BACKGROUND_TURN_PREFIX)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSubmitParams {
    pub turn_id: String,
    pub user_text: String,
    /// 随本轮提问一起送来的图片；空数组表示纯文本提问（旧宿主不给时的行为）。
    #[serde(default)]
    pub images: Vec<TurnImageAttachment>,
    /// 这一轮是「重试上一回合」而不是新的提问。
    ///
    /// 为真时内核**不再追加** `user_message` 事件，也不把它当作新的一轮历史：失败那轮
    /// 早就落过同一条消息，再落一次会让同一句话在转录与上下文里各出现两遍。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
    /// 这一轮是「从上一轮中断处续跑」而不是新的提问（宿主取消后的 `[ 继续 ]`）。
    ///
    /// 为真时内核不读 `user_text`、不追加 `user_message`，也不塞任何合成提示词：
    /// 它按转录重建历史、摘掉上一轮取消/中断留下的占位助手消息（悬空的工具调用已由
    /// 投影补成「已中断」工具结果），用同一段历史直接再进模型循环。断在模型请求上时，
    /// 发出去的请求与原请求逐字相同；断在工具之后时，就是接着那次循环继续。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume: bool,
    /// 这一轮是宿主自动提交的后台回合（后台子代理完成后唤醒主代理）。
    ///
    /// 内核照常把触发文本放进模型上下文，但会把它落成 `visibility=background` 的
    /// 用户消息；宿主回放时据此隐藏，不把它伪装成用户真的说过的话。旧内核不认识该字段，
    /// 缺省 `false` 时帧形状逐字不变。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
}

/// `session.list` 负载：`archived` 为真时只看归档，`limit` 由内核收敛到 1..=100。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListParams {
    #[serde(default)]
    pub archived: bool,
    #[serde(default = "default_session_list_limit")]
    pub limit: u32,
}

fn default_session_list_limit() -> u32 {
    10
}

/// `session.rename` 负载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRenameParams {
    pub title: String,
}

/// `session.delete` 负载：目标会话 id。
///
/// 内核拒绝删除当前会话（删掉正在写入的转录会让运行中的会话失去落点），
/// 因此这里必须显式带 id，而不是像 `session.archive` 那样隐含「当前」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDeleteParams {
    pub session_id: String,
}

/// `session.history` 负载。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHistoryParams {
    #[serde(default)]
    pub query: String,
    #[serde(default = "default_history_limit")]
    pub limit: u32,
}

fn default_history_limit() -> u32 {
    20
}

/// `session.events` 负载：只回会话的尾部窗口。
///
/// 缺省（`limit = None`）仍回全部事件，保持旧客户端语义；宿主回放传 `limit`，
/// 并可传 `before_event_id` 向更早翻页。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SessionEventsParams {
    // 缺省值不回写成 `null`：协议帧里省略即「不限制」，显式 null 会让帧无法与样本逐字往返。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_event_id: Option<String>,
}

/// `session.resume` 负载。
///
/// `include_history` 默认 `true`，保持既有客户端语义；宿主重放对话时只消费
/// `session.events`，可以传 `false` 跳过整份历史消息的克隆与传输。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResumeParams {
    pub session_id: String,
    // 默认 `true` 时不写进帧：与「省略即带上历史」的样本逐字一致，显式 `false` 才发。
    #[serde(
        default = "default_include_history",
        skip_serializing_if = "is_default_include_history"
    )]
    pub include_history: bool,
}

fn default_include_history() -> bool {
    true
}

fn is_default_include_history(value: &bool) -> bool {
    *value
}

/// `subagent.run` 负载：派生单个子 Agent 并等它跑完（`/review` 这类命令用）。
///
/// 与 `subagent` 工具共用同一套定义发现与工具白名单：`agent_type` 取定义目录里注册的
/// 名字（如 `review`），`prompt` 是子 Agent 的任务指令。工具批次照旧回到宿主执行，
/// 因此宿主必须保持事件循环可响应（不能同步等待本方法的响应）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRunParams {
    pub agent_type: String,
    #[serde(default)]
    pub description: String,
    pub prompt: String,
}

/// `session.append` 负载：把宿主产生的文本注入内核会话历史。
///
/// 只允许 `role = "assistant"`：宿主注入的是**自己产生的**说明或报告文本（如 `/review`
/// 的评审报告），不借这个入口伪造用户输入或工具结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAppendParams {
    #[serde(default = "default_append_role")]
    pub role: String,
    pub content: String,
}

fn default_append_role() -> String {
    "assistant".to_string()
}

/// `workspace.switch` 的负载：宿主已解析并校验过的新工作区绝对路径。
///
/// 内核只负责会话侧的一致性：把自持会话的工作区指向新根，并按 Python
/// `_append_session_event("workspace_switched", ...)` 的口径转录 `{from, to}`。
/// 工具表、MCP、临时目录等宿主侧资源由宿主自己重建，协议不传。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSwitchParams {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCancelParams {
    pub turn_id: String,
}

/// 宿主发给内核的命令。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Command {
    /// 握手：声明版本。
    Initialize(InitializeParams),
    /// 提交一个回合的用户输入。
    TurnSubmit(TurnSubmitParams),
    /// 请求取消当前回合。
    TurnCancel(TurnCancelParams),
    /// 撤销最近一轮：恢复工作区副作用并回退会话逻辑。
    TurnUndo,
    /// 运行期更新设置（模型、工具声明、上下文与压缩阈值）。
    ///
    /// 装箱是因为它（含工具声明）比同枚举里其他命令大一个量级。
    SessionSettings(Box<SessionSettingsParams>),
    /// 显式压缩当前会话（无参数）。
    SessionCompact,
    /// 查询／取消后台 SubAgent 任务：`action` 取 `list` / `get` / `cancel`。
    SubagentQuery(SubagentQueryParams),
    /// 列出最近会话或已归档会话。
    SessionList(SessionListParams),
    /// 重命名当前会话。
    SessionRename(SessionRenameParams),
    /// 归档当前会话并开启新会话。
    SessionArchive,
    /// 彻底删除指定会话（不可逆）。只允许删非当前会话。
    SessionDelete(SessionDeleteParams),
    /// 查询用户提示历史。
    SessionHistory(SessionHistoryParams),
    /// 读取当前会话的有效事件流（回退投影后的视图，与 UI 回放同源）。
    SessionEvents(SessionEventsParams),
    /// 清空当前对话并开启新会话。
    SessionNew,
    /// 换出运行期历史（闲置回收），返回是否真的换出。
    SessionRelease,
    /// 恢复指定会话。
    SessionResume(SessionResumeParams),
    /// 派生单个子 Agent 并等它结束。
    SubagentRun(SubagentRunParams),
    /// 把宿主产生的 assistant 文本追加到内核会话历史。
    SessionAppend(SessionAppendParams),
    /// 运行中切换工作区：更新自持会话的工作区并转录 `workspace_switched`。
    WorkspaceSwitch(WorkspaceSwitchParams),
    /// 要求内核退出。
    Shutdown,
}

/// `subagent.query` 的负载：动作与可选任务 ID（空串表示不指定）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubagentQueryParams {
    pub action: String,
    #[serde(default)]
    pub task_id: String,
}

impl Command {
    pub const METHODS: &'static [&'static str] = &[
        method::INITIALIZE,
        method::TURN_SUBMIT,
        method::TURN_CANCEL,
        method::TURN_UNDO,
        method::SESSION_SETTINGS,
        method::SESSION_COMPACT,
        method::SUBAGENT_QUERY,
        method::SESSION_LIST,
        method::SESSION_RENAME,
        method::SESSION_ARCHIVE,
        method::SESSION_DELETE,
        method::SESSION_HISTORY,
        method::SESSION_EVENTS,
        method::SESSION_NEW,
        method::SESSION_RESUME,
        method::SUBAGENT_RUN,
        method::SESSION_APPEND,
        method::WORKSPACE_SWITCH,
        method::SHUTDOWN,
    ];

    pub fn method(&self) -> &'static str {
        match self {
            Self::Initialize(_) => method::INITIALIZE,
            Self::TurnSubmit(_) => method::TURN_SUBMIT,
            Self::TurnCancel(_) => method::TURN_CANCEL,
            Self::TurnUndo => method::TURN_UNDO,
            Self::SessionSettings(_) => method::SESSION_SETTINGS,
            Self::SessionCompact => method::SESSION_COMPACT,
            Self::SubagentQuery(_) => method::SUBAGENT_QUERY,
            Self::SessionList(_) => method::SESSION_LIST,
            Self::SessionRename(_) => method::SESSION_RENAME,
            Self::SessionArchive => method::SESSION_ARCHIVE,
            Self::SessionDelete(_) => method::SESSION_DELETE,
            Self::SessionHistory(_) => method::SESSION_HISTORY,
            Self::SessionEvents(_) => method::SESSION_EVENTS,
            Self::SessionNew => method::SESSION_NEW,
            Self::SessionRelease => method::SESSION_RELEASE,
            Self::SessionResume(_) => method::SESSION_RESUME,
            Self::SubagentRun(_) => method::SUBAGENT_RUN,
            Self::SessionAppend(_) => method::SESSION_APPEND,
            Self::WorkspaceSwitch(_) => method::WORKSPACE_SWITCH,
            Self::Shutdown => method::SHUTDOWN,
        }
    }

    pub fn params(&self) -> Value {
        match self {
            Self::Initialize(payload) => payload_value(payload),
            Self::TurnSubmit(payload) => payload_value(payload),
            Self::TurnCancel(payload) => payload_value(payload),
            Self::TurnUndo => json!({}),
            Self::SessionSettings(payload) => payload_value(payload),
            Self::SessionCompact => json!({}),
            Self::SubagentQuery(payload) => payload_value(payload),
            Self::SessionList(payload) => payload_value(payload),
            Self::SessionRename(payload) => payload_value(payload),
            Self::SessionArchive => json!({}),
            Self::SessionDelete(payload) => payload_value(payload),
            Self::SessionHistory(payload) => payload_value(payload),
            Self::SessionEvents(payload) => payload_value(payload),
            Self::SessionNew => json!({}),
            Self::SessionRelease => json!({}),
            Self::SessionResume(payload) => payload_value(payload),
            Self::SubagentRun(payload) => payload_value(payload),
            Self::SessionAppend(payload) => payload_value(payload),
            Self::WorkspaceSwitch(payload) => payload_value(payload),
            Self::Shutdown => json!({}),
        }
    }

    pub fn to_frame(&self, id: Id) -> Frame {
        Frame::request(id, self.method(), self.params())
    }

    /// 解帧；返回 `id` 便于内核把响应关联回原始请求。
    pub fn from_frame(frame: &Frame) -> Result<PendingCommand, BridgeError> {
        if !frame.is_request() {
            return Err(BridgeError::NotARequest);
        }
        let id = frame.id().cloned().expect("is_request 已确认 id 存在");
        let params = frame.params.clone().unwrap_or_else(|| json!({}));
        let command = match frame.method().unwrap_or_default() {
            method::INITIALIZE => Command::Initialize(from_params(params)?),
            method::TURN_SUBMIT => Command::TurnSubmit(from_params(params)?),
            method::TURN_CANCEL => Command::TurnCancel(from_params(params)?),
            method::TURN_UNDO => Command::TurnUndo,
            method::SESSION_SETTINGS => Command::SessionSettings(from_params(params)?),
            method::SESSION_COMPACT => Command::SessionCompact,
            method::SUBAGENT_QUERY => Command::SubagentQuery(from_params(params)?),
            method::SESSION_LIST => Command::SessionList(from_params(params)?),
            method::SESSION_RENAME => Command::SessionRename(from_params(params)?),
            method::SESSION_ARCHIVE => Command::SessionArchive,
            method::SESSION_DELETE => Command::SessionDelete(from_params(params)?),
            method::SESSION_HISTORY => Command::SessionHistory(from_params(params)?),
            method::SESSION_EVENTS => Command::SessionEvents(from_params(params)?),
            method::SESSION_NEW => Command::SessionNew,
            method::SESSION_RELEASE => Command::SessionRelease,
            method::SESSION_RESUME => Command::SessionResume(from_params(params)?),
            method::SUBAGENT_RUN => Command::SubagentRun(from_params(params)?),
            method::SESSION_APPEND => Command::SessionAppend(from_params(params)?),
            method::WORKSPACE_SWITCH => Command::WorkspaceSwitch(from_params(params)?),
            method::SHUTDOWN => Command::Shutdown,
            other => return Err(BridgeError::UnknownMethod(other.to_string())),
        };
        Ok(PendingCommand { id, command })
    }
}

/// 已解出的命令与constructible响应的 `id`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingCommand {
    pub id: Id,
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewRecentEntry {
    Assistant { text: String },
    ToolCall { tool: String, arguments: Value },
}

/// 内核请求宿主执行一整批工具调用。
///
/// 批次是不可分割的余为本：宿主必须先完成整批规范化与审批，再按模型调用顺序
/// 返回观察，内核不接受逐工具的回调。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolBatch {
    pub turn_id: String,
    pub step: usize,
    pub calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_context: Vec<ReviewRecentEntry>,
    /// 隔离根：子任务的工具批次要在这个目录下执行（`None` 表示用宿主自己的工作区）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
}

impl ToolBatch {
    pub fn to_frame(&self, id: Id) -> Frame {
        Frame::request(id, method::TOOL_BATCH, payload_value(self))
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, BridgeError> {
        if !frame.is_request() {
            return Err(BridgeError::NotARequest);
        }
        match frame.method() {
            Some(method::TOOL_BATCH) => {
                from_params(frame.params.clone().unwrap_or_else(|| json!({})))
            }
            Some(other) => Err(BridgeError::UnknownMethod(other.to_string())),
            None => Err(BridgeError::NotARequest),
        }
    }
}

/// 宿主拒绝执行工具调用时回填的 `result.error_code`。
///
/// 拒绝事实只走观察（`tool.batch` 响应），不额外加协议方法：内核据此把拒绝落成
/// `tool_call_denied` 会话事件，因此两侧取值必须同源。
pub const DENIED_ERROR_CODE: &str = "denied";

/// 宿主对 `tool.batch` 的响应负载。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolBatchResult {
    pub observations: Vec<AgentLoopObservation>,
}

impl ToolBatchResult {
    pub fn to_result(&self) -> Value {
        payload_value(self)
    }

    pub fn from_result(result: &Value) -> Result<Self, BridgeError> {
        from_params(result.clone())
    }
}

/// 内核请求宿主代答一次模型回复。
///
/// 过渡形态：`omnicrawl-core` 的 `request_reply` 由宿主承担（Python 过渡宿主本来就把模型客户端放在宿主侧）。
/// 内核自带 provider runtime 后，这个方法不再被使用，协议方法本身保留。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub turn_id: String,
    pub messages: Vec<Value>,
}

impl ModelRequest {
    pub fn to_frame(&self, id: Id) -> Frame {
        Frame::request(id, method::MODEL_REPLY, payload_value(self))
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, BridgeError> {
        if !frame.is_request() {
            return Err(BridgeError::NotARequest);
        }
        match frame.method() {
            Some(method::MODEL_REPLY) => {
                from_params(frame.params.clone().unwrap_or_else(|| json!({})))
            }
            Some(other) => Err(BridgeError::UnknownMethod(other.to_string())),
            None => Err(BridgeError::NotARequest),
        }
    }
}

/// 内核请宿主裁决「刚变老的那一批」工具调用：哪几次的结果已无用、可以从上下文里移除。
///
/// 只在宿主于 `initialize` 声明 `tool_call_prune` 时发出。`groups` 里的 `call_id` 是内核
/// 自己的事实（它与上下文里 `tool_calls` 的 `id` 一一对应），宿主按送审形状带出去、把裁决结果
/// 以同一份 `call_id` 回来，因此淘汰总是**整组**（请求 + 结果 + 拒绝）一起走。
///
/// 最新一批调用（还在被使用的「小登」）从不进这里：淘汰点因此贴近上下文尾部。
///
/// 淘汰范围已由内核先收敛：记忆与工作日志工具、`write_file` / `Edit_file` 与 `git`
/// 永不进 `groups`（`omnicrawl_controllers::turn::tool_prune::prunable_tool`）；
/// `read` / `grep` 参与送审（文件与检索结果重读重查即可拿回）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPruneRequest {
    /// 用户本回合提交的请求原文：判定「还有没有用」的背景，宿主直接当决策请求的任务背景。
    #[serde(default)]
    pub task: String,
    /// 待裁决的调用组；顺序即宿主侧提问的组下标。
    pub groups: Vec<ContextPruneGroup>,
}

/// 一个待裁决的调用组：一次调用的请求侧摘要与已执行结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPruneGroup {
    /// 协议调用 ID：`tool_calls` 项与 `tool` 结果消息靠它配对。
    pub call_id: String,
    pub tool: String,
    /// 公开投影后的参数摘要（进请求前已截断）。
    #[serde(default)]
    pub arguments: String,
    #[serde(default)]
    pub ok: bool,
    /// 模型可见的结果正文（进请求前已截断）。
    #[serde(default)]
    pub output: String,
}

impl ContextPruneRequest {
    pub fn to_frame(&self, id: Id) -> Frame {
        Frame::request(id, method::CONTEXT_PRUNE, payload_value(self))
    }

    pub fn from_frame(frame: &Frame) -> Result<Self, BridgeError> {
        if !frame.is_request() {
            return Err(BridgeError::NotARequest);
        }
        match frame.method() {
            Some(method::CONTEXT_PRUNE) => {
                from_params(frame.params.clone().unwrap_or_else(|| json!({})))
            }
            Some(other) => Err(BridgeError::UnknownMethod(other.to_string())),
            None => Err(BridgeError::NotARequest),
        }
    }
}

/// 宿主对 `context.prune` 的响应：应予淘汰的调用 ID。
///
/// 空列表表示「这一批都还有用」。宿主裁决不可用时以**空列表**应答（而不是错误响应）：
/// 淘汰是 fail-open 的省上下文手段，不值得让回合失败或让内核把不可用当成淘汰。
///
/// 这里的 ID 是内核要**标注**的调用，不是「已经移出」的调用：当回合上下文不动，
/// 到回合收尾才统一剔除（宿主侧无需关心时机，只回 ID）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextPruneResult {
    #[serde(default)]
    pub evicted_call_ids: Vec<String>,
}

impl ContextPruneResult {
    pub fn to_result(&self) -> Value {
        payload_value(self)
    }

    pub fn from_result(result: &Value) -> Result<Self, BridgeError> {
        from_params(result.clone())
    }
}

/// `initialize` 的成功响应负载。
pub fn initialize_result() -> Value {
    json!({ "protocol_version": PROTOCOL_VERSION })
}

/// `initialize` 失败时的错误对象：宿主换一个主版本重试。
pub fn unsupported_version_error(host_version: &str) -> ErrorObject {
    ErrorObject::with_data(
        error_code::UNSUPPORTED_PROTOCOL_VERSION,
        format!("不支持宿主协议版本 {host_version}。"),
        json!({ "supported": PROTOCOL_VERSION, "host": host_version }),
    )
}

fn payload_value<T: Serialize>(payload: &T) -> Value {
    serde_json::to_value(payload).expect("负载是serde_json::Value字段，必须可序列化")
}

fn from_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, BridgeError> {
    serde_json::from_value(params).map_err(|error| BridgeError::InvalidParams(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧客户端只发 `session_id`：默认仍带历史，保持既有语义。
    #[test]
    fn resume_params_default_to_including_history() {
        let params: SessionResumeParams = serde_json::from_value(serde_json::json!({
            "session_id": "20260101-000000-abcdef"
        }))
        .expect("旧载荷应当可解析");
        assert!(params.include_history);
    }
}
