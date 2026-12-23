//! 设置面板的状态机：左侧一级项、右侧二级面板、焦点与键盘语义。
//!
//! 键盘语义按 Python 侧逐项对映：
//! - 左侧列表：`↑`/`↓` 移动（循环）并实时切右侧面板；`Enter`/`→` 进入右侧；
//!   `Esc` 退出整个设置面板。
//! - 右侧 `Esc` 先回左侧；`←` 同义。
//! - 上下文页：两个字段（上下文长度、压缩阈值），`Tab` 切换字段；
//!   Textual `Select` 的键位是 `Enter`/`↓`/`Space`/`↑` 展开候选，
//!   展开后 `↑`/`↓` 移动、`Enter` 确认并立即保存、`Esc` 收起。
//! - 工具开关页：`↑`/`↓` 选行，`←`/`→`/`Enter`/`Space` 切换开关。

use crossterm::event::KeyCode;
use omnicrawl_config::features::approval::{
    approval_mode_label, normalize_approval_mode, APPROVAL_MODE_AUTO, APPROVAL_MODE_MANUAL,
    APPROVAL_MODE_REVIEW,
};
use omnicrawl_config::models::channels::{protocols_for_provider, provider_options};
use omnicrawl_onejev::ProgressSnapshot;
use ratatui::layout::Rect;
use std::cell::RefCell;

use crate::state::Composer;

use super::form::{paste_into, FieldKind, FieldSpec, FieldValue, FormKind, FormState, FORM_KINDS};
use super::hit::{HitAction, HitRegion};
use super::picker::ModelDiscovery;
use super::{
    context_compaction_options, context_window_options, cycle_subagent_option,
    nearest_compaction_percent, nearest_context_window_tokens,
    normalize_reasoning, reasoning_label, row_label, subagent_model_key, subagent_model_role,
    REASONING_OPTIONS, ROW_ORDER, SUBAGENT_ADVANCED_SPECS, SUBAGENT_MODEL_INHERIT,
    SUBAGENT_MODEL_KEY_PREFIX,
};

mod apply_sync;

mod form_bridge;

mod pointer;

mod navigation;

mod view;

mod keys;

mod dropdown;

pub use form_bridge::*;

mod shared;

pub(crate) use shared::{mask_api_key, secret_draft};

pub(super) use shared::cycle_text;

mod decision_page;

mod memory;

mod memory_page;

mod worklog;

mod worklog_page;

pub use worklog::{WorklogRow, WorklogState};

// 后台活跃页（`[background]`）：常驻后台与开机自启动两个开关。
mod background;

mod background_page;

pub use background::{BackgroundRow, BackgroundState};

pub use memory::{MemoryRow, MemoryState};

pub use decision_page::{
    visible_decision_fields, visible_embedding_fields, DecisionDropdown, DecisionField,
    DecisionLocalChange, DecisionLocalRow, DecisionLocalValues, DecisionRow, DecisionSwitchRow,
    EmbeddingChannelKind, EmbeddingField, EmbeddingRow,
    DECISION_LOCAL_DEVICE_OPTIONS,
    DECISION_LOCAL_ROW_CHANNEL, DECISION_LOCAL_ROW_COUNT, DECISION_LOCAL_ROW_DELETE,
    DECISION_LOCAL_ROW_DEVICE, DECISION_LOCAL_ROW_DOWNLOAD, DECISION_LOCAL_ROW_DOWNLOADED,
    DECISION_LOCAL_ROW_ENV, DECISION_LOCAL_ROW_LABELS, DECISION_LOCAL_ROW_PREPARE,
    DECISION_LOCAL_ROW_PROGRESS, DECISION_LOCAL_ROW_REMOVE_ENV, DECISION_LOCAL_ROW_ROOT,
    DECISION_LOCAL_ROW_SERVICE, DECISION_LOCAL_ROW_SIZE, DECISION_LOCAL_ROW_START,
    DECISION_LOCAL_ROW_STOP, DECISION_LOCAL_SECTION, DECISION_MODE_OPTIONS,
    DECISION_PROGRESS_BAR_WIDTH, DECISION_SWITCH_SECTION,
};

pub(crate) use decision_page::{DecisionForm, EmbeddingForm};

pub(super) use decision_page::{
    DecisionLocalState, DecisionModelsState, EmbeddingGroupState, EmbeddingModelsState,
};

mod tts_page;

mod sessions_page;

mod sessions;

#[cfg(test)]
mod sessions_page_tests;

pub use sessions_page::{PendingDelete, SessionRow, SessionsState};

pub use tts_page::{
    TtsChange, TtsChannelDraft, TtsChannelValues, TtsDraft, TtsRowView, TtsState, TtsValues,
    TTS_DEEPSEEK_VOICES, TTS_GEMINI_VOICES, TTS_OPENAI_VOICES, TTS_PROVIDER_OPTIONS,
    TTS_ROW_COUNT, TTS_ROW_LABELS, TTS_SPEED_OPTIONS, TTS_TRANSPORT_OPTIONS,
};

// 行号只被同目录的 `tts.rs` 与 `tests.rs` 读，不进 `state` 的对外名字空间。
pub(super) use tts_page::{
    TTS_ROW_AUTO_PLAY, TTS_ROW_ENABLED, TTS_ROW_PROVIDER, TTS_ROW_SPEAK_REPLIES,
    TTS_ROW_SPEED, TTS_ROW_TRANSPORT, TTS_ROW_VOICE,
};
// 只有 `tests.rs` 读这两行，非测试构建下不引入。
#[cfg(test)]
pub(super) use tts_page::{TTS_ROW_API_KEY, TTS_ROW_MODEL};

mod pages;

pub use pages::{
    cycle_approval_mode, cycle_mcp_timeout, nearest_approval_mode, McpEditorRowView, McpRowView,
    WebSearchRow, MASKED_SECRET, MCP_EDITOR_ARGS, MCP_EDITOR_COMMAND, MCP_EDITOR_ENV,
    MCP_EDITOR_FIELD_COUNT, MCP_EDITOR_HEADERS, MCP_EDITOR_LABELS, MCP_EDITOR_NAME,
    MCP_EDITOR_RISK, MCP_EDITOR_TIMEOUT, MCP_EDITOR_TRANSPORT, MCP_EDITOR_URL, MCP_RISK_OPTIONS,
    MCP_ROW_AUDIT, MCP_ROW_COMMAND, MCP_ROW_COUNT, MCP_ROW_ENABLED, MCP_ROW_LABELS,
    MCP_ROW_NETWORK, MCP_ROW_SERVERS, MCP_ROW_TIMEOUT, MCP_ROW_WRITE, MCP_TIMEOUT_OPTIONS,
    MCP_TRANSPORT_OPTIONS, TOOLS_APPROVAL_LABEL, TOOLS_APPROVAL_OPTIONS, TOOLS_SWITCH_ROW_OFFSET,
};

use pages::{McpState, SubagentsState, SuggestionState, ToolsState, VisionState};

pub(crate) use pages::{cycle_static, McpEditor};

mod tts;

mod mcp;

mod tools;

mod web_search;

mod fetcher;

pub use fetcher::FetcherRow;

mod vision;

mod model;

mod decision;

mod suggestion;

mod clis_page;

pub use clis_page::CliRow;

use clis_page::ClisState;

mod embedding;

/// 键盘焦点所在的一栏。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// 左侧一级项列表。
    List,
    /// 右侧二级面板。
    Pane,
}

/// 右侧当前挂载的二级面板。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// 模型管理：渠道列表 + 渠道表单，列表下方接「模型与参数」分区行。
    ModelManagement,
    /// 工具开关：逐工具启用/关闭。
    Tools,
    /// MCP 设置：全局策略 + Server 列表 / 编辑器。
    Mcp,
    /// 子任务设置：分组行（总开关 + 高级参数），选中即改。
    Subagents,
    /// 视觉：模型原生视觉三态 + 代理开关 + 故障转移列表。
    Vision,
    /// 提问建议：三个建议开关，选中即切换。
    Suggestion,
    /// CLI 设置页：已登记的 CLI 列表，可查看介绍并删除。
    Clis,
    /// 结构化决策模型：决策渠道列表 + 单条决策渠道表单。
    DecisionModels,
    /// 向量模型：向量渠道列表 + 单条向量渠道表单。
    EmbeddingModels,
    /// 表单页：若干字段 + `Ctrl+S` 保存。
    Form(FormKind),
    /// TTS 设置页：开关 / 服务商 / 播放行为 + 当前服务商的接口参数。
    Tts,
    /// 会话管理页：列出会话并二次确认后删除（走内核 `session.delete`）。
    Sessions,
    /// 记忆功能页：开关、遗忘时间，以及清空记忆与打开记忆目录两个操作。
    Memory,
    /// 工作日志页：开关，以及清除工作日志与打开工作日志目录两个操作。
    Worklog,
    /// 后台活跃页：常驻后台与开机自启动两个开关。
    Background,
    /// 未知一级项（一级表与面板表不同步时的兜底）。
    Pending,
}

impl Pane {
    fn for_row(key: &str) -> Self {
        match key {
            "model_management" => Self::ModelManagement,
            "decision_models" => Self::DecisionModels,
            "embedding_models" => Self::EmbeddingModels,
            "advisor" => Self::Form(FormKind::Advisor),
            "tool_output_compression" => Self::Form(FormKind::ToolOutputCompression),
            "desensitization" => Self::Form(FormKind::Desensitization),
            "run_guard" => Self::Form(FormKind::RunGuard),
            "agent_workspace" => Self::Form(FormKind::AgentWorkspace),
            "image_gen" => Self::Form(FormKind::ImageGen),
            "computer_use" => Self::Form(FormKind::ComputerUse),
            "sandbox" => Self::Form(FormKind::Sandbox),
            "tools" => Self::Tools,
            "web_search" => Self::Form(FormKind::WebSearch),
            "fetcher" => Self::Form(FormKind::Fetcher),
            "mcp" => Self::Mcp,
            "subagents" => Self::Subagents,
            "vision" => Self::Vision,
            "suggestion" => Self::Suggestion,
            "clis" => Self::Clis,
            "memory" => Self::Memory,
            "worklog" => Self::Worklog,
            "background" => Self::Background,
            "tts" => Self::Tts,
            "sessions" => Self::Sessions,
            _ => Self::Pending,
        }
    }
}

/// 模型管理页「模型与参数」分区里的行（选中即改，顺序即界面顺序）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelParamRow {
    /// 当前模型渠道（选中即切换当前模型）。
    Channel,
    /// 上下文长度（Token）。
    Window,
    /// 上下文压缩阈值（百分比）。
    Compaction,
    NativeCompaction,
    /// 推理强度档位。
    Reasoning,
    /// 自动审查使用当前渠道的 `codex-auto-review`（布尔开关）。
    CodexAutoReview,
}

impl ModelParamRow {
    /// 分区里的行序。
    pub const ORDER: [ModelParamRow; 6] = [
        ModelParamRow::Channel,
        ModelParamRow::Window,
        ModelParamRow::Compaction,
        ModelParamRow::Reasoning,
        ModelParamRow::NativeCompaction,
        ModelParamRow::CodexAutoReview,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Channel => "当前模型渠道",
            Self::Window => "上下文长度",
            Self::Compaction => "上下文阈值",
            Self::NativeCompaction => "GPT 原生压缩",
            Self::Reasoning => "推理强度",
            Self::CodexAutoReview => "codex-auto-review",
        }
    }
}

/// 模型管理页「模型与参数」分区的标题。
pub const MODEL_PARAM_SECTION: &str = "模型与参数";

/// 工具页首行的行号：工具调用审查模式。
pub const TOOLS_APPROVAL_ROW: usize = 0;

/// 一把工具开关的可显示状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSwitchRow {
    pub name: String,
    pub enabled: bool,
    /// 是否已注册进当前工具表；界面只画名称与开关状态，不再单独标注。
    pub registered: bool,
}

/// 子任务设置页的一行（对映 Python 的 `_SubagentsPane.sections`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRow {
    pub key: String,
    pub label: String,
    /// 显示文本：开关是「已开启/已关闭」，高级参数是档位数字。
    pub value: String,
    /// 就地翻转的布尔行（总开关与各能力开关）。
    pub toggle: bool,
    /// 该布尔行当前是否开启（数字行忽略）。
    pub active: bool,
    /// 所属分区标题（渲染层在同一分区的第一行前画出来）。
    pub section: &'static str,
}

/// 子代理模型行当前覆盖的模型；显示为继承时返回空串。
fn subagent_row_model_value(row: &SubagentRow) -> String {
    if row.value.trim() == SUBAGENT_MODEL_INHERIT {
        String::new()
    } else {
        row.value.trim().to_string()
    }
}

/// 提问建议页下方列表里的一个 Skill（选中回车看详情）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestionSkillRow {
    pub name: String,
    /// `project` / `user` / `enterprise` / `path`。
    pub scope: String,
    /// frontmatter 里的描述（详情页整段铺开，可滚动查看）。
    pub description: String,
}

/// 子任务设置的一次变更。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentChange {
    /// 子任务功能总开关。
    Enabled(bool),
    /// 某个能力开关（`subagents.toml` 的布尔边界）。
    Switch { key: String, enabled: bool },
    /// 某个高级参数的档位（整数；配置侧按该键的类型写成整数或浮点）。
    Advanced { key: String, value: i64 },
    /// 某个子代理角色的模型覆盖；`model = None` 表示恢复继承主模型。
    Model { role: String, model: Option<String> },
}

/// MCP 设置页的一个 Server 行（对映 Python 的 `MCPServerListPane` 行）。
///
/// 列表只画前四项；`command` 起到 `headers` 的字段是编辑已有条目时的初值——
/// 缺了它们，编辑器会把已配置的命令/参数/URL/超时/环境变量/请求头显示成空，
/// 保存时还会把磁盘上的原配置一并覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub risk_level: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub timeout_seconds: i64,
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

/// 参数列表 → 编辑器里的命令行：含空白/引号/反斜杠的项用双引号包起来，
/// 与保存侧 `shlex_split(posix=true)` 的解析口径互逆。
pub fn mcp_args_text(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let needs_quote = arg.is_empty()
                || arg
                    .chars()
                    .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\'));
            if needs_quote {
                format!("\"{}\"", arg.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 键值表 → 编辑器里的 `KEY=VALUE;KEY=VALUE` 文本（保存侧按同一格式解析）。
pub fn mcp_pairs_text(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// MCP 设置页的初始值（全局开关/策略 + Server 列表）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSettingsValues {
    pub enabled: bool,
    pub allow_external_network_tools: bool,
    pub require_confirmation_for_write: bool,
    pub require_confirmation_for_command: bool,
    pub audit_log_enabled: bool,
    pub timeout_seconds: i64,
    pub servers: Vec<McpServerRow>,
}

impl Default for McpSettingsValues {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_external_network_tools: false,
            require_confirmation_for_write: true,
            require_confirmation_for_command: true,
            audit_log_enabled: true,
            timeout_seconds: 30,
            servers: Vec::new(),
        }
    }
}

/// 一个 MCP Server 的编辑草稿（新增或修改）。
///
/// `env` / `headers` 在界面上是大小写敏感的 `KEY=VALUE` 列表（分号分隔），
/// 原样交给宿主解析；`original_name` 非空表示这是对已有条目的重命名。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpServerDraft {
    pub name: String,
    pub enabled: bool,
    pub transport: String,
    pub command: String,
    pub args: String,
    pub url: String,
    pub timeout_seconds: i64,
    pub risk_level: String,
    pub env: String,
    pub headers: String,
    pub original_name: Option<String>,
}

impl McpServerDraft {
    /// 从已有行建草稿：列表行已带完整配置字段，编辑器打开就能看到磁盘上的原值。
    pub fn from_row(row: &McpServerRow) -> Self {
        Self {
            name: row.name.clone(),
            enabled: row.enabled,
            transport: row.transport.clone(),
            command: row.command.clone(),
            args: mcp_args_text(&row.args),
            url: row.url.clone(),
            timeout_seconds: row.timeout_seconds,
            risk_level: row.risk_level.clone(),
            env: mcp_pairs_text(&row.env),
            headers: mcp_pairs_text(&row.headers),
            original_name: Some(row.name.clone()),
        }
    }
}

/// MCP 设置的一次变更。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpChange {
    /// 全局开关与策略（Server 列表不动）。
    Globals {
        enabled: bool,
        allow_external_network_tools: bool,
        require_confirmation_for_write: bool,
        require_confirmation_for_command: bool,
        audit_log_enabled: bool,
        timeout_seconds: i64,
    },
    /// 新增/修改一个 Server（按 `original_name` 重命名）。
    SaveServer(Box<McpServerDraft>),
    /// 启用/禁用一个 Server。
    SetServerEnabled { name: String, enabled: bool },
    /// 删除一个 Server。
    DeleteServer { name: String },
}

/// 一条视觉模型引用（对映 Python 的 `ActiveModelRef` 在界面上的投影）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionModelRef {
    pub source: String,
    pub key: String,
    pub profile: String,
    pub model_id: String,
    pub protocol: String,
}

impl VisionModelRef {
    /// 从渠道 key 建一条 `custom` 引用（界面只在这里产生新条目）。
    pub fn custom(key: &str) -> Self {
        Self {
            source: "custom".to_string(),
            key: key.to_string(),
            profile: String::new(),
            model_id: String::new(),
            protocol: String::new(),
        }
    }

    /// 行里显示的文案（对映 Python 的 `_model_ref_label`）。
    pub fn label(&self) -> String {
        if self.source == "custom" {
            return if self.key.is_empty() {
                "custom/unknown".to_string()
            } else {
                self.key.clone()
            };
        }
        if !self.profile.is_empty() && !self.model_id.is_empty() {
            return format!("{}/{}", self.profile, self.model_id);
        }
        if !self.model_id.is_empty() {
            return self.model_id.clone();
        }
        if !self.profile.is_empty() {
            return self.profile.clone();
        }
        "unknown".to_string()
    }
}

/// 视觉设置的一次保存：代理开关 + 故障转移列表 + 可选的模型原生视觉改动。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionChange {
    pub enabled: bool,
    pub models: Vec<VisionModelRef>,
    /// `Some(值)` 表示模型原生视觉这一轮有改动要写回（内层 `None` 代表删掉该键）。
    pub native: Option<Option<bool>>,
}

/// 一条模型渠道（对应 config.toml 的 `llm.profiles[profile_id]` 与 models.toml 的条目）。
///
/// 界面只持有这份纯数据；读盘、写盘与校验都在宿主侧（`omnicrawl-config`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelRow {
    pub key: String,
    pub profile_id: String,
    pub name: String,
    pub provider: String,
    pub protocol: String,
    pub base_url: String,
    /// 渠道的内联密钥。只用于「是否已配置 + 掩码显示」与保存时的写回：
    /// 界面从不渲染明文（`channel_field_value` 走 [`mask_api_key`]），输入态也从空开始。
    pub api_key: String,
    pub model_id: String,
    pub user_agent: String,
    pub enabled: bool,
}

impl ChannelRow {
    pub(crate) fn subagent_model_label(&self) -> String {
        format!("{} · {}", self.model_id, self.key)
    }
}

/// 渠道表单的字段顺序（与渲染、`Tab` 顺序一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelField {
    Name,
    Provider,
    Protocol,
    BaseUrl,
    ApiKey,
    ModelId,
    UserAgent,
    Enabled,
}

impl ChannelField {
    /// 表单里的字段顺序。
    pub const ORDER: [ChannelField; 8] = [
        ChannelField::Name,
        ChannelField::Provider,
        ChannelField::Protocol,
        ChannelField::BaseUrl,
        ChannelField::ApiKey,
        ChannelField::ModelId,
        ChannelField::UserAgent,
        ChannelField::Enabled,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "渠道名称",
            // 对映 Python `ChannelEditorScreen` 的「请求方式」标签（选项值仍是 provider key）。
            Self::Provider => "请求方式",
            Self::Protocol => "请求协议",
            Self::BaseUrl => "Base URL",
            Self::ApiKey => "API Key",
            Self::ModelId => "模型 ID",
            Self::UserAgent => "User-Agent（可选）",
            Self::Enabled => "启用",
        }
    }

    /// 文本字段（可进入编辑态）；枚举与开关不是。
    pub fn is_text(self) -> bool {
        !matches!(self, Self::Provider | Self::Protocol | Self::Enabled)
    }

    fn index(self) -> usize {
        Self::ORDER
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0)
    }
}

/// 打开设置面板时的初始值（由宿主从配置与工具表读出来后传入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsValues {
    pub context_window_tokens: i64,
    pub compaction_percent: i64,
    pub native_gpt: bool,
    /// 自动审查是否使用当前渠道的 `codex-auto-review`（`[approval] codex_auto_review`）。
    pub codex_auto_review: bool,
    /// 当前模型渠道 key（取值来自 channel 列表的 key）。
    pub model_key: String,
    /// 推理强度档位（归一化后），显示在模型管理页的参数分区里。
    pub reasoning_effort: String,
    /// 渠道页的初始列表、默认渠道与「新建」模板（模板由宿主从配置的默认渠道生成）。
    pub channels: Vec<ChannelRow>,
    pub default_channel_key: String,
    pub channel_template: ChannelRow,
    /// 结构化决策模型页的初始列表、默认渠道与「新建」模板。
    pub decision_channels: Vec<DecisionRow>,
    pub default_decision_key: String,
    pub decision_template: DecisionRow,
    /// 嵌入模型渠道（`channels`）与重排模型渠道（`rerank_channels`）各一组：
    /// 列表、默认 key、「新建」模板。
    pub embedding_channels: Vec<EmbeddingRow>,
    pub default_embedding_key: String,
    pub embedding_template: EmbeddingRow,
    pub rerank_channels: Vec<EmbeddingRow>,
    pub default_rerank_key: String,
    pub rerank_template: EmbeddingRow,
    /// 嵌入模型开关（`config.toml` 的 `[memory_embedding] enabled`）。
    pub embedding_enabled: bool,
    /// 重排序模型开关（`config.toml` 的 `[memory_rerank] enabled`）。
    pub rerank_enabled: bool,
    /// 联网搜索走向量模型排序的开关（`decision_models.toml` 的 `[features]`）。
    /// 决策模型页下方那一组功能开关的当前值（键与顺序取自配置域的开关表）。
    pub decision_switches: Vec<DecisionSwitchRow>,
    /// 决策模型页自部署分区的初值（尺寸清单、环境与服务状态）。
    pub decision_local: DecisionLocalValues,
    /// 提问建议页的开关初值（`[suggestion] skills`）。
    pub suggestion_enabled: bool,
    /// 提问建议页的建议模型类型（`main` / `model` / `decision_model`）。
    pub suggestion_model_kind: String,
    /// 提问建议页的建议模型 key（模型渠道或决策渠道 key）。
    pub suggestion_model_key: String,
    /// 提问建议页下方列表里的 Skill（本机已索引的那些）。
    pub suggestion_skills: Vec<SuggestionSkillRow>,
    /// CLI 设置页：已登记的 CLI（名称与介绍）。
    pub clis: Vec<CliRow>,
    /// 常驻 Skill 名称（可多选，按注入顺序）。
    pub resident_skills: Vec<String>,
    pub memory_enabled: bool,
    /// 工作日志开关（`[worklog] enabled`）。
    pub worklog_enabled: bool,
    /// 记忆遗忘时间（天，`[memory] forget_after_days`）。
    pub memory_forget_after_days: i64,
    /// 记忆后台整理开关（`[memory] dream`）。
    pub memory_dream: bool,
    pub tools: Vec<ToolSwitchRow>,
    /// 工具调用审查模式（`manual` / `review` / `auto`），取自 `[approval] mode`。
    pub approval_mode: String,
    /// 联网搜索页的初值（默认引擎与各凭据是否已配置）。
    pub web_search: WebSearchRow,
    /// 抓取页的初值（`[fetcher] engine` 与失败回落开关）。
    pub fetcher: FetcherRow,
    /// 子任务设置页的行（总开关 + 高级参数）。
    pub subagents: Vec<SubagentRow>,
    /// MCP 设置页的初始值（全局策略 + Server 列表）。
    pub mcp: McpSettingsValues,
    /// 视觉设置页的初始值：代理开关、故障转移列表与模型原生视觉三态值。
    pub vision_enabled: bool,
    pub vision_models: Vec<VisionModelRef>,
    pub vision_native: Option<bool>,
    /// 表单页的初始字段值（由宿主从配置读出后传入）。
    pub form_values: Vec<(FormKind, Vec<FieldValue>)>,
    /// TTS 页的初始值（通用键 + 两条通道的配置）。
    pub tts: TtsValues,
    /// 后台活跃页的初始值：两个开关的配置值与托盘进程的现状。
    pub background: BackgroundValues,
}

/// 后台活跃页的初始值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackgroundValues {
    /// `[background] resident`。
    pub resident: bool,
    /// 登记表里是否已有自启动项（以登记表为准，不以配置为准）。
    pub autostart: bool,
    /// 托盘进程当前是否在跑。
    pub running: bool,
    /// 当前平台是否支持这两项。
    pub supported: bool,
}

impl SettingsValues {
    pub fn with_native_gpt(mut self, enabled: bool) -> Self {
        self.native_gpt = enabled;
        self
    }

    /// 模型管理页 `codex-auto-review` 开关初值（`[approval] codex_auto_review`）。
    pub fn with_codex_auto_review(mut self, enabled: bool) -> Self {
        self.codex_auto_review = enabled;
        self
    }

    /// 上下文长度与压缩比例都折算到候选档位后再进界面。
    ///
    /// 推理档位取与 Python 侧一致的缺省值（`none`、记忆关闭），由
    /// [`SettingsValues::with_choices`] / [`SettingsValues::with_model`] 按当前配置覆盖。
    pub fn new(
        context_window_tokens: i64,
        compaction_percent: i64,
        tools: Vec<ToolSwitchRow>,
    ) -> Self {
        Self {
            context_window_tokens: nearest_context_window_tokens(context_window_tokens),
            compaction_percent: nearest_compaction_percent(compaction_percent),
            native_gpt: true,
            codex_auto_review:
                omnicrawl_config::features::approval::DEFAULT_CODEX_AUTO_REVIEW,
            model_key: String::new(),
            reasoning_effort: "none".to_string(),
            channels: Vec::new(),
            default_channel_key: String::new(),
            channel_template: ChannelRow::default(),
            decision_channels: Vec::new(),
            default_decision_key: String::new(),
            decision_template: DecisionRow::default(),
            embedding_channels: Vec::new(),
            default_embedding_key: String::new(),
            embedding_template: EmbeddingRow::default(),
            rerank_channels: Vec::new(),
            default_rerank_key: String::new(),
            rerank_template: EmbeddingRow::default(),
            embedding_enabled: false,
            rerank_enabled: false,
            decision_switches: Vec::new(),
            decision_local: DecisionLocalValues::default(),
            suggestion_enabled: false,
            suggestion_model_kind:
                omnicrawl_config::features::suggestion::SUGGESTION_MODEL_KIND_MAIN.to_string(),
            suggestion_model_key: String::new(),
            suggestion_skills: Vec::new(),
            clis: Vec::new(),
            resident_skills: Vec::new(),
            memory_enabled: false,
            worklog_enabled:
                omnicrawl_config::features::worklog::DEFAULT_WORKLOG_ENABLED,
            memory_forget_after_days:
                omnicrawl_config::features::memory::DEFAULT_FORGET_AFTER_DAYS,
            memory_dream: omnicrawl_config::features::memory::DEFAULT_MEMORY_DREAM,
            tools,
            approval_mode: APPROVAL_MODE_REVIEW.to_string(),
            web_search: WebSearchRow::default(),
            fetcher: FetcherRow::default(),
            subagents: Vec::new(),
            mcp: McpSettingsValues::default(),
            vision_enabled: false,
            vision_models: Vec::new(),
            vision_native: None,
            form_values: Vec::new(),
            tts: TtsValues::default(),
            background: BackgroundValues::default(),
        }
    }

    /// 覆盖模型管理页的渠道列表、默认渠道与「新建」模板。
    pub fn with_channels(
        mut self,
        channels: Vec<ChannelRow>,
        default_channel_key: &str,
        template: ChannelRow,
    ) -> Self {
        let fallback = channels
            .first()
            .map(|row| row.key.clone())
            .unwrap_or_default();
        self.default_channel_key = if default_channel_key.trim().is_empty() {
            fallback
        } else {
            default_channel_key.to_string()
        };
        self.channels = channels;
        self.channel_template = template;
        self
    }

    /// 覆盖决策模型页的初始列表、默认渠道与「新建」模板。
    pub fn with_decision_models(
        mut self,
        channels: Vec<DecisionRow>,
        default_key: &str,
        template: DecisionRow,
    ) -> Self {
        let fallback = channels
            .first()
            .map(|row| row.key.clone())
            .unwrap_or_default();
        self.default_decision_key = if default_key.trim().is_empty() {
            fallback
        } else {
            default_key.to_string()
        };
        self.decision_channels = channels;
        self.decision_template = template;
        self
    }

    /// 覆盖决策模型页下方的功能开关（未显式给出时按配置域的默认值铺一行一组开关）。
    pub fn with_decision_switches(mut self, switches: Vec<DecisionSwitchRow>) -> Self {
        self.decision_switches = switches;
        self
    }

    /// 覆盖提问建议页的开关与 Skill 列表。
    pub fn with_suggestion(mut self, enabled: bool, skills: Vec<SuggestionSkillRow>) -> Self {
        self.suggestion_enabled = enabled;
        self.suggestion_skills = skills;
        self
    }

    /// 覆盖 CLI 设置页的初始列表（来自 `cli_registry.toml`）。
    pub fn with_clis(mut self, clis: Vec<CliRow>) -> Self {
        self.clis = clis;
        self
    }

    /// 覆盖提问建议页的建议模型选择。
    pub fn with_suggestion_model(mut self, kind: &str, key: &str) -> Self {
        self.suggestion_model_kind = if kind.trim().is_empty() {
            omnicrawl_config::features::suggestion::SUGGESTION_MODEL_KIND_MAIN.to_string()
        } else {
            kind.trim().to_string()
        };
        self.suggestion_model_key = key.trim().to_string();
        self
    }

    /// 覆盖常驻 Skill 的名称（可多个，按注入顺序）。
    pub fn with_resident_skills(mut self, names: Vec<String>) -> Self {
        self.resident_skills = names;
        self
    }

    /// 覆盖向量模型页的两组渠道、各自默认 key、「新建」模板与两个开关。
    pub fn with_embedding_models(
        mut self,
        channels: Vec<EmbeddingRow>,
        default_key: &str,
        template: EmbeddingRow,
        rerank_channels: Vec<EmbeddingRow>,
        rerank_default_key: &str,
        rerank_template: EmbeddingRow,
        enabled: bool,
        rerank_enabled: bool,
    ) -> Self {
        let fallback = channels
            .first()
            .map(|row| row.key.clone())
            .unwrap_or_default();
        self.default_embedding_key = if default_key.trim().is_empty() {
            fallback
        } else {
            default_key.to_string()
        };
        self.embedding_channels = channels;
        self.embedding_template = template;
        let fallback = rerank_channels
            .first()
            .map(|row| row.key.clone())
            .unwrap_or_default();
        self.default_rerank_key = if rerank_default_key.trim().is_empty() {
            fallback
        } else {
            rerank_default_key.to_string()
        };
        self.rerank_channels = rerank_channels;
        self.rerank_template = rerank_template;
        self.embedding_enabled = enabled;
        self.rerank_enabled = rerank_enabled;
        self
    }

    /// 覆盖决策模型页自部署分区的初值。
    pub fn with_decision_local(mut self, values: DecisionLocalValues) -> Self {
        self.decision_local = values;
        self
    }

    /// 覆盖模型管理页的当前模型渠道。
    pub fn with_model(mut self, model_key: &str) -> Self {
        let fallback = if self.default_channel_key.trim().is_empty() {
            self.channels
                .first()
                .map(|row| row.key.clone())
                .unwrap_or_default()
        } else {
            self.default_channel_key.clone()
        };
        self.model_key = if model_key.trim().is_empty() {
            fallback
        } else {
            model_key.to_string()
        };
        self
    }

    /// 覆盖推理档位与记忆开关的初始值（宿主从配置与运行时读出当前值后调用）。
    pub fn with_choices(mut self, reasoning_effort: &str, memory_enabled: bool) -> Self {
        self.reasoning_effort = normalize_reasoning(reasoning_effort);
        self.memory_enabled = memory_enabled;
        self
    }

    /// 记忆页的遗忘时间初值（`[memory] forget_after_days`）。
    pub fn with_memory_forget_after(mut self, days: i64) -> Self {
        self.memory_forget_after_days =
            omnicrawl_config::features::memory::normalize_forget_after_days(days);
        self
    }

    /// 记忆页的做梦开关初值（`[memory] dream`）。
    pub fn with_memory_dream(mut self, enabled: bool) -> Self {
        self.memory_dream = enabled;
        self
    }

    /// TTS 页的初值（通用键 + 两条通道的配置）。
    pub fn with_tts(mut self, values: TtsValues) -> Self {
        self.tts = values;
        self
    }

    /// 后台活跃页的初值（两个开关的配置与托盘进程现状）。
    pub fn with_background(mut self, values: BackgroundValues) -> Self {
        self.background = values;
        self
    }

    /// 联网搜索页的初值（默认引擎与各凭据是否已配置）。
    pub fn with_fetcher(mut self, row: FetcherRow) -> Self {
        self.fetcher = row;
        self
    }

    /// 覆盖联网搜索页的初值。
    pub fn with_web_search(mut self, row: WebSearchRow) -> Self {
        self.web_search = row;
        self
    }

    /// 覆盖一页表单的初始字段值（宿主从配置读出当前值后调用）。
    pub fn with_form(mut self, kind: FormKind, values: Vec<FieldValue>) -> Self {
        self.form_values.push((kind, values));
        self
    }

    /// 覆盖子任务设置页的行（宿主从配置读出当前值后调用）。
    pub fn with_subagents(mut self, rows: Vec<SubagentRow>) -> Self {
        self.subagents = rows;
        self
    }

    /// 覆盖 MCP 设置页的初始值（宿主从配置读出后调用）。
    pub fn with_mcp(mut self, values: McpSettingsValues) -> Self {
        self.mcp = values;
        self
    }

    /// 覆盖视觉设置页的初始值（宿主从配置与 models.toml 读出后调用）。
    pub fn with_vision(
        mut self,
        enabled: bool,
        models: Vec<VisionModelRef>,
        native: Option<bool>,
    ) -> Self {
        self.vision_enabled = enabled;
        self.vision_models = models;
        self.vision_native = native;
        self
    }
}

/// 展开中的候选下拉（Textual `Select` 展开态的对映）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dropdown {
    pub field: DropdownField,
    pub selected: usize,
}

/// 能展开候选的字段：模型管理页的参数分区行、表单页某个字段，或视觉页的「A 添加」。
/// 表单页的「渠道」与「模型」两列各有一套候选，由字段类型区分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropdownField {
    /// 模型管理页「模型与参数」分区里的一行。
    ModelParam(ModelParamRow),
    Form(usize),
    /// 视觉页的「A 添加视觉模型」候选（渠道列表）。
    VisionAdd,
    ResidentSkill,
    /// 提问建议页的「建议模型」候选（主模型 / 模型渠道 / 决策渠道）。
    SuggestionModel,
    /// 子任务设置页某个子代理角色的模型覆盖候选。
    SubagentModel,
}

/// 候选的取值：上下文页是整数，推理强度是文本，模型页是渠道标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionValue {
    Int(i64),
    Text(String),
    /// 模型/渠道标识（候选的显示文案另给，二者不同）。
    Model(String),
}

/// 候选取值在折叠框里的显示文本。
pub fn display_value(value: &OptionValue) -> String {
    match value {
        OptionValue::Text(text) => reasoning_label(text),
        OptionValue::Int(number) => number.to_string(),
        OptionValue::Model(text) => text.clone(),
    }
}

/// 宿主需要执行的一次设置变更。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsChange {
    /// 切换模型渠道（值取渠道在 config.toml/models.toml 里的 key）。
    Model { key: String },
    /// 上下文长度（Token）；压缩阈值按当前百分比同步重算。
    ContextWindow { tokens: i64 },
    /// 压缩阈值百分比；按当前上下文长度换算 Token。
    CompactionPercent { percent: i64 },
    NativeCompaction { enabled: bool },
    /// 自动审查使用当前渠道的 `codex-auto-review`（`[approval] codex_auto_review`）。
    CodexAutoReview { enabled: bool },
    /// 单个内置工具开关。
    ToolSwitch { name: String, enabled: bool },
    /// 工具调用审查模式（`manual` / `review` / `auto`）。
    ToolApproval { mode: String },
    /// 子任务设置的一行（选中即改，没有保存键）。
    Subagent(SubagentChange),
    /// MCP 设置（全局策略或 Server 列表，保存后重建 MCP 连接）。
    Mcp(McpChange),
    /// 视觉设置：`Ctrl+S` 一次写入代理配置（必要时连带模型原生视觉）。
    Vision(VisionChange),
    /// 推理强度（归一化后的档位）。
    Reasoning { effort: String },
    /// 功能开关：`key` 目前只有 `memory`。
    Feature { key: String, enabled: bool },
    /// 记忆遗忘时间（`[memory] forget_after_days`，单位天）。
    MemoryForgetAfter { days: i64 },
    /// 记忆后台整理（`[memory] dream`）。
    MemoryDream { enabled: bool },
    /// 后台活跃的一个开关（`[background] resident` / `autostart`）。
    Background { key: String, enabled: bool },
    /// 保存整份渠道配置（渠道列表 + 默认渠道 key）。
    Channels {
        rows: Vec<ChannelRow>,
        default_key: String,
    },
    /// 保存整份结构化决策模型配置（决策渠道列表 + 默认渠道 key）。
    DecisionModels {
        rows: Vec<DecisionRow>,
        default_key: String,
    },
    /// 保存整份向量模型配置：嵌入渠道与重排渠道两组，各自带默认 key。
    EmbeddingModels {
        rows: Vec<EmbeddingRow>,
        default_key: String,
        rerank_rows: Vec<EmbeddingRow>,
        rerank_default_key: String,
    },
    /// 嵌入模型开关（`config.toml` 的 `[memory_embedding] enabled`）。
    EmbeddingEnabled { enabled: bool },
    /// 重排序模型开关（`config.toml` 的 `[memory_rerank] enabled`）。
    RerankEnabled { enabled: bool },
    /// 决策模型页的一个功能开关（键取自配置域的开关表）。
    DecisionSwitch { key: String, enabled: bool },
    /// 提问建议页的开关（写回 `config.toml` 的 `[suggestion] skills`）。
    SuggestionSwitch { enabled: bool },
    /// 提问建议页的建议模型（写回 `[suggestion] model_kind/model_key`）。
    SuggestionModel { kind: String, key: String },
    /// 常驻 Skill 列表（写回 `[skills] resident_skills`；空列表＝不常驻）。
    ResidentSkills { names: Vec<String> },
    /// 删除一条 CLI 登记（写回 `cli_registry.toml`）。
    CliDelete { name: String },
    /// 决策模型页的自部署分区：写尺寸/设备、准备环境、下载/删除尺寸、切渠道、启停服务。
    DecisionLocal(DecisionLocalChange),
    /// 保存一页表单：字段值按该页字段表的顺序给出。
    Form {
        kind: FormKind,
        values: Vec<FieldValue>,
    },
    /// TTS 页：保存草稿。
    Tts(TtsChange),
}

/// 状态机产出的界面事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEvent {
    /// 关闭整个设置面板。
    Close,
    /// 应用一项设置（宿主负责写盘、推内核、按需重建工具表）。
    Apply(SettingsChange),
    /// 自动检测某个渠道的模型列表（宿主在后台发起，结果经
    /// [`SettingsState::set_channel_models`] 回填进「模型 ID」下拉）。
    DiscoverChannelModels {
        profile_id: String,
        provider: String,
        protocol: String,
        base_url: String,
        /// 渠道的内联密钥（可能为空）：发探测请求时用它鉴权。
        api_key: String,
        user_agent: String,
    },
    /// 删除一个会话（宿主走内核 `session.delete`，成功后回填新列表）。
    DeleteSession { session_id: String },
    /// 重新读取会话列表（宿主走内核 `session.list` 后回填）。
    RefreshSessions,
    /// 消除所有记忆（三作用域全清，不可撤销；界面已二次确认）。
    ClearAllMemories,
    /// 打开记忆文件夹（宿主用系统文件管理器打开记忆根目录）。
    OpenMemoryFolder,
    /// 清除所有工作日志（工作日志根目录下的笔记全删，不可撤销；界面已二次确认）。
    ClearAllWorklog,
    /// 打开工作日志文件夹（宿主用系统文件管理器打开工作日志根目录）。
    OpenWorklogFolder,
}

const TOOLS_HINT: &str = "↑↓ 选择  ←→/Enter/空格 切换或换档  Esc 返回";
const MCP_HINT: &str = "↑↓ 选择  ←→/Enter/空格 修改  S 管理 Server  Esc 返回";
const MCP_SERVERS_HINT: &str = "↑↓ 选择  Enter 编辑  Space 启用/禁用  A 添加  D 删除  Esc 返回";
const MCP_EDITOR_HINT: &str = "↑↓/Tab 换字段  ←→ 换档  Enter 编辑  Ctrl+S 保存  Esc 取消";
const SUBAGENTS_HINT: &str = "↑↓ 选择  Enter 修改  ←→ 换档  Esc 返回";
/// Skills 管理页：常驻可以多选，展开候选后用空格逐条勾选（浮层不收起）。
const SUGGESTION_HINT: &str = "↑↓ 选择  Enter 展开候选或看详情  空格 勾选常驻  Esc 返回";
const SUGGESTION_DETAIL_HINT: &str = "↑↓/滚轮 滚动  Esc 返回列表";
/// CLI 设置页：查看已登记的 CLI，连按两次 D 删除一项。
const CLIS_HINT: &str = "↑↓ 选择  Enter 查看介绍  D 删除（连按两次确认）  Esc 返回";
const CLIS_DETAIL_HINT: &str = "↑↓/滚轮 滚动  Esc 返回列表";
/// 提问建议页详情区一次显示的描述行数。
pub const SUGGESTION_DETAIL_ROWS: usize = 4;
const VISION_HINT: &str =
    "↑↓ 选择  空格 启用/停用  A 添加  D 删除  N 原生视觉  Ctrl+↑↓ 排序  Ctrl+S 保存  Esc 返回";
const MODEL_LIST_HINT: &str =
    "↑↓ 选择渠道或参数  Enter/→/空格 选择或切换  N 新建  D 删除  Esc 返回";
const MODEL_FORM_HINT: &str = "↑↓/Tab 换字段  Enter 编辑或展开候选  Ctrl+S 保存  Esc 返回列表";
const TTS_HINT: &str = "↑↓ 选择  ←→/Enter/空格 切换或编辑  Ctrl+S 保存  Esc 返回";
const FORM_HINT: &str = "↑↓/Tab 换字段  Enter 编辑或展开候选  Ctrl+S 保存  Esc 返回";
/// 工具输出压缩页的提示（模型选择与其余表单页同款，都是两个下拉）。
const COMPRESSION_HINT: &str = "↑↓/Tab 换字段  Enter 展开候选  Ctrl+S 保存  Esc 返回";
/// 联网搜索页的提示：凭据多一个 `Del`（清空草稿＝删掉磁盘上的这把凭据）。
const WEB_SEARCH_HINT: &str = "↑↓/Tab 换字段  Enter 编辑  Del 删除凭据  Ctrl+S 保存  Esc 返回";
const DECISION_LIST_HINT: &str =
    "↑↓ 选择  Enter/→ 编辑渠道、←/→ 切换开关  N 新建  D 删除  Esc 返回";
const DECISION_FORM_HINT: &str = "↑↓/Tab 换字段  Enter 编辑或展开候选  Ctrl+S 保存  Esc 返回列表";
const EMBEDDING_LIST_HINT: &str = "↑↓ 选择  Enter/→ 编辑渠道或切换开关  N 新建  D 删除  Esc 返回";
const EMBEDDING_FORM_HINT: &str = "↑↓/Tab 换字段  Enter 编辑  Ctrl+S 保存  Esc 返回列表";
/// 会话管理页：删除要按两次（先确认再执行），当前会话拒绝删除。
const SESSIONS_HINT: &str = "↑↓ 选择  D 删除（连按两次确认）  R 刷新  Esc 返回";
const MEMORY_HINT: &str = "↑↓ 选择  ←→/Enter/空格 切换  D 清空  O 打开目录  Esc 返回";
const WORKLOG_HINT: &str = "↑↓ 选择  ←→/Enter/空格 切换  D 清除  O 打开目录  Esc 返回";
/// 后台活跃页：两个开关选中即生效（拉起/停止托盘进程、登记/撤销自启动项）。
const BACKGROUND_HINT: &str = "↑↓ 选择  ←→/Enter/空格 切换  Esc 返回";
/// 沙盒页：列表字段用逗号分隔；保存后当场重建工具表。
const SANDBOX_HINT: &str = "↑↓/Tab 换字段  Enter 编辑或展开候选  Ctrl+S 保存  Esc 返回（列表用逗号分隔；保存后本会话即刻生效）";

/// 图像生成页 `provider` 字段的下标（隐藏字段的判定依据，与 `form.rs` 的字段表对齐）。
const IMAGE_GEN_PROVIDER_INDEX: usize = 1;
/// 图像生成页 `base_url` 字段的下标。
const IMAGE_GEN_BASE_URL_INDEX: usize = 2;
/// 图像生成页 `model` 字段的下标。
const IMAGE_GEN_MODEL_INDEX: usize = 4;

/// 按 [`FORM_KINDS`] 的顺序建好每页表单；宿主没给初值的页用空草稿。
///
/// 图像生成页的可见字段取决于服务商草稿，因此建好后再同步一次隐藏状态。
fn form_states(values: Vec<(FormKind, Vec<FieldValue>)>) -> Vec<FormState> {
    let mut forms: Vec<FormState> = FORM_KINDS
        .iter()
        .map(|kind| FormState::new(*kind, Vec::new()))
        .collect();
    for (kind, fields) in values {
        if let Some(slot) = forms.get_mut(kind.index()) {
            *slot = FormState::new(kind, fields);
        }
    }
    if let Some(form) = forms.get_mut(FormKind::ImageGen.index()) {
        let gemini = form_provider_is_gemini(form);
        form.set_gemini(gemini);
    }
    forms
}

/// 图像生成页草稿里的 `provider` 是否为 `gemini`。
fn form_provider_is_gemini(form: &FormState) -> bool {
    form.values()
        .get(IMAGE_GEN_PROVIDER_INDEX)
        .map(|value| value.text().trim().eq_ignore_ascii_case("gemini"))
        .unwrap_or(false)
}

/// 表单页一行的只读视图（渲染层用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormFieldView {
    pub label: &'static str,
    /// 值的显示文本（开关是两态文案，候选与模型项是界面文案）。
    pub value: String,
    /// 该字段能展开候选。
    pub has_menu: bool,
    /// 该字段正在输入。
    pub editing: bool,
    /// 该字段是当前聚焦项。
    pub focused: bool,
}

/// 输入态在字段行里显示的宽度（对映渠道表单按剩余宽度截断的做法）。
const FORM_INPUT_WIDTH: u16 = 40;

/// 渠道表单里展开的枚举候选（Provider / 协议）。
#[derive(Debug, Clone)]
pub struct ChannelDropdown {
    pub field: ChannelField,
    pub options: Vec<String>,
    pub selected: usize,
}

/// 渠道表单：正在编辑的副本 + 字段游标 + 临时编辑态。
#[derive(Debug, Clone)]
struct ChannelForm {
    row: ChannelRow,
    field: ChannelField,
    /// 展开的枚举候选（Provider / 协议）。
    dropdown: Option<ChannelDropdown>,
    /// 文本字段的输入缓冲（`None` 表示只在字段之间移动）。
    input: Option<Composer>,
    /// 正在编辑列表里的哪一条；`None` 表示这是还没落盘的草稿。
    index: Option<usize>,
    /// 是否新建出来的渠道。
    is_new: bool,
}

impl ChannelForm {
    /// 粘贴：文本字段直接落到输入态（没有输入态就先按当前字段进，对映 Textual 常驻 `Input`）。
    ///
    /// 模型 ID 列在这里只当普通文本处理，不触发自动检测——检测归 `Enter`。
    fn paste(&mut self, text: &str) -> bool {
        if self.input.is_none() {
            if !self.field.is_text() {
                return false;
            }
            self.dropdown = None;
            self.input = Some(channel_input_composer(&self.row, self.field));
        }
        paste_into(self.input.as_mut(), text)
    }
}

/// 模型管理页的界面状态：渠道列表 + 可选的渠道表单 + 「模型与参数」分区。
///
/// 分区里的行与渠道列表共用一套选中逻辑：前 `rows.len()` 行是渠道，之后依次是
/// [`ModelParamRow::ORDER`] 的参数行（`MODEL_PARAM_SECTION` 标题行不参与选中）。
#[derive(Debug, Clone)]
struct ModelManagementState {
    rows: Vec<ChannelRow>,
    default_key: String,
    selected: usize,
    form: Option<ChannelForm>,
    /// 「新建」用的模板（宿主从配置的默认渠道生成）。
    template: ChannelRow,
    /// 当前模型渠道 key（分区首行的取值）。
    model_key: String,
    window_tokens: i64,
    percent: i64,
    native_gpt: bool,
    codex_auto_review: bool,
    reasoning: String,
    status: String,
}

impl ModelManagementState {
    /// 分区行的起始行号（渠道行之后）。
    fn param_base(&self) -> usize {
        self.rows.len()
    }

    /// 渠道 + 分区行的总行数（标题行不计）。
    fn row_count(&self) -> usize {
        self.rows.len() + ModelParamRow::ORDER.len()
    }

    /// 选中行落在哪个分区参数上；选中的是渠道行时返回 `None`。
    fn param_selected(&self) -> Option<ModelParamRow> {
        ModelParamRow::ORDER
            .get(self.selected.checked_sub(self.param_base())?)
            .copied()
    }
}

pub struct SettingsState {
    selected: usize,
    focus: Focus,
    pane: Pane,
    dropdown: Option<Dropdown>,
    tools: ToolsState,
    mcp: McpState,
    subagents: SubagentsState,
    vision: VisionState,
    /// 提问建议页：一个开关与下方的 Skill 列表。
    suggestion: SuggestionState,
    /// CLI 设置页：已登记 CLI 的列表、详情与删除确认。
    clis: ClisState,
    model_management: ModelManagementState,
    decision_models: DecisionModelsState,
    embedding_models: EmbeddingModelsState,
    /// 每个表单页一份草稿，下标与 `FormKind::index` 一致。
    forms: Vec<FormState>,
    /// 每个表单页一份模型发现状态，下标与 `FormKind::index` 一致（不带模型选择的页留空）。
    model_discoveries: Vec<ModelDiscovery>,
    /// TTS 页的草稿状态机。
    tts: TtsState,
    /// 会话管理页：会话列表与删除确认。
    sessions: SessionsState,
    /// 记忆功能页：开关、遗忘时间与两个操作行。
    memory: MemoryState,
    /// 工作日志页：开关与两个操作行。
    worklog: WorklogState,
    /// 后台活跃页：常驻后台与开机自启动两个开关。
    background: BackgroundState,
    /// 本次渲染记录下来的可点区域：渲染只拿 `&self`，所以用 `RefCell`。
    hits: RefCell<Vec<HitRegion>>,
    /// 提问建议页详情正文上一次折行的总行数（渲染层写，滚轮/按键读）。
    suggestion_detail_total: std::cell::Cell<usize>,
    /// CLI 设置页详情正文上一次折行的总行数。
    cli_detail_total: std::cell::Cell<usize>,
    /// 鼠标悬停所在的行（事件层写、渲染层读，用来加亮那一行）。
    hover: Option<HitAction>,
}

impl SettingsState {
    pub fn new(values: SettingsValues) -> Self {
        let mut forms = form_states(values.form_values);
        // 联网搜索页的草稿由配置投影起步（引擎 + 凭据掩码），与其他表单页同一条初始化路径。
        if let Some(form) = forms.get_mut(FormKind::WebSearch.index()) {
            form.set_values(web_search::web_search_form_values(&values.web_search));
        }
        if let Some(form) = forms.get_mut(FormKind::Fetcher.index()) {
            form.set_values(fetcher::fetcher_form_values(&values.fetcher));
        }
        Self {
            selected: 0,
            focus: Focus::List,
            pane: Pane::for_row(ROW_ORDER[0]),
            dropdown: None,
            tools: ToolsState {
                rows: values.tools,
                selected: 0,
                approval: nearest_approval_mode(&values.approval_mode).to_string(),
                status: String::new(),
            },
            mcp: McpState {
                enabled: values.mcp.enabled,
                network: values.mcp.allow_external_network_tools,
                write: values.mcp.require_confirmation_for_write,
                command: values.mcp.require_confirmation_for_command,
                audit: values.mcp.audit_log_enabled,
                timeout: values.mcp.timeout_seconds,
                servers: values.mcp.servers,
                selected: 0,
                server_selected: 0,
                servers_view: false,
                editor: None,
                status: String::new(),
            },
            subagents: SubagentsState {
                rows: values.subagents,
                selected: 0,
                status: String::new(),
            },
            suggestion: SuggestionState {
                enabled: values.suggestion_enabled,
                model_kind: values.suggestion_model_kind,
                model_key: values.suggestion_model_key,
                skills: values.suggestion_skills,
                resident_skills: values.resident_skills,
                selected: 0,
                detail: None,
                status: String::new(),
            },
            clis: ClisState {
                rows: values.clis,
                selected: 0,
                detail: None,
                pending_delete: None,
                status: String::new(),
            },
            vision: VisionState {
                enabled: values.vision_enabled,
                models: values.vision_models,
                selected: 0,
                native: values.vision_native,
                native_previous: values.vision_native,
                status: String::new(),
            },
            model_management: ModelManagementState {
                rows: values.channels,
                default_key: values.default_channel_key,
                selected: 0,
                form: None,
                template: values.channel_template,
                model_key: values.model_key,
                window_tokens: values.context_window_tokens,
                percent: values.compaction_percent,
                native_gpt: values.native_gpt,
                codex_auto_review: values.codex_auto_review,
                reasoning: values.reasoning_effort,
                status: String::new(),
            },
            decision_models: DecisionModelsState {
                rows: values.decision_channels,
                switches: values.decision_switches,
                local: DecisionLocalState::new(values.decision_local),
                default_key: values.default_decision_key,
                selected: 0,
                form: None,
                template: values.decision_template,
                status: String::new(),
            },
            embedding_models: EmbeddingModelsState {
                groups: [
                    EmbeddingGroupState {
                        rows: values.embedding_channels,
                        default_key: values.default_embedding_key,
                        template: values.embedding_template,
                    },
                    EmbeddingGroupState {
                        rows: values.rerank_channels,
                        default_key: values.default_rerank_key,
                        template: values.rerank_template,
                    },
                ],
                enabled: values.embedding_enabled,
                rerank_enabled: values.rerank_enabled,
                selected: 0,
                form: None,
                status: String::new(),
            },
            forms,
            model_discoveries: FORM_KINDS.iter().map(|_| ModelDiscovery::new()).collect(),
            tts: TtsState::new(values.tts),
            sessions: SessionsState::default(),
            memory: {
                let mut memory = MemoryState::default();
                memory.sync(
                    values.memory_enabled,
                    values.memory_forget_after_days,
                    values.memory_dream,
                );
                memory
            },
            worklog: {
                let mut worklog = WorklogState::default();
                worklog.sync(values.worklog_enabled);
                worklog
            },
            background: {
                let mut background = BackgroundState::default();
                background.sync(
                    values.background.resident,
                    values.background.autostart,
                    values.background.running,
                    values.background.supported,
                );
                background
            },
            hits: RefCell::new(Vec::new()),
            suggestion_detail_total: std::cell::Cell::new(0),
            cli_detail_total: std::cell::Cell::new(0),
            hover: None,
        }
    }
}

#[cfg(test)]
mod tests;
