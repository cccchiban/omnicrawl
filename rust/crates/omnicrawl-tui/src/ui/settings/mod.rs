//! 设置面板：全屏两区（左侧一级项 + 右侧二级面板），对映
//! `omnicrawl/ui/fullscreen/screens/` 的 `parse` 与各 `*SettingsPane`。
//!
//! 界面层不碰配置与内核：状态机只产出 [`SettingsEvent`]，由 `app.rs` 去写盘、
//! 推内核、按需重建工具表，再把结果写回界面（成功/失败都只是一行状态文本）。
//! 这样设置面板可以脱离内核单独用 `TestBackend` 驱动。
//!
//! 已落地 `settings.py` 的一级菜单，以及模型管理、工具开关、联网搜索、子任务设置、视觉、
//! 顾问设置、工具输出压缩、消息脱敏、持续运转、隔离工作区、图像生成、沙盒等表单页、
//! TTS 页与 MCP 设置。

pub mod form;
pub mod hit;
pub mod picker;
pub mod render;
pub mod state;

use omnicrawl_config::features::subagents::SubAgentConfig;
use omnicrawl_config::models::llm::normalize_reasoning_effort;

pub use form::{FieldKind, FieldSpec, FieldValue, FormKind, FormState, FORM_KINDS};
pub use hit::{HitAction, HitRegion};
pub use picker::{split_token, ModelDiscovery};

pub use state::{
    channel_field_value, CliRow, decision_field_value, display_value, embedding_field_value,
    BackgroundRow, BackgroundValues,
    ChannelDropdown, ChannelField, ChannelFormView, ChannelRow, DecisionDropdown,
    DecisionField, DecisionFormView, DecisionLocalChange, DecisionLocalRow, DecisionLocalValues,
    DecisionRow, DecisionSwitchRow, Dropdown, DropdownField, EmbeddingChannelKind,
    EmbeddingField, EmbeddingFormView, EmbeddingRow, FetcherRow, Focus, McpChange, McpEditorRowView,
    mcp_args_text, mcp_pairs_text, McpRowView, McpServerDraft, McpServerRow,
    McpSettingsValues, WorklogRow, MemoryRow, ModelParamRow, OptionValue, Pane, SessionRow,
    SettingsChange,
    SettingsEvent,
    SettingsState, SettingsValues, SubagentChange, SubagentRow, SuggestionSkillRow, ToolSwitchRow,
    TtsChange, TtsChannelDraft, TtsChannelValues, TtsDraft, TtsRowView, TtsValues, VisionChange,
    VisionModelRef, WebSearchRow, DECISION_LOCAL_ROW_COUNT, DECISION_LOCAL_SECTION,
    DECISION_MODE_OPTIONS, DECISION_SWITCH_SECTION, MCP_EDITOR_FIELD_COUNT, MCP_EDITOR_LABELS,
    MCP_ROW_COUNT, MCP_ROW_LABELS, MCP_TIMEOUT_OPTIONS, MODEL_PARAM_SECTION,
    SUGGESTION_DETAIL_ROWS, TOOLS_APPROVAL_LABEL, TOOLS_APPROVAL_OPTIONS, TOOLS_APPROVAL_ROW,
    TTS_DEEPSEEK_VOICES, TTS_GEMINI_VOICES, TTS_OPENAI_VOICES, TTS_PROVIDER_OPTIONS,
    TTS_ROW_COUNT, TTS_ROW_LABELS, TTS_SPEED_OPTIONS, TTS_TRANSPORT_OPTIONS, MASKED_SECRET,
};

/// 一级设置项的自上而下顺序（对映 Python 的 `_SETTING_ORDER`）。
///
/// `mcp` 是 Rust 宿主额外暴露的一级项：Python 把 MCP 设置做成独立弹层
/// （`MCPSettingsScreen`）并由 `SettingsAction("mcp_settings")` 打开，Rust 的设置面板
/// 没有独立导航层，因此把它并入左侧列表，键名与 Python 的 `_build_complex_pane("mcp")` 一致。
pub const ROW_ORDER: [&str; 24] = [
    "model_management",
    "background",
    "decision_models",
    "embedding_models",
    "clis",
    "suggestion",
    "advisor",
    "tool_output_compression",
    "tools",
    "web_search",
    "fetcher",
    "mcp",
    "vision",
    "image_gen",
    "computer_use",
    "tts",
    "run_guard",
    "agent_workspace",
    "desensitization",
    "memory",
    "worklog",
    "subagents",
    "sessions",
    "sandbox",
];

/// 一级项的界面文案（对映 Python 的 `_row_labels`）；未知键回落为键名本身。
pub fn row_label(key: &str) -> String {
    let label = match key {
        "model_management" => "模型管理",
        "background" => "后台活跃",
        "decision_models" => "结构化决策模型",
        "embedding_models" => "向量模型",
        "clis" => "CLI 设置",
        "suggestion" => "skills管理",
        "advisor" => "顾问设置",
        "tool_output_compression" => "工具输出压缩",
        "tools" => "工具设置",
        "web_search" => "联网搜索",
        "fetcher" => "抓取引擎",
        "mcp" => "MCP 设置",
        "vision" => "视觉",
        "image_gen" => "图像生成",
        "computer_use" => "桌面操作",
        "tts" => "TTS 语音合成",
        "run_guard" => "持续运转",
        "agent_workspace" => "隔离工作区",
        "desensitization" => "消息脱敏",
        "memory" => "记忆功能",
        "worklog" => "工作日志",
        "subagents" => "子任务设置",
        "sessions" => "会话管理",
        "sandbox" => "沙盒",
        other => other,
    };
    label.to_string()
}

/// 常驻 Skill 的展示文本：`["a", "b"]` → `a、b`；空列表显示「无」。
///
/// 面板那一行与写盘后的状态行共用这一份文案，两处说法不会各写一套。
pub fn resident_skills_label(names: &[String]) -> String {
    if names.is_empty() {
        "无".to_string()
    } else {
        names.join("、")
    }
}

/// 子任务设置页的一个高级参数（对映 Python 的 `_SUBAGENT_ADVANCED_LABELS` 与
/// `_SUBAGENT_ADVANCED_OPTIONS`，键顺序与 `SUBAGENT_ADVANCED_SETTING_KEYS` 一致）。
pub struct SubagentAdvancedSpec {
    pub key: &'static str,
    pub label: &'static str,
    /// 可循环的档位。
    pub options: &'static [i64],
    /// 该键在配置里是浮点数：写盘时要用 `Float`，否则类型校验会拒绝。
    pub is_float: bool,
}

/// 子任务设置页的高级参数表。
pub const SUBAGENT_ADVANCED_SPECS: [SubagentAdvancedSpec; 5] = [
    SubagentAdvancedSpec {
        key: "default_timeout_seconds",
        label: "子任务超时（秒）",
        options: &[30, 60, 120, 300, 600, 1200, 3600],
        is_float: true,
    },
    SubagentAdvancedSpec {
        key: "model_request_concurrency",
        label: "模型请求并发数",
        options: &[1, 2, 3, 4],
        is_float: false,
    },
    SubagentAdvancedSpec {
        key: "verify_command_timeout_seconds",
        label: "验证检查超时（秒）",
        options: &[30, 60, 120, 180, 240, 360],
        is_float: false,
    },
    SubagentAdvancedSpec {
        key: "task_retention_minutes",
        label: "任务保留时间（分钟）",
        options: &[15, 30, 60, 120, 360, 1440, 10080],
        is_float: false,
    },
    SubagentAdvancedSpec {
        key: "result_summary_chars",
        label: "结果摘要上限（字符）",
        options: &[500, 1000, 2000, 4000, 6000, 10000, 20000, 50000],
        is_float: false,
    },
];

/// 子任务能力开关的标签表（键顺序与配置域的开关表一致）。
pub const SUBAGENT_SWITCH_LABELS: [(&str, &str); 6] = [
    ("allow_background", "允许后台运行"),
    ("allow_standard_agent", "允许标准子代理"),
    ("allow_fork", "允许 Fork 只读任务"),
    ("allow_worktree", "允许隔离工作区"),
    ("allow_shared_workspace_writes", "允许写入共享工作区"),
    ("enable_verify_agent", "启用验证代理"),
];

/// 子代理模型行在行列表里的键前缀（`<role>` 为角色名，按运行期口径小写）。
pub const SUBAGENT_MODEL_KEY_PREFIX: &str = "model:";
/// 子代理模型行的分区标题。
pub const SUBAGENT_MODEL_SECTION: &str = "子代理模型";
/// 未覆盖模型时的显示文本（恢复继承）。
pub const SUBAGENT_MODEL_INHERIT: &str = "继承主模型";

/// 构造某个子代理角色的模型行 key。
pub fn subagent_model_key(role: &str) -> String {
    format!("{SUBAGENT_MODEL_KEY_PREFIX}{}", role.trim().to_lowercase())
}

/// 从行 key 取出子代理角色名；不是模型行时为 `None`。
pub fn subagent_model_role(key: &str) -> Option<&str> {
    key.strip_prefix(SUBAGENT_MODEL_KEY_PREFIX)
}

/// 能力开关的一行取值：开关名 → 当前是否开启。
pub fn subagent_switch_value(config: &SubAgentConfig, key: &str) -> bool {
    match key {
        "allow_background" => config.allow_background,
        "allow_standard_agent" => config.allow_standard_agent,
        "allow_fork" => config.allow_fork,
        "allow_worktree" => config.allow_worktree,
        "allow_shared_workspace_writes" => config.allow_shared_workspace_writes,
        "enable_verify_agent" => config.enable_verify_agent,
        _ => false,
    }
}

/// 按档位表折算当前值并移动 `direction` 档（对映 Python 的档位循环：
/// 值不在候选里时先取最接近的一档，再移动）。
pub fn cycle_subagent_option(options: &[i64], current: i64, direction: isize) -> i64 {
    if options.is_empty() {
        return current;
    }
    let index = options
        .iter()
        .position(|option| *option == current)
        .unwrap_or_else(|| {
            options
                .iter()
                .enumerate()
                .min_by_key(|(_, option)| (**option - current).abs())
                .map(|(index, _)| index)
                .unwrap_or(0)
        });
    let count = options.len() as isize;
    options[((index as isize + direction).rem_euclid(count)) as usize]
}

/// 精确 Token 档位；272K 是 GPT 输入预算，400K 与 1050K 是总窗口。
pub const CONTEXT_WINDOW_OPTIONS_TOKENS: [i64; 16] = [
    32_000, 64_000, 128_000, 131_072, 200_000, 256_000, 272_000, 400_000,
    500_000, 512_000, 1_000_000, 1_024_000, 1_047_576, 1_050_000, 2_000_000, 2_048_000,
];

/// 上下文压缩阈值候选（百分比，5 为一个单位）。
pub const CONTEXT_COMPACTION_PERCENT_OPTIONS: [i64; 19] = [
    5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95,
];

/// 把任意上下文窗口折算到候选档位，取最接近的一档（单位 Token）。
pub fn nearest_context_window_tokens(window_tokens: i64) -> i64 {
    CONTEXT_WINDOW_OPTIONS_TOKENS
        .iter()
        .copied()
        .min_by_key(|option| option.abs_diff(window_tokens))
        .unwrap_or(128_000)
}

/// 把任意百分比折算到候选档位（对映 `_context_compaction_percent`）。
pub fn nearest_compaction_percent(percent: i64) -> i64 {
    CONTEXT_COMPACTION_PERCENT_OPTIONS
        .iter()
        .copied()
        .min_by_key(|option| (option - percent).abs())
        .unwrap_or(80)
}

/// 推理强度的候选（对映 Python 的 `_REASONING_OPTIONS` 与 `_REASONING_LABELS`）。
pub const REASONING_OPTIONS: [(&str, &str); 6] = [
    ("none", "关闭"),
    ("low", "低"),
    ("medium", "中"),
    ("high", "高"),
    ("xhigh", "超高"),
    ("max", "最大"),
];

/// 把任意推理强度值折算到候选（`Select` 必须命中候选，与 Python 同义）。
///
/// 别名表（`x_high` / `extra_high` / `off` / `med` …）来自配置域
/// [`normalize_reasoning_effort`]，与 Python 的 `_REASONING_EFFORT_ALIASES` 同源；
/// 未识别或折算出 `disabled` 的值一律落到候选首项 `none`（Python 里设置页只在
/// 六个候选之间选择，`disabled` 不出现）。
pub fn normalize_reasoning(value: &str) -> String {
    let canonical = normalize_reasoning_effort(value).unwrap_or("none");
    REASONING_OPTIONS
        .iter()
        .map(|(option, _)| *option)
        .find(|option| *option == canonical)
        .unwrap_or("none")
        .to_string()
}

/// 推理强度的中文文案。
///
/// 已识别的档位（含别名）给出中文文案；配置域不认得的值回落为候选首项的取值
/// `none`——与设置页只展示六档候选、不会凭空造出一个未知档位同义。
pub fn reasoning_label(effort: &str) -> String {
    match normalize_reasoning_effort(effort) {
        Ok(canonical) => REASONING_OPTIONS
            .iter()
            .find(|(option, _)| *option == canonical)
            .map(|(_, label)| (*label).to_string())
            .unwrap_or_else(|| canonical.to_string()),
        Err(_) => "none".to_string(),
    }
}

/// 上下文长度的候选（文案 + Token）。
pub fn context_window_options() -> Vec<(String, i64)> {
    CONTEXT_WINDOW_OPTIONS_TOKENS
        .iter()
        .map(|tokens| (context_window_label(*tokens), *tokens))
        .collect()
}

pub fn context_window_label(tokens: i64) -> String {
    if tokens % 1000 == 0 {
        format!("{}K", tokens / 1000)
    } else {
        let fraction = format!("{:03}", tokens % 1000);
        format!("{}.{}K", tokens / 1000, fraction.trim_end_matches('0'))
    }
}

/// 上下文压缩阈值的候选（文案 + 百分比）。
pub fn context_compaction_options() -> Vec<(String, i64)> {
    CONTEXT_COMPACTION_PERCENT_OPTIONS
        .iter()
        .map(|percent| (format!("{percent}%"), *percent))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_order_covers_every_label() {
        for key in ROW_ORDER {
            assert_ne!(row_label(key), key, "一级项 {key} 缺少界面文案");
        }
    }

    #[test]
    fn nearest_options_snap_to_candidates() {
        assert_eq!(nearest_context_window_tokens(128_000), 128_000);
        assert_eq!(nearest_context_window_tokens(1), 32_000);
        assert_eq!(nearest_context_window_tokens(300_000), 272_000);
        for tokens in CONTEXT_WINDOW_OPTIONS_TOKENS {
            assert_eq!(nearest_context_window_tokens(tokens), tokens);
        }
        assert_eq!(nearest_compaction_percent(80), 80);
        assert_eq!(nearest_compaction_percent(83), 85);
        assert_eq!(nearest_compaction_percent(0), 5);
    }

    #[test]
    fn reasoning_options_match_python_table() {
        assert_eq!(normalize_reasoning("X-High"), "xhigh");
        assert_eq!(normalize_reasoning("  MAX "), "max");
        assert_eq!(
            normalize_reasoning("ultra"),
            "none",
            "未知档位折算到候选首项"
        );
        assert_eq!(reasoning_label("xhigh"), "超高");
        assert_eq!(reasoning_label("none"), "关闭");
        assert_eq!(reasoning_label("没见过的值"), "none");
    }

    #[test]
    fn subagent_cycle_snaps_and_wraps() {
        let options = [1, 2, 3, 4];
        assert_eq!(cycle_subagent_option(&options, 2, 1), 3);
        assert_eq!(cycle_subagent_option(&options, 4, 1), 1, "到顶回第一档");
        assert_eq!(cycle_subagent_option(&options, 1, -1), 4, "到底回最后一档");
        assert_eq!(
            cycle_subagent_option(&options, 9, 0),
            4,
            "值不在候选里时先取最接近的一档"
        );
        assert_eq!(cycle_subagent_option(&[], 5, 1), 5, "空档位表原样返回");

        // 删掉「最大并发数」「每批最大任务数」后，超时项前移到第一档。
        let timeouts = SUBAGENT_ADVANCED_SPECS[0].options;
        assert_eq!(SUBAGENT_ADVANCED_SPECS[0].key, "default_timeout_seconds");
        assert!(SUBAGENT_ADVANCED_SPECS[0].is_float, "子任务超时是浮点配置");
        assert_eq!(cycle_subagent_option(timeouts, 30, -1), 3600);
    }

    #[test]
    fn field_options_preserve_exact_token_counts() {
        let window = context_window_options();
        assert_eq!(window.len(), CONTEXT_WINDOW_OPTIONS_TOKENS.len());
        assert_eq!(window.first(), Some(&("32K".to_string(), 32_000)));
        assert_eq!(window.last(), Some(&("2048K".to_string(), 2_048_000)));
        assert!(window.windows(2).all(|pair| pair[0].1 < pair[1].1));
        for (label, tokens) in [
            ("131.072K", 131_072), ("200K", 200_000), ("272K", 272_000),
            ("400K", 400_000), ("500K", 500_000), ("1000K", 1_000_000),
            ("1047.576K", 1_047_576), ("1050K", 1_050_000), ("2000K", 2_000_000),
        ] {
            assert!(window.contains(&(label.to_string(), tokens)), "缺少 {label}");
        }
        assert_eq!(context_window_label(131_072), "131.072K");
        assert_eq!(context_window_label(1_047_576), "1047.576K");

        let percent = context_compaction_options();
        assert_eq!(percent.len(), 19);
        assert_eq!(percent[0], ("5%".to_string(), 5));
        assert_eq!(percent[18], ("95%".to_string(), 95));
    }
}
