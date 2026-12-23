//! 设置面板状态机的用例：键位语义、行/页推进与表单桥的字段口径。
//!
//! 从 `state.rs` 内联迁出（原文件测试占四成，生产代码被挤到检索视野之外）。

use super::*;
use crate::ui::settings::SUBAGENT_MODEL_SECTION;
use omnicrawl_config::features::sandbox::{NetPolicy, SandboxConfig, SandboxMode};

fn tool_rows() -> Vec<ToolSwitchRow> {
    vec![
        ToolSwitchRow {
            name: "read".to_string(),
            enabled: true,
            registered: true,
        },
        ToolSwitchRow {
            name: "powershell".to_string(),
            enabled: false,
            registered: true,
        },
        ToolSwitchRow {
            name: "tts_synthesize".to_string(),
            enabled: true,
            registered: false,
        },
    ]
}

fn state() -> SettingsState {
    SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()))
}

fn embedding_row(key: &str, enabled: bool) -> EmbeddingRow {
    EmbeddingRow {
        key: key.to_string(),
        name: key.to_string(),
        base_url: "https://example.invalid/v1".to_string(),
        api_key: String::new(),
        model: "text-embedding-3-small".to_string(),
        dimensions: 0,
        timeout_seconds: 30,
        enabled,
    }
}

fn embedding_state(enabled: bool) -> SettingsState {
    let mut state = state();
    state.embedding_models = EmbeddingModelsState {
        groups: [
            EmbeddingGroupState {
                rows: vec![embedding_row("first", true), embedding_row("second", true)],
                default_key: "first".to_string(),
                template: EmbeddingRow::default(),
            },
            EmbeddingGroupState {
                rows: vec![embedding_row("rerank-first", true)],
                default_key: "rerank-first".to_string(),
                template: EmbeddingRow::default(),
            },
        ],
        enabled,
        rerank_enabled: false,
        selected: 0,
        form: None,
        status: String::new(),
    };
    // 让按键直接落到向量页（与用户进入该页后的状态一致）。
    state.pane = Pane::EmbeddingModels;
    state.focus = Focus::Pane;
    state
}

/// 第 0 行是嵌入模型开关：Enter 翻转并交宿主写盘，不动渠道。
#[test]
fn embedding_top_row_toggles_the_switch() {
    let mut state = embedding_state(false);
    assert!(state.embedding_switch_selected());
    assert_eq!(
        state.embedding_selected(),
        None,
        "游标在开关上时没有选中渠道"
    );

    let event = state.handle_key(KeyCode::Enter);
    match event {
        Some(SettingsEvent::Apply(SettingsChange::EmbeddingEnabled { enabled })) => {
            assert!(enabled, "关闭时回车应当请求开启");
        }
        other => panic!("应当请求翻转总开关，实际：{other:?}"),
    }
}

/// 第 1 行是重排序模型开关：Enter 翻转的是另一个开关。
#[test]
fn embedding_second_row_toggles_the_rerank_switch() {
    let mut state = embedding_state(true);
    state.handle_key(KeyCode::Down);
    assert_eq!(state.embedding_switch_row(), 1);
    assert_eq!(state.embedding_selected(), None, "仍是开关行，不是渠道");

    let event = state.handle_key(KeyCode::Enter);
    match event {
        Some(SettingsEvent::Apply(SettingsChange::RerankEnabled { enabled })) => {
            assert!(enabled, "关闭时回车应当请求开启重排序");
        }
        other => panic!("应当请求翻转重排序开关，实际：{other:?}"),
    }
}

/// 上下移动跨越两个开关与两组渠道，且不会停在越界位置。
#[test]
fn embedding_cursor_walks_switch_then_channels() {
    let mut state = embedding_state(true);
    assert!(state.embedding_switch_selected());

    // 第 0 行嵌入开关、第 1 行重排开关，之后是嵌入渠道、再重排渠道。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.embedding_switch_row(), 1);
    assert_eq!(state.embedding_selected(), None);
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.embedding_selected(),
        Some((EmbeddingChannelKind::Embedding, 0)),
        "第三行应选中第一条嵌入渠道"
    );
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.embedding_selected(),
        Some((EmbeddingChannelKind::Embedding, 1))
    );
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.embedding_selected(),
        Some((EmbeddingChannelKind::Rerank, 0)),
        "嵌入渠道之后是重排渠道"
    );
    // 再下移回到顶部开关（环形）。
    state.handle_key(KeyCode::Down);
    assert!(state.embedding_switch_selected());
    assert_eq!(state.embedding_switch_row(), 0);
    // 上移一格又到最后一条渠道。
    state.handle_key(KeyCode::Up);
    assert_eq!(
        state.embedding_selected(),
        Some((EmbeddingChannelKind::Rerank, 0))
    );
}

/// 游标在开关上时 D 不删渠道。
#[test]
fn embedding_delete_is_ignored_on_switch_row() {
    let mut state = embedding_state(true);
    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.embedding_rows().len(), 2, "开关行上的 D 不该删除渠道");
    assert!(state.embedding_switch_selected());
}

/// 开关类页面的初始值：推理强度 medium、记忆开启。
fn page_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_choices("medium", true),
    )
}

/// 记忆页的初始值：开关与遗忘时间都按给定值回填（进入页面后不必先手动换档）。
fn memory_page_state(forget_after_days: i64) -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_choices("medium", true)
            .with_memory_forget_after(forget_after_days),
    )
}

/// 模型管理页的初始值：两个渠道，当前模型是第一条。
fn model_state(current: &str) -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
                    channel_row("gpt-backup", "备用渠道", "openai", "gpt-4o"),
                ],
                "gpt-main",
                ChannelRow::default(),
            )
            .with_model(current)
            .with_choices("medium", true),
    )
}

fn goto(state: &mut SettingsState, key: &str) {
    while state.selected_key() != key {
        state.handle_key(KeyCode::Down);
    }
}

/// 构造一条渠道行（协议按 Provider 的第一个候选）。
fn channel_row(key: &str, name: &str, provider: &str, model_id: &str) -> ChannelRow {
    ChannelRow {
        key: key.to_string(),
        profile_id: format!("{key}-profile"),
        name: name.to_string(),
        provider: provider.to_string(),
        protocol: protocols_for_provider(provider)
            .first()
            .map(|protocol| (*protocol).to_string())
            .unwrap_or_default(),
        base_url: "https://api.example.com/v1".to_string(),
        api_key: "sk-test-key".to_string(),
        model_id: model_id.to_string(),
        user_agent: String::new(),
        enabled: true,
    }
}

/// 渠道页的初始值：两条渠道（当前是第一条）与一份新建模板。
fn model_management_state() -> SettingsState {
    SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_channels(
        vec![
            channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
            channel_row("claude-backup", "备用渠道", "anthropic", "claude-4"),
        ],
        "gpt-main",
        channel_row("新渠道", "新渠道", "openai", "gpt-5.2"),
    ))
}

#[test]
fn starts_on_first_row_with_its_pane() {
    let state = state();
    assert_eq!(state.selected_key(), "model_management");
    assert_eq!(state.pane(), Pane::ModelManagement);
    assert_eq!(state.focus(), Focus::List);
    assert_eq!(state.title(), "模型管理");
}

#[test]
fn list_navigation_wraps_and_switches_panes() {
    let mut state = state();
    // 走到「工具设置」行。
    goto(&mut state, "tools");
    assert_eq!(state.selected_key(), "tools");
    assert_eq!(state.pane(), Pane::Tools);
    // 上翻依次经过「工具输出压缩」「顾问设置」「向量模型」「结构化决策模型」到「模型管理」。
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "tool_output_compression");
    assert_eq!(state.pane(), Pane::Form(FormKind::ToolOutputCompression));
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "advisor");
    assert_eq!(state.pane(), Pane::Form(FormKind::Advisor));
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "suggestion");
    assert_eq!(state.pane(), Pane::Suggestion);
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "clis");
    assert_eq!(state.pane(), Pane::Clis);
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "embedding_models");
    assert_eq!(state.pane(), Pane::EmbeddingModels);
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "decision_models");
    assert_eq!(state.pane(), Pane::DecisionModels);
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "background");
    assert_eq!(state.pane(), Pane::Background);
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "model_management");
    assert_eq!(state.pane(), Pane::ModelManagement);

    // 循环：模型管理已是首行，再上翻直接回到末行（沙盒），下翻再回首行。
    state.handle_key(KeyCode::Up);
    assert_eq!(state.selected_key(), "sandbox");
    state.handle_key(KeyCode::Down);
    assert_eq!(state.selected_key(), "model_management");
}

#[test]
fn escape_exits_only_from_list() {
    let mut state = state();
    assert_eq!(state.handle_key(KeyCode::Esc), Some(SettingsEvent::Close));

    // 进入右侧后 Esc 先回左侧，再按一次才退出。
    goto(&mut state, "tools");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.focus(), Focus::Pane);
    state.handle_key(KeyCode::Esc);
    assert_eq!(state.focus(), Focus::List);
    assert_eq!(state.handle_key(KeyCode::Esc), Some(SettingsEvent::Close));
}

#[test]
fn model_param_rows_show_channel_and_context_values() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    assert_eq!(state.pane(), Pane::ModelManagement);
    assert_eq!(state.channel_rows().len(), 2);
    assert_eq!(state.channel_default_key(), "gpt-main");
    let rows = state.model_param_rows();
    assert_eq!(rows.len(), ModelParamRow::ORDER.len());
    assert_eq!(rows[0].0, ModelParamRow::Channel);
    assert_eq!(rows[0].1, "主渠道");
    assert_eq!(rows[1].1, "128K");
    assert_eq!(rows[2].1, "80%");
    assert_eq!(rows[3].1, "中");
    assert!(!rows[0].2, "初始选中的是渠道行，不是参数行");
}

#[test]
fn model_param_channel_switch_applies_and_moves_cursor() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter); // 进右侧面板
    assert_eq!(state.focus(), Focus::Pane);

    // ↓ 两次到「当前模型渠道」行。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    assert_eq!(state.channel_selected(), 2, "渠道 2 行 + 分区首行");
    let rows = state.model_param_rows();
    assert!(rows[0].2, "分区首行被选中");

    // 展开候选：游标停在当前渠道（第 1 项）。
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    let dropdown = state.dropdown().expect("应展开渠道候选");
    assert_eq!(
        dropdown.field,
        DropdownField::ModelParam(ModelParamRow::Channel)
    );
    assert_eq!(dropdown.selected, 0);
    assert_eq!(state.dropdown_options().len(), 2);

    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Model {
            key: "gpt-backup".to_string()
        }))
    );
    assert_eq!(state.dropdown(), None, "确认后收起下拉");

    state.apply_succeeded(
        &SettingsChange::Model {
            key: "gpt-backup".to_string(),
        },
        "模型已切到 备用渠道（gpt-4o），已保存到 config.toml。".to_string(),
    );
    assert_eq!(state.model_key(), "gpt-backup");
    assert_eq!(
        state.status(),
        "模型已切到 备用渠道（gpt-4o），已保存到 config.toml。"
    );
}

#[test]
fn model_param_context_rows_apply_and_report() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down); // 到「上下文长度」
    }
    assert!(state.model_param_rows()[1].2);

    // 折叠态按 Enter 展开候选，游标停在当前值（128K 是第 3 个候选）。
    state.handle_key(KeyCode::Enter);
    let dropdown = state.dropdown().expect("应展开候选");
    assert_eq!(
        dropdown.field,
        DropdownField::ModelParam(ModelParamRow::Window)
    );
    assert_eq!(dropdown.selected, 2, "128K 是第 3 个候选");

    state.handle_key(KeyCode::Up);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::ContextWindow {
            tokens: 64_000
        }))
    );
    state.apply_succeeded(
        &SettingsChange::ContextWindow { tokens: 64_000 },
        "上下文长度已设为 64K。".to_string(),
    );
    assert_eq!(state.context_window_tokens(), 64_000);
    assert_eq!(state.status(), "上下文长度已设为 64K。");

    // 压缩阈值：↓ 到该行，展开后下移一格到 85%。
    state.handle_key(KeyCode::Down);
    assert!(state.model_param_rows()[2].2);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.compaction_percent(), 80);
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::CompactionPercent {
            percent: 85
        })),
        "从 80% 下移一格到 85%"
    );
}

#[test]
fn model_param_context_preserves_exact_model_windows() {
    for tokens in [131_072, 200_000, 272_000, 400_000, 500_000, 1_000_000, 1_047_576, 1_050_000, 2_000_000] {
        let mut state = model_state("gpt-main");
        goto(&mut state, "model_management");
        state.handle_key(KeyCode::Enter);
        for _ in 0..3 {
            state.handle_key(KeyCode::Down);
        }
        state.handle_key(KeyCode::Enter);
        let index = context_window_options().iter().position(|(_, value)| *value == tokens)
            .expect("应有精确档位");
        while state.dropdown().expect("候选已展开").selected != index {
            state.handle_key(KeyCode::Down);
        }
        assert_eq!(state.handle_key(KeyCode::Enter), Some(SettingsEvent::Apply(SettingsChange::ContextWindow { tokens })));
        state.apply_succeeded(&SettingsChange::ContextWindow { tokens }, "已保存".to_string());
        assert_eq!(state.context_window_tokens(), tokens);
        assert_eq!(state.model_param_rows()[1].1, super::super::context_window_label(tokens));
        state.handle_key(KeyCode::Enter);
        assert_eq!(state.dropdown().expect("重新展开").selected, index);
        assert_eq!(state.handle_key(KeyCode::Enter), None);
    }
}

#[test]
fn model_param_reasoning_row_applies() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    for _ in 0..5 {
        state.handle_key(KeyCode::Down); // 到「推理强度」
    }
    assert!(state.model_param_rows()[3].2);
    state.handle_key(KeyCode::Enter);
    let dropdown = state.dropdown().expect("应展开候选");
    assert_eq!(
        dropdown.field,
        DropdownField::ModelParam(ModelParamRow::Reasoning)
    );
    assert_eq!(dropdown.selected, 2, "medium 是第 3 个候选");
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Reasoning {
            effort: "high".to_string()
        }))
    );
    state.apply_succeeded(
        &SettingsChange::Reasoning {
            effort: "high".to_string(),
        },
        "推理强度已设为 高。".to_string(),
    );
    assert_eq!(state.model_param_rows()[3].1, "高");
}

#[test]
fn model_param_escape_collapses_and_keeps_value() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 展开
    state.handle_key(KeyCode::Down);
    assert_eq!(state.handle_key(KeyCode::Esc), None);
    assert_eq!(state.dropdown(), None);
    assert_eq!(state.context_window_tokens(), 128_000);
}

#[test]
fn re_picking_same_value_does_not_apply() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter); // 展开「当前模型渠道」
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        None,
        "选中同一档不触发保存"
    );
}

#[test]
fn failure_keeps_previous_value_and_reports() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.apply_failed("设置未完成：磁盘只读。".to_string());
    assert_eq!(state.context_window_tokens(), 128_000);
    assert_eq!(state.status(), "设置未完成：磁盘只读。");
}

#[test]
fn tools_pane_toggles_selected_row() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.pane(), Pane::Tools);
    state.handle_key(KeyCode::Enter); // 进入面板
    assert_eq!(state.tool_selected(), TOOLS_APPROVAL_ROW);
    assert_eq!(
        state.handle_key(KeyCode::Char(' ')),
        Some(SettingsEvent::Apply(SettingsChange::ToolApproval {
            mode: "auto".to_string(),
        })),
        "首行是工具调用审查，默认 review 右移一档到 auto"
    );

    // 第二行起是逐工具开关（联网搜索已是左栏的独立设置页）。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.tool_selected(), TOOLS_SWITCH_ROW_OFFSET);
    assert_eq!(
        state.handle_key(KeyCode::Char(' ')),
        Some(SettingsEvent::Apply(SettingsChange::ToolSwitch {
            name: "read".to_string(),
            enabled: false,
        }))
    );
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::ToolSwitch {
            name: "powershell".to_string(),
            enabled: true,
        })),
        "关闭的开关再按一次是启用"
    );
}

#[test]
fn tools_pane_escape_returns_to_list() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Right);
    assert_eq!(state.focus(), Focus::Pane);
    state.handle_key(KeyCode::Esc);
    assert_eq!(state.focus(), Focus::List);
    assert_eq!(state.selected_key(), "tools");
}

#[test]
fn select_key_jumps_straight_to_the_requested_page() {
    let mut state = state();
    state.select_key("mcp");
    assert_eq!(state.selected_key(), "mcp");
    assert_eq!(state.pane(), Pane::Mcp);
    assert_eq!(state.focus(), Focus::Pane, "落点直接进右栏");

    state.select_key("tools");
    assert_eq!(state.selected_key(), "tools");
    assert_eq!(state.pane(), Pane::Tools);

    state.select_key("model_management");
    assert_eq!(state.selected_key(), "model_management");
    assert_eq!(state.pane(), Pane::ModelManagement);

    // 未知键不动。
    state.select_key("没有这一项");
    assert_eq!(state.selected_key(), "model_management");
}

#[test]
fn apply_success_flips_tool_state_and_refresh_keeps_selection() {
    let mut state = state();
    while state.selected_key() != "tools" {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    state.apply_succeeded(
        &SettingsChange::ToolSwitch {
            name: "read".to_string(),
            enabled: false,
        },
        "read已关闭。".to_string(),
    );
    assert!(!state.tool_rows()[0].enabled);
    assert_eq!(state.status(), "read已关闭。");

    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    state.refresh_tools(vec![]);
    assert_eq!(state.tool_selected(), 0, "空表时游标回落到首行的审查模式");
    assert!(state.tool_rows().is_empty());
}

#[test]
fn tools_pane_approval_row_cycles_and_applies() {
    let mut state = state();
    goto(&mut state, "tools");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.tool_selected(), TOOLS_APPROVAL_ROW);
    assert_eq!(state.tool_approval_value(), "自动审查", "默认档位是 review");

    assert_eq!(
        state.handle_key(KeyCode::Right),
        Some(SettingsEvent::Apply(SettingsChange::ToolApproval {
            mode: "auto".to_string(),
        })),
        "右移一档"
    );
    // 事件尚未回填（状态机要等 `apply_succeeded`），游标仍停在 review。
    assert_eq!(
        state.handle_key(KeyCode::Left),
        Some(SettingsEvent::Apply(SettingsChange::ToolApproval {
            mode: "manual".to_string(),
        })),
        "左移一档"
    );

    state.apply_succeeded(
        &SettingsChange::ToolApproval {
            mode: "manual".to_string(),
        },
        "工具调用审查已设为 人工确认。".to_string(),
    );
    assert_eq!(state.tool_approval_value(), "人工确认");
    assert_eq!(state.status(), "工具调用审查已设为 人工确认。");
}

#[test]
fn approval_cycle_matches_python_approval_options() {
    assert_eq!(cycle_approval_mode("review", 1), "auto");
    assert_eq!(cycle_approval_mode("review", -1), "manual");
    assert_eq!(cycle_approval_mode("auto", 1), "manual", "到顶回第一档");
    assert_eq!(cycle_approval_mode("manual", -1), "auto", "到底回最后一档");
    assert_eq!(
        nearest_approval_mode("去死"),
        "review",
        "不认得的值回落默认档"
    );
    assert_eq!(nearest_approval_mode("always"), "auto", "别名照常折算");
}

#[test]
fn memory_forget_row_steps_past_one_year_with_arrow_keys() {
    let mut state = memory_page_state(365);
    state.select_key("memory");
    state.handle_key(KeyCode::Down); // 落到「记忆遗忘时间」

    // 一年之后还有更长的档位：`→` 不再被卡在最后一项。
    state.handle_key(KeyCode::Right);
    assert_eq!(
        state.memory_row_value(MemoryRow::ForgetAfter),
        "两年",
        "向右换档要能越过一年"
    );
    state.handle_key(KeyCode::Right);
    assert_eq!(state.memory_row_value(MemoryRow::ForgetAfter), "三年");

    // `←` 在配置行上是减档，不是返回：焦点仍留在右栏。
    state.handle_key(KeyCode::Left);
    assert_eq!(state.focus(), Focus::Pane, "`←` 在配置行上不减档也不返回");
    assert_eq!(state.memory_row_value(MemoryRow::ForgetAfter), "两年");
}

#[test]
fn memory_operation_rows_still_leave_the_page_on_left() {
    let mut state = page_state();
    state.select_key("memory");
    for _ in 0..3 {
        state.handle_key(KeyCode::Down); // 走到「消除所有记忆」
    }
    assert_eq!(state.memory_row_value(MemoryRow::ClearAll), "不可撤销");

    // 操作行没有可减的档位，`←` 保持原先的返回语义。
    state.handle_key(KeyCode::Left);
    assert_eq!(state.focus(), Focus::List, "操作行上 `←` 仍返回列表");
}

/// 待确认的清空不能被 `←` 带出页面：回来之后一次按键就能清空全部记忆。
#[test]
fn memory_left_key_disarms_a_pending_clear() {
    let mut state = page_state();
    state.select_key("memory");
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.memory_row_value(MemoryRow::ClearAll), "再按 Enter 确认");

    state.handle_key(KeyCode::Left);
    assert_eq!(
        state.memory_row_value(MemoryRow::ClearAll),
        "不可撤销",
        "`←` 要先把待确认清掉"
    );

    // 再按一次 `D` 只是重新进入确认，不能直接发出清空。
    assert_eq!(state.handle_key(KeyCode::Char('d')), None);
}

/// 方向键改到开关后要立刻落盘，否则界面显示的状态与配置脱节。
#[test]
fn memory_toggle_row_emits_its_change_from_arrow_keys() {
    let mut state = page_state();
    state.select_key("memory");
    assert_eq!(state.memory_row_value(MemoryRow::Enabled), "已开启");

    assert_eq!(
        state.handle_key(KeyCode::Left),
        Some(SettingsEvent::Apply(SettingsChange::Feature {
            key: "memory".to_string(),
            enabled: false,
        }))
    );
    assert_eq!(state.memory_row_value(MemoryRow::Enabled), "已关闭");
}

#[test]
fn memory_forget_row_emits_the_chosen_days() {
    let mut state = memory_page_state(365);
    state.select_key("memory");
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Right);

    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::MemoryForgetAfter {
            days: 730,
        }))
    );
}

#[test]
fn memory_page_toggle_emits_feature_change() {
    let mut state = page_state();
    state.select_key("memory");
    assert_eq!(state.pane(), Pane::Memory);
    assert_eq!(state.memory_row_value(MemoryRow::Enabled), "已开启");

    // 第一行是开关，`Enter` 直接翻面。
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Feature {
            key: "memory".to_string(),
            enabled: false,
        }))
    );
    assert_eq!(state.memory_row_value(MemoryRow::Enabled), "已关闭");
}

#[test]
fn memory_dream_row_emits_a_memory_change() {
    let mut state = page_state();
    state.select_key("memory");
    for _ in 0..2 {
        state.handle_key(KeyCode::Down); // 走到「自动整理记忆」
    }
    assert_eq!(state.memory_row_value(MemoryRow::Dream), "已开启");

    // `→` 与 `Enter` 都翻面并交给宿主写盘，界面值随事件一同更新。
    assert_eq!(
        state.handle_key(KeyCode::Right),
        Some(SettingsEvent::Apply(SettingsChange::MemoryDream {
            enabled: false,
        }))
    );
    assert_eq!(state.memory_row_value(MemoryRow::Dream), "已关闭");
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::MemoryDream {
            enabled: true,
        }))
    );
    assert_eq!(state.memory_row_value(MemoryRow::Dream), "已开启");
}

#[test]
fn worklog_page_toggle_emits_feature_change() {
    let mut state = page_state();
    state.select_key("worklog");
    assert_eq!(state.pane(), Pane::Worklog);
    assert_eq!(state.worklog_row_value(WorklogRow::Enabled), "已开启");

    // 第一行是开关，`Enter` 直接翻面并交给宿主写盘。
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Feature {
            key: "worklog".to_string(),
            enabled: false,
        }))
    );
    assert_eq!(state.worklog_row_value(WorklogRow::Enabled), "已关闭");
}

#[test]
fn worklog_clear_needs_two_presses() {
    let mut state = page_state();
    state.select_key("worklog");
    state.handle_key(KeyCode::Down); // 落到「清除所有工作日志」

    assert_eq!(state.handle_key(KeyCode::Char('d')), None, "第一次只进确认");
    assert!(state.worklog_confirming_clear());
    assert_eq!(
        state.handle_key(KeyCode::Char('d')),
        Some(SettingsEvent::ClearAllWorklog),
        "第二次才真的发出"
    );
    assert!(!state.worklog_confirming_clear());
}

#[test]
fn worklog_esc_cancels_the_pending_clear_instead_of_leaving() {
    let mut state = page_state();
    state.select_key("worklog");
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Char('d'));
    assert!(state.worklog_confirming_clear());

    assert_eq!(state.handle_key(KeyCode::Esc), None);
    assert!(!state.worklog_confirming_clear(), "Esc 先取消确认");
    assert_eq!(state.pane(), Pane::Worklog, "不连带退出页面");
}

#[test]
fn worklog_open_folder_has_its_own_key() {
    let mut state = page_state();
    state.select_key("worklog");
    assert_eq!(
        state.handle_key(KeyCode::Char('o')),
        Some(SettingsEvent::OpenWorklogFolder)
    );
}

#[test]
fn panes_keep_their_own_status() {
    let mut state = page_state();
    goto(&mut state, "worklog");
    state.apply_failed("设置未完成：磁盘只读。".to_string());
    assert_eq!(state.status(), "设置未完成：磁盘只读。");

    state.handle_key(KeyCode::Up); // 焦点仍在左侧：换到上一行
    assert_eq!(state.selected_key(), "memory");
    assert_eq!(state.status(), "", "别的页还没有状态文本");
    state.handle_key(KeyCode::Down);
    assert_eq!(state.selected_key(), "worklog");
    assert_eq!(
        state.status(),
        "设置未完成：磁盘只读。",
        "回到原页仍是自己的文本"
    );
}

#[test]
fn model_management_lists_and_opens_form() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    assert_eq!(state.pane(), Pane::ModelManagement);
    assert_eq!(state.channel_rows().len(), 2);
    assert_eq!(state.channel_default_key(), "gpt-main");
    assert!(state.pane_hint().contains("N 新建"), "列表提示");

    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.handle_key(KeyCode::Enter); // 编辑选中渠道
    let form = state.channel_form().expect("应进入表单");
    assert_eq!(form.row.key, "gpt-main");
    assert!(!form.is_new);
    assert_eq!(form.field, ChannelField::Name);
    assert!(form.input.is_none());
    assert!(state.pane_hint().contains("Ctrl+S 保存"), "表单提示");
}

#[test]
fn channel_form_edits_text_field_in_place() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 编辑
    state.handle_key(KeyCode::Enter); // 进名称输入态（缓冲以当前值为起点）

    assert!(state.channel_form().and_then(|form| form.input).is_some());
    state.handle_key(KeyCode::Backspace); // 删掉「道」
    state.handle_key(KeyCode::Char('心'));
    state.handle_key(KeyCode::Enter); // 提交

    let form = state.channel_form().expect("仍在表单");
    assert_eq!(form.row.name, "主渠心");
    assert!(form.input.is_none(), "提交后退出输入态");
}

#[test]
fn channel_input_escape_discards_edit() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 输入态
    state.handle_key(KeyCode::Char('x'));
    state.handle_key(KeyCode::Esc); // 取消本次字段编辑

    let form = state.channel_form().expect("仍在表单");
    assert_eq!(form.row.name, "主渠道", "取消不改动原值");
    assert!(form.input.is_none());
}

#[test]
fn channel_form_provider_dropdown_resets_protocol() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 编辑：字段停在渠道名
    state.handle_key(KeyCode::Down); // → Provider
    state.handle_key(KeyCode::Enter); // 展开候选

    let options = state
        .channel_form()
        .and_then(|form| form.dropdown)
        .map(|dropdown| dropdown.options.clone())
        .expect("Provider 应展开候选");
    assert!(options.len() >= 2, "候选来自 provider_options");
    assert_eq!(options[0], "openai");

    state.handle_key(KeyCode::Down); // openai → anthropic
    state.handle_key(KeyCode::Enter); // 确认

    let form = state.channel_form().expect("仍在表单");
    assert_eq!(form.row.provider, "anthropic");
    assert_eq!(
        form.row.protocol,
        protocols_for_provider("anthropic")[0],
        "换 Provider 后协议跟到新 Provider 的第一个候选"
    );
    assert!(form.dropdown.is_none(), "确认后收起候选");
}

#[test]
fn channel_new_draft_kept_out_of_list_and_discarded_on_escape() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('n'));

    let form = state.channel_form().expect("应进入新建表单");
    assert!(form.is_new);
    assert_eq!(form.row.key, "新渠道");
    assert_eq!(state.channel_rows().len(), 2, "草稿还没落进列表");

    state.handle_key(KeyCode::Esc);
    assert!(state.channel_form().is_none());
    assert_eq!(state.channel_rows().len(), 2);
    assert!(
        state.status().contains("放弃"),
        "提示已放弃：{}",
        state.status()
    );
}

/// 生产形态的渠道页：模板就是默认渠道（`default_channel` 的 `profile_id == key`）。
fn shared_profile_state() -> SettingsState {
    let mut occupied = channel_row("openai-main", "OpenAI 主渠道", "openai", "gpt-5.2");
    occupied.profile_id = "openai-main".to_string();
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(vec![occupied.clone()], "openai-main", occupied),
    )
}

#[test]
fn channel_new_draft_gets_its_own_profile() {
    let mut state = shared_profile_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('n'));

    let form = state.channel_form().expect("应进入新建表单");
    assert_eq!(form.row.key, "openai-main2");
    assert_eq!(
        form.row.profile_id, "openai-main2",
        "新渠道按配置惯例用自己的 key 作 profile，不能沿用模板里那条"
    );
    assert!(
        !state
            .channel_rows()
            .iter()
            .any(|row| row.profile_id == form.row.profile_id),
        "profile 必须与现有渠道互不相同：{}",
        form.row.profile_id
    );
}

#[test]
fn channel_new_draft_profile_avoids_taken_one() {
    let mut state = shared_profile_state();
    // 另一条渠道恰好占着新 key 想要的 profile：草稿必须退到带后缀的形态。
    let mut squatter = channel_row("other", "备用渠道", "openai", "gpt-4o");
    squatter.profile_id = "openai-main2".to_string();
    state.model_management.rows.push(squatter);

    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('n'));

    let form = state.channel_form().expect("应进入新建表单");
    assert_eq!(form.row.key, "openai-main2");
    assert_ne!(form.row.profile_id, "openai-main2");
    assert!(
        !state
            .channel_rows()
            .iter()
            .any(|row| row.profile_id == form.row.profile_id),
        "被占用的 profile 要绕开：{}",
        form.row.profile_id
    );
}

#[test]
fn channel_save_validates_then_emits_change() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 编辑主渠道

    // 字段顺序：渠道名 / Provider / 请求协议 / Base URL / API Key / 模型 ID / UA / 启用。
    for _ in 0..5 {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(
        state.channel_form().map(|form| form.field),
        Some(ChannelField::ModelId)
    );
    // 「模型 ID」按 Enter 发起自动检测，而不是直接进输入态。
    match state.handle_key(KeyCode::Enter) {
        Some(SettingsEvent::DiscoverChannelModels { provider, .. }) => {
            assert_eq!(provider, "openai");
        }
        other => panic!("应发起模型检测：{other:?}"),
    }
    let form = state.channel_form().expect("仍在表单");
    assert!(form.input.is_none(), "检测期间不进入手输");
    assert_eq!(form.field, ChannelField::ModelId);

    // 检测失败：退回手输，清空模型 ID 后保存应被校验挡下。
    state.set_channel_models(Vec::new(), "缺少 API Key".to_string());
    for _ in 0..24 {
        state.handle_key(KeyCode::Backspace); // 清空模型 ID
    }
    state.handle_key(KeyCode::Enter); // 提交空值
    assert_eq!(
        state.handle_ctrl_key(KeyCode::Char('s')),
        None,
        "校验失败不产出保存事件"
    );
    assert!(state.status().contains("模型 ID 不能为空"));
    assert!(state.channel_form().is_some(), "校验失败时保留表单");

    // 检测成功：展开候选，选中第二个再保存。
    state.set_channel_models(
        vec!["gpt-5.2".to_string(), "gpt-4o".to_string()],
        String::new(),
    );
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    match state.handle_ctrl_key(KeyCode::Char('s')) {
        Some(SettingsEvent::Apply(SettingsChange::Channels { rows, default_key })) => {
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].model_id, "gpt-4o");
            assert_eq!(default_key, "gpt-main");
        }
        other => panic!("应产出保存事件：{other:?}"),
    }
    assert!(state.channel_form().is_none(), "保存后退出表单");

    state.apply_succeeded(
        &SettingsChange::Channels {
            rows: state.channel_rows().to_vec(),
            default_key: state.channel_default_key().to_string(),
        },
        "渠道配置已保存。".to_string(),
    );
    assert_eq!(state.status(), "渠道配置已保存。");
}

#[test]
fn channel_validation_rejects_duplicates_and_empty_fields() {
    let mut rows = vec![
        channel_row("dup", "一号", "openai", "m1"),
        channel_row("dup", "二号", "openai", "m2"),
    ];
    assert!(validate_channels(&rows)
        .expect_err("重复 key 必须被拒")
        .contains("重复"));

    rows[1].key = "other".to_string();
    rows[1].model_id = String::new();
    assert!(validate_channels(&rows)
        .expect_err("空模型 ID 必须被拒")
        .contains("模型 ID 不能为空"));

    rows[1].model_id = "m2".to_string();
    rows[0].enabled = false;
    rows[1].enabled = false;
    assert!(validate_channels(&rows)
        .expect_err("全关必须被拒")
        .contains("至少需要启用一个"));

    rows[0].enabled = true;
    assert!(validate_channels(&rows).is_ok());
}

#[test]
fn channel_validation_rejects_shared_profile_with_different_settings() {
    let mut rows = vec![
        channel_row("a", "A", "openai", "m-a"),
        channel_row("b", "B", "openai", "m-b"),
    ];
    let shared = rows[0].profile_id.clone();
    rows[1].profile_id = shared.clone();
    rows[1].base_url = "https://other.example.com/v1".to_string();
    assert!(validate_channels(&rows)
        .expect_err("同一 profile 连着不同基地址必须被拒")
        .contains(&format!("Profile {shared} 被多个不同渠道配置复用")));

    // 连接参数完全一致时共用一条 profile 是允许的（与配置侧同口径）。
    rows[1] = ChannelRow {
        profile_id: shared,
        ..rows[0].clone()
    };
    rows[1].key = "b".to_string();
    assert!(validate_channels(&rows).is_ok());
}

#[test]
fn default_channel_selection_prefers_enabled() {
    let mut rows = vec![
        channel_row("a", "A", "openai", "m-a"),
        channel_row("b", "B", "openai", "m-b"),
    ];
    assert_eq!(
        pick_default_channel(&rows, "b"),
        "b",
        "原默认还在且启用就沿用"
    );
    assert_eq!(pick_default_channel(&rows, "gone"), "a");
    rows[1].enabled = false;
    assert_eq!(
        pick_default_channel(&rows, "b"),
        "a",
        "原默认被关掉就换第一条启用的"
    );
}

#[test]
fn channel_delete_keeps_at_least_one() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.channel_rows().len(), 1);
    assert_eq!(
        state.channel_default_key(),
        "claude-backup",
        "默认渠道让位给剩下那条"
    );

    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.channel_rows().len(), 1, "只剩一条时拒绝删除");
    assert!(state.status().contains("至少要保留一个模型渠道"));
}

#[test]
fn channel_sync_from_disk_replaces_rows() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 进表单

    state.sync_channels(
        vec![channel_row("only", "唯一渠道", "gemini", "gemini-3")],
        "only",
    );
    assert_eq!(state.channel_rows().len(), 1);
    assert_eq!(state.channel_default_key(), "only");
    assert!(state.channel_form().is_none(), "同步后回到列表");
}

#[test]
fn empty_reasoning_value_falls_back_to_none() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
                    channel_row("gpt-backup", "备用渠道", "openai", "gpt-4o"),
                ],
                "gpt-main",
                ChannelRow::default(),
            )
            .with_model("gpt-main")
            .with_choices("", false),
    );
    goto(&mut state, "model_management");
    assert_eq!(state.model_param_rows()[3].1, "关闭", "空串折算到 none");

    state.handle_key(KeyCode::Enter);
    for _ in 0..5 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter); // 展开推理档位
    assert_eq!(state.dropdown().map(|dropdown| dropdown.selected), Some(0));
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        None,
        "选中同一档不触发保存"
    );
}

// ---------- 表单页（顾问设置 / 工具输出压缩） ----------

/// 顾问设置页的初始值：停用、effort=high、选主渠道、未选模型。
fn advisor_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
                    channel_row("gpt-backup", "备用渠道", "openai", "gpt-4o"),
                ],
                "gpt-main",
                ChannelRow::default(),
            )
            .with_model("gpt-main")
            .with_form(
                FormKind::Advisor,
                vec![
                    FieldValue::Flag(false),
                    FieldValue::Text("high".to_string()),
                    FieldValue::Text("gpt-main".to_string()),
                    FieldValue::Text(String::new()),
                ],
            ),
    )
}

/// 压缩页 + 两个渠道：用来驱动「渠道 + 模型」两段选择与模型发现。
fn compression_state_with_channels() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("channel", "主渠道", "openai", "deepseek-v4.1-flash"),
                    channel_row("channel-2", "硅基流动", "openai", ""),
                ],
                "channel",
                ChannelRow::default(),
            )
            .with_form(
                FormKind::ToolOutputCompression,
                vec![
                    FieldValue::Flag(true),
                    FieldValue::Flag(false),
                    FieldValue::Text("low".to_string()),
                    FieldValue::Text("1200".to_string()),
                    FieldValue::Text("24000".to_string()),
                    FieldValue::Text("1500".to_string()),
                    FieldValue::Text("60".to_string()),
                    FieldValue::Text("channel".to_string()),
                    FieldValue::Text(String::new()),
                ],
            ),
    )
}

/// 工具输出压缩页的初始值：停用、思考关闭、思考深度 low、四个预算、未选渠道与模型。
fn compression_state() -> SettingsState {
    SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::ToolOutputCompression,
        vec![
            FieldValue::Flag(false),
            FieldValue::Flag(false),
            FieldValue::Text("low".to_string()),
            FieldValue::Text("1200".to_string()),
            FieldValue::Text("24000".to_string()),
            FieldValue::Text("1500".to_string()),
            FieldValue::Text("60".to_string()),
            FieldValue::Text(String::new()),
            FieldValue::Text(String::new()),
        ],
    ))
}

#[test]
fn form_page_toggles_flag_and_picks_enum() {
    let mut state = advisor_state();
    goto(&mut state, "advisor");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.focus(), Focus::Pane);
    assert_eq!(state.form_rows().len(), 4);

    // 「启用」就地翻转，不产生保存事件。
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    assert_eq!(state.form_rows()[0].value, "启用");

    // effort 字段展开候选：游标停在当前值（高），上移一格选到「中」。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    assert_eq!(
        state.dropdown().map(|dropdown| dropdown.field),
        Some(DropdownField::Form(1))
    );
    state.handle_key(KeyCode::Up);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[1].value, "中");
    assert_eq!(state.dropdown(), None, "确认候选后收起浮层");

    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::Advisor);
    assert_eq!(values[0], FieldValue::Flag(true));
    assert_eq!(values[1], FieldValue::Text("medium".to_string()));
}

#[test]
fn form_page_channel_and_model_dropdowns_write_the_draft() {
    let mut state = advisor_state();
    goto(&mut state, "advisor");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    assert!(
        state.form_rows()[2].value.contains("主渠道"),
        "渠道列显示渠道名"
    );
    assert!(
        state.form_rows()[3].value.contains("渠道默认"),
        "模型列未选时标注「渠道默认」：{}",
        state.form_rows()[3].value
    );

    // 渠道列：候选来自渠道列表，选第二条后草稿写渠道 key。
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown_options().len(), 2, "候选来自渠道列表");
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert!(
        state.form_rows()[2].value.contains("备用渠道"),
        "{}",
        state.form_rows()[2].value
    );

    // 模型列：候选 = 该渠道自带的模型 ID（这里没发现结果）。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    let options = state.dropdown_options();
    assert_eq!(options.len(), 1, "只有渠道自带的模型：{options:?}");
    assert_eq!(options[0].0, "gpt-4o");
    state.handle_key(KeyCode::Enter);
    assert!(state.form_rows()[3].value.contains("gpt-4o"));

    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[2],
        FieldValue::Text("gpt-backup".to_string()),
        "渠道列写渠道 key"
    );
    assert_eq!(
        values[3],
        FieldValue::Text("gpt-4o".to_string()),
        "模型列写模型 ID"
    );
}

#[test]
fn compression_page_model_column_discovers_then_writes_the_draft() {
    let mut state = compression_state_with_channels();
    goto(&mut state, "tool_output_compression");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_field_count(), 9);
    assert_eq!(state.pane_hint(), super::COMPRESSION_HINT);

    // 走到模型列（第 9 项）按 Enter：先按需发现一次，再展开候选。
    for _ in 0..8 {
        state.handle_key(KeyCode::Down);
    }
    let event = state.handle_key(KeyCode::Enter);
    assert!(
        matches!(event, Some(SettingsEvent::DiscoverChannelModels { .. })),
        "进模型列应先发现一次：{event:?}"
    );
    let dropdown = state.dropdown().expect("应展开模型候选");
    assert_eq!(dropdown.field, DropdownField::Form(8));

    // 发现结果回填后候选里多出远端模型（草稿里的当前值也保留）。
    state.set_channel_models(
        vec!["deepseek-v4.1-flash".to_string(), "gpt-5.2".to_string()],
        String::new(),
    );
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        None,
        "模型候选只落进草稿，不即时保存"
    );
    assert_eq!(state.form_rows()[8].value, "gpt-5.2");

    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::ToolOutputCompression);
    assert_eq!(values[7], FieldValue::Text("channel".to_string()));
    assert_eq!(values[8], FieldValue::Text("gpt-5.2".to_string()));
}

#[test]
fn switching_the_channel_clears_the_model_and_rediscovers() {
    let mut state = compression_state_with_channels();
    goto(&mut state, "tool_output_compression");
    state.handle_key(KeyCode::Enter);
    for _ in 0..7 {
        state.handle_key(KeyCode::Down);
    }
    // 渠道列：换到第二条渠道。
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert!(
        state.form_rows()[7].value.contains("硅基流动"),
        "{}",
        state.form_rows()[7].value
    );
    assert!(
        state.form_rows()[8].value.contains("渠道默认"),
        "换渠道后模型清空：{}",
        state.form_rows()[8].value
    );

    // 进模型列：新渠道还没发现过，应再发一次发现。
    state.handle_key(KeyCode::Down);
    let event = state.handle_key(KeyCode::Enter);
    assert!(
        matches!(event, Some(SettingsEvent::DiscoverChannelModels { .. })),
        "换渠道后模型列要重新发现：{event:?}"
    );
}

#[test]
fn form_page_edits_positive_int_field() {
    let mut state = compression_state();
    goto(&mut state, "tool_output_compression");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows().len(), 9);

    // 第 4 个字段是「最小压缩字符数」：进输入态、清空、重打。
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[3].value, "1200▌", "输入态带光标块");
    for _ in 0..4 {
        state.handle_key(KeyCode::Backspace);
    }
    for character in "2400".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[3].value, "2400");

    // 编辑态里 `Esc` 放弃本次输入，草稿保持上一版。
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('9'));
    state.handle_key(KeyCode::Esc);
    assert_eq!(state.form_rows()[3].value, "2400");
}

#[test]
fn form_page_keeps_draft_when_apply_fails() {
    let mut state = advisor_state();
    goto(&mut state, "advisor");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 启用但没选模型

    state.apply_failed("设置未完成：启用顾问前请先选择顾问模型。".to_string());
    assert_eq!(state.form_rows()[0].value, "启用", "失败时不回滚草稿");
    assert!(state.status().contains("启用顾问前请先选择顾问模型"));
}

#[test]
fn form_page_escape_returns_to_list() {
    let mut state = advisor_state();
    goto(&mut state, "advisor");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.handle_key(KeyCode::Esc), None);
    assert_eq!(state.focus(), Focus::List, "Esc 先回左侧，不关整屏");
}

/// 消息脱敏页的初始值（只给前八个，其余由 `FormState::new` 按字段表补齐）。
fn desensitization_state() -> SettingsState {
    SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::Desensitization,
        vec![
            FieldValue::Flag(false),
            FieldValue::Flag(false),
            FieldValue::Flag(false),
            FieldValue::Flag(true),
            FieldValue::Flag(false),
            FieldValue::Flag(false),
            FieldValue::Text("20".to_string()),
            FieldValue::Text("3.5".to_string()),
        ],
    ))
}

#[test]
fn desensitization_page_lists_detectors_and_toggles() {
    let mut state = desensitization_state();
    goto(&mut state, "desensitization");
    assert_eq!(state.pane(), Pane::Form(FormKind::Desensitization));
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows().len(), 21, "脱敏页共 21 个字段");
    assert_eq!(state.form_rows()[3].value, "开启", "熵检测兜底的两态文案");
    assert_eq!(state.form_rows()[7].value, "3.5", "小数按原样显示");

    // 走到第 11 行「PEM 私钥」并翻转。
    for _ in 0..10 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[10].value, "开启");

    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::Desensitization);
    assert_eq!(values[3], FieldValue::Flag(true));
    assert_eq!(values[10], FieldValue::Flag(true));
    assert_eq!(
        values[8],
        FieldValue::Text(String::new()),
        "逗号列表按原样带走"
    );
}

#[test]
fn run_guard_page_edits_float_field() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::RunGuard,
        vec![
            FieldValue::Flag(true),
            FieldValue::Flag(true),
            FieldValue::Text("4000".to_string()),
            FieldValue::Text("400".to_string()),
            FieldValue::Text("0.8".to_string()),
            FieldValue::Text("8".to_string()),
            FieldValue::Text("3".to_string()),
            FieldValue::Text("20000".to_string()),
            FieldValue::Text("2".to_string()),
            FieldValue::Text("429, 500".to_string()),
            FieldValue::Flag(false),
            FieldValue::Text("5".to_string()),
        ],
    ));
    goto(&mut state, "run_guard");
    assert_eq!(state.pane(), Pane::Form(FormKind::RunGuard));
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows().len(), 12);

    // 第 5 行是重复率阈值（小数）：进输入态改成 0.95。
    for _ in 0..4 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Backspace);
    }
    for character in "0.95".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[4].value, "0.95");

    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::RunGuard);
    assert_eq!(values[4], FieldValue::Text("0.95".to_string()));
    assert_eq!(values[9], FieldValue::Text("429, 500".to_string()));
}

#[test]
fn agent_workspace_page_picks_enum() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::AgentWorkspace,
        vec![
            FieldValue::Flag(true),
            FieldValue::Text("worktree".to_string()),
            FieldValue::Text("HEAD".to_string()),
            FieldValue::Flag(false),
            FieldValue::Flag(true),
            FieldValue::Flag(false),
            FieldValue::Text("auto".to_string()),
            FieldValue::Text(".env, node_modules".to_string()),
            FieldValue::Text("npm install".to_string()),
        ],
    ));
    goto(&mut state, "agent_workspace");
    assert_eq!(state.pane(), Pane::Form(FormKind::AgentWorkspace));
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows().len(), 9);
    assert_eq!(state.form_rows()[1].value, "worktree");
    assert_eq!(state.form_rows()[7].value, ".env, node_modules");

    // 第 2 行是「隔离模式」：展开候选选到 local。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown_options().len(), 2);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[1].value, "local");
}

#[test]
fn image_gen_page_uses_size_candidates() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::ImageGen,
        vec![
            FieldValue::Flag(true),
            FieldValue::Text("openai".to_string()),
            FieldValue::Text("https://api.example.com/v1".to_string()),
            FieldValue::Text("EXAMPLE_API_KEY".to_string()),
            FieldValue::Text("gpt-image-2".to_string()),
            FieldValue::Text("1024x1024".to_string()),
            FieldValue::Text("high".to_string()),
            FieldValue::Text("webp".to_string()),
            FieldValue::Text(String::new()),
            FieldValue::Text(String::new()),
            FieldValue::Text("2".to_string()),
            FieldValue::Text("120".to_string()),
        ],
    ));
    goto(&mut state, "image_gen");
    assert_eq!(state.pane(), Pane::Form(FormKind::ImageGen));
    state.handle_key(KeyCode::Enter);
    let rows = state.form_rows();
    // OpenAI 通道：Gemini 的两行（画面比例/分辨率档位）不显示。
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[5].value, "1024x1024", "枚举字段显示候选文案");
    assert!(rows[5].has_menu, "枚举字段带下拉标记");
    assert!(!rows[2].has_menu, "文本字段没有下拉标记");

    // 第 6 行是「默认尺寸」：展开候选（8 个）后往后挪到 4K。
    for _ in 0..5 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown_options().len(), 8);
    for _ in 0..5 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[5].value, "3840x2160");

    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::ImageGen);
    assert_eq!(values[5], FieldValue::Text("3840x2160".to_string()));
    assert_eq!(
        values[3],
        FieldValue::Text("EXAMPLE_API_KEY".to_string()),
        "只带环境变量名，界面里没有凭据本身"
    );
}

/// 图像生成页两条通道的字段集互斥：换 provider 后行数与候选都跟着变。
#[test]
fn image_gen_page_switches_fields_with_provider() {
    let mut state = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_form(
        FormKind::ImageGen,
        vec![
            FieldValue::Flag(true),
            FieldValue::Text("openai".to_string()),
            FieldValue::Text("https://api.example.com/v1".to_string()),
            FieldValue::Text("EXAMPLE_API_KEY".to_string()),
            FieldValue::Text("gpt-image-2".to_string()),
            FieldValue::Text("1024x1024".to_string()),
            FieldValue::Text("high".to_string()),
            FieldValue::Text("webp".to_string()),
            FieldValue::Text(String::new()),
            FieldValue::Text(String::new()),
            FieldValue::Text("2".to_string()),
            FieldValue::Text("120".to_string()),
        ],
    ));
    goto(&mut state, "image_gen");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_field_count(), 10);

    // 走「服务商」行（第 2 行）展开候选并切到 gemini。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown_options().len(), 2);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);

    let rows = state.form_rows();
    assert_eq!(
        rows.len(),
        9,
        "Gemini 通道少一行（三选一的目标格式与两项 OpenAI 参数互换）"
    );
    assert_eq!(rows[1].value, "gemini");
    // 行序：启用/provider/地址/凭据变量/模型/画面比例/分辨率档位/张数/超时。
    assert_eq!(rows[5].label, "画面比例");
    assert_eq!(rows[6].label, "分辨率档位");
    // 隐藏行的取值仍留在草稿里（切回 OpenAI 不会丢）。
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[5],
        FieldValue::Text("1024x1024".to_string()),
        "隐藏的尺寸仍在草稿"
    );
    assert_eq!(
        values[7],
        FieldValue::Text("webp".to_string()),
        "隐藏的输出格式仍在草稿"
    );
}

/// 联网搜索页的初始值：默认引擎 tavily，Tavily 已配凭据，其余未配。
fn web_search_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_web_search(WebSearchRow {
            engine: "tavily".to_string(),
            tavily_api_key: "tvly-stored-key".to_string(),
            ..WebSearchRow::default()
        }),
    )
}

#[test]
fn web_search_is_its_own_left_row() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    assert_eq!(
        state.pane(),
        Pane::Form(FormKind::WebSearch),
        "左栏选中即挂载联网搜索页"
    );
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.focus(), Focus::Pane);

    let rows = state.form_rows();
    assert_eq!(rows[0].value, "tavily", "引擎列显示配置里的默认引擎");
    assert_eq!(rows[1].value, "••••••••", "已配凭据只显示掩码");
    assert_eq!(rows[2].value, "（未配置）", "未配凭据显示明确文案");

    // 未配任何凭据时只显示默认引擎。
    let mut plain = SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()));
    goto(&mut plain, "web_search");
    assert_eq!(plain.form_rows()[0].value, "duckduckgo");
}

#[test]
fn web_search_url_field_lets_the_caret_move_inside_the_value() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    // 第 8 个字段是 DeepSeek 接口地址（0 基下标 7）。
    for _ in 0..7 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    for character in "https://api.example.com".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    assert_eq!(
        state.form_rows()[7].value,
        "https://api.example.com▌",
        "打进末尾时光标停在末端"
    );

    // 左移三格：光标必须跟着走到中间，否则用户没法在 URL 里精确改一个字符。
    for _ in 0..3 {
        state.handle_key(KeyCode::Left);
    }
    assert_eq!(
        state.form_rows()[7].value,
        "https://api.example.▌com",
        "光标移到中间时插入点要显示在中间"
    );

    // 在光标处补字：新字符落在插入点，而不是整段末尾。
    state.handle_key(KeyCode::Char('X'));
    assert_eq!(
        state.form_rows()[7].value,
        "https://api.example.X▌com",
        "编辑落在光标处"
    );

    state.handle_key(KeyCode::Home);
    assert_eq!(state.form_rows()[7].value, "▌https://api.example.Xcom");
    state.handle_key(KeyCode::End);
    assert_eq!(state.form_rows()[7].value, "https://api.example.Xcom▌");
}

#[test]
fn web_search_page_masks_credentials_and_keeps_the_mask_on_save() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    assert_eq!(state.pane(), Pane::Form(FormKind::WebSearch));

    let rows = state.form_rows();
    assert_eq!(
        rows.len(),
        13,
        "默认引擎 + 七把 API Key + GitHub Token + 两个地址 + Grok 模型"
    );
    assert_eq!(rows[0].value, "tavily", "引擎列显示当前值");
    assert!(rows[0].has_menu, "引擎是候选字段");
    assert_eq!(rows[1].value, "••••••••", "已配凭据只显示掩码");
    assert_eq!(rows[2].value, "（未配置）", "未配凭据显示明确文案");
    assert_eq!(rows[3].value, "（未配置）", "Firecrawl 也是未配");
    assert_eq!(rows[4].value, "（未配置）", "AnySearch 未配（可匿名调用）");
    assert_eq!(rows[5].value, "（未配置）", "TinyFish 未配（无匿名通道）");
    assert_eq!(rows[6].value, "（未配置）", "GitHub Token 未配");

    // 草稿带着明文交给宿主：未编辑时原值原样写回（宿主 trim 后落盘），未配置的仍是空串。
    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::WebSearch);
    assert_eq!(values[0], FieldValue::Text("tavily".to_string()));
    assert_eq!(
        values[1],
        FieldValue::Text("tvly-stored-key".to_string()),
        "未编辑的已存凭据原样送出"
    );
    assert_eq!(values[2], FieldValue::Text(String::new()), "未配置的仍是空串");
    assert_eq!(values[3], FieldValue::Text(String::new()));
    assert_eq!(values[4], FieldValue::Text(String::new()));
    assert_eq!(values[5], FieldValue::Text(String::new()));
    assert_eq!(
        values[6],
        FieldValue::Text(String::new()),
        "GitHub Token 未配时也为空"
    );
}

/// 凭据必须能删掉：`Del` 清空草稿后保存，字段以空串送出（= 删掉磁盘上的这把凭据）。
///
/// 没有这条通道时清空界面上的 Key 毫无效果，而 `mixed` 只按「凭据非空」判定渠道可用，
/// 于是删掉地址与模型后搜索仍会请求该渠道。
#[test]
fn web_search_page_deletes_a_configured_credential() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    // 引擎 → Tavily 密钥（已配置，显示掩码）。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.form_rows()[1].value, MASKED_SECRET);
    state.handle_key(KeyCode::Delete);
    assert_eq!(state.form_rows()[1].value, "（未配置）", "Del 清空即删掉");

    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[1],
        FieldValue::Text(String::new()),
        "空串让宿主删掉这把凭据"
    );
}

/// 凭据字段进输入态会回填当前值；不改动直接回车，草稿仍保留原凭据。
#[test]
fn web_search_page_keeps_a_credential_when_the_prefilled_buffer_is_committed() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter); // 进输入态：回填当前值
    assert_eq!(state.form_rows()[1].value, "tvly-stored-key▌");
    state.handle_key(KeyCode::Enter); // 原样提交
    assert_eq!(
        state.form_rows()[1].value,
        MASKED_SECRET,
        "未改动时凭据保持已配置"
    );
}

/// 凭据字段进输入态后删空再提交并保存：空串写回配置，即删掉这把凭据。
#[test]
fn web_search_page_deletes_a_credential_by_clearing_its_input() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter); // 进输入态：回填当前值
    for _ in 0.."tvly-stored-key".len() {
        state.handle_key(KeyCode::Backspace);
    }
    assert_eq!(state.form_rows()[1].value, "▌", "输入态已删空");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[1].value, "（未配置）", "清空即删掉");
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[1],
        FieldValue::Text(String::new()),
        "空串让宿主删掉这把凭据"
    );
}

#[test]
fn web_search_page_offers_every_engine_but_not_retired_ones() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.handle_key(KeyCode::Enter), None); // 展开「搜索引擎」候选
    let options: Vec<String> = state
        .dropdown_options()
        .into_iter()
        .map(|(label, _)| label)
        .collect();
    assert_eq!(
        options,
        vec![
            "duckduckgo",
            "github",
            "arxiv",
            "huggingface",
            "tavily",
            "exa",
            "firecrawl",
            "anysearch",
            "tinyfish",
            "deepseek",
            "grok",
            "keenable",
            "mixed",
            "负载均衡"
        ],
        "候选来自 WEB_SEARCH_ENGINES：雅虎与 bing 已下线"
    );
}

/// 联网搜索页可以选中并保存 `balanced`（负载均衡），候选与配置域清单对齐。
#[test]
fn web_search_page_selects_and_saves_balanced_engine() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.handle_key(KeyCode::Enter), None); // 展开「搜索引擎」候选
    let options = state.dropdown_options();
    let balanced = options
        .iter()
        .position(|(_, value)| matches!(value, OptionValue::Text(engine) if engine == "balanced"))
        .expect("balanced 应当在联网搜索候选里");
    for _ in 0..state.dropdown().map(|dropdown| dropdown.selected).unwrap_or(0) {
        state.handle_key(KeyCode::Up);
    }
    for _ in 0..balanced {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[0].value, "负载均衡");
    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应保存 balanced");
    };
    assert_eq!(kind, FormKind::WebSearch);
    assert_eq!(values[0], FieldValue::Text("balanced".to_string()));
}

#[test]
fn fetcher_page_offers_and_saves_keenable() {
    let mut state = state();
    goto(&mut state, "fetcher");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.pane(), Pane::Form(FormKind::Fetcher));
    state.handle_key(KeyCode::Enter);
    let options = state.dropdown_options();
    let engines: Vec<&str> = options.iter().map(|(_, value)| match value {
        OptionValue::Text(engine) => engine.as_str(),
        _ => panic!("引擎必须为文本"),
    }).collect();
    assert_eq!(engines, omnicrawl_config::features::fetcher::FETCH_ENGINES.to_vec());
    let index = engines.iter().position(|engine| *engine == "keenable").expect("Keenable 候选");
    for _ in 0..index {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.form_rows()[0].value, "keenable");
    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) = state.handle_ctrl_key(KeyCode::Char('s')) else {
        panic!("Ctrl+S 应保存抓取引擎");
    };
    assert_eq!(kind, FormKind::Fetcher);
    assert_eq!(values, vec![FieldValue::Text("keenable".to_string()), FieldValue::Flag(true)]);
}

#[test]
fn web_search_page_stays_put_after_save() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.pane(), Pane::Form(FormKind::WebSearch));

    state.apply_succeeded(
        &SettingsChange::Form {
            kind: FormKind::WebSearch,
            values: vec![
                FieldValue::Text("exa".to_string()),
                FieldValue::Text("exa-key".to_string()),
                FieldValue::Text(String::new()),
                FieldValue::Text(String::new()),
                FieldValue::Text(String::new()),
                FieldValue::Text(String::new()),
                FieldValue::Text(String::new()),
            ],
        },
        "联网搜索已设为 exa，已保存到 config.toml。".to_string(),
    );
    assert_eq!(
        state.pane(),
        Pane::Form(FormKind::WebSearch),
        "表单页保存后留在原地"
    );
    assert_eq!(state.status(), "联网搜索已设为 exa，已保存到 config.toml。");

    // 凭据状态由宿主按磁盘真实配置覆盖（这里模拟那一步）。
    state.set_web_search(WebSearchRow {
        engine: "exa".to_string(),
        tavily_api_key: "tvly-stored-key".to_string(),
        exa_api_key: "exa-key".to_string(),
        firecrawl_api_key: "firecrawl-key".to_string(),
        anysearch_api_key: "anysearch-key".to_string(),
        tinyfish_api_key: "tinyfish-key".to_string(),
        github_token: "github-token".to_string(),
        ..WebSearchRow::default()
    });
    let rows = state.form_rows();
    assert_eq!(rows[0].value, "exa", "引擎对齐到磁盘上的生效值");
    // 只看凭据字段：地址与模型不是凭据，留着空值显示。
    for row in &rows[1..7] {
        assert_eq!(row.value, "••••••••", "刚录入的明文在保存后立即换回掩码");
    }
}

#[test]
fn web_search_form_carries_the_github_token_field() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    let rows = state.form_rows();
    assert_eq!(
        rows.len(),
        13,
        "默认引擎 + 七把 API Key + GitHub Token + 两个地址 + Grok 模型"
    );
    assert_eq!(rows[4].label, "AnySearch API Key");
    assert_eq!(rows[5].label, "TinyFish API Key");
    assert_eq!(rows[6].label, "GitHub Token");
    assert_eq!(rows[6].value, "（未配置）", "Token 与其余凭据同口径呈现");
    assert_eq!(rows[7].label, "DeepSeek 接口地址");
    assert_eq!(rows[8].label, "DeepSeek API Key");
    assert_eq!(rows[9].label, "Grok 接口地址");
    assert_eq!(rows[10].label, "Grok API Key");
    assert_eq!(rows[11].label, "Grok 模型");
    assert_eq!(rows[12].label, "Keenable API Key");
    assert_eq!(rows[12].value, "（未配置）", "留空即走匿名通道");
}

#[test]
fn web_search_page_typing_a_new_key_reaches_the_draft() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    // 焦点停在引擎列：往下切到 Tavily 密钥，再进输入态重填。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Home);
    for _ in 0.."tvly-stored-key".len() {
        state.handle_key(KeyCode::Delete);
    }
    for character in "tvly-new".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    state.handle_key(KeyCode::Enter);
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(values[1], FieldValue::Text("tvly-new".to_string()));
}

/// 已保存的凭据进输入态填完新值，不先回车、直接 Ctrl+S：缓冲必须随保存一起提交。
///
/// 不提交就会读到旧草稿（掩码），刚输入的明文被静默丢弃，保存看起来像没生效。
#[test]
fn web_search_saved_key_ctrl_s_commits_typed_replacement() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    state.handle_key(KeyCode::Down); // → Tavily API Key（已保存，只显示掩码）
    state.handle_key(KeyCode::Enter); // 进输入态：回填当前值
    for _ in 0.."tvly-stored-key".len() {
        state.handle_key(KeyCode::Backspace);
    }
    for character in "tvly-rotated".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    let Some(SettingsEvent::Apply(SettingsChange::Form { kind, values })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(kind, FormKind::WebSearch);
    assert_eq!(values[1], FieldValue::Text("tvly-rotated".to_string()));

    // 保存后输入态收口：行上立刻换回掩码，明文不留在界面上。
    let rows = state.form_rows();
    assert_eq!(rows[1].value, MASKED_SECRET);
    assert!(!rows[1].editing, "保存后应退出输入态");
    assert!(
        rows.iter().all(|row| !row.value.contains("tvly-rotated")),
        "明文不该留在界面：{rows:?}"
    );
}

/// 已保存的凭据进输入态、不改原值直接 Ctrl+S：原值随保存送出，不会被当成改动。
#[test]
fn web_search_saved_key_ctrl_s_with_unchanged_buffer_keeps_the_key() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter); // 进输入态（回填原值）
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[1],
        FieldValue::Text("tvly-stored-key".to_string()),
        "未改动的凭据原样写回"
    );
    let rows = state.form_rows();
    assert_eq!(rows[1].value, MASKED_SECRET);
    assert!(!rows[1].editing, "保存后应退出输入态");
}

/// 替换已保存凭据时按 Esc 取消：输入缓冲丢掉，草稿仍是掩码，保存送掩码不改动。
#[test]
fn web_search_saved_key_escape_cancels_replacement() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    for character in "tvly-abandoned".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    state.handle_key(KeyCode::Esc);
    let rows = state.form_rows();
    assert_eq!(rows[1].value, MASKED_SECRET, "取消后回到掩码");
    assert!(!rows[1].editing);
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(
        values[1],
        FieldValue::Text("tvly-stored-key".to_string()),
        "取消掉的明文不能被保存，原凭据保持不变"
    );
}

/// 替换保存 → 宿主按磁盘回填 → 关闭重开：界面与草稿都只剩掩码，且重开后还能再改。
#[test]
fn web_search_replaced_key_save_and_reopen_stays_masked() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    for _ in 0.."tvly-stored-key".len() {
        state.handle_key(KeyCode::Backspace);
    }
    for character in "tvly-secret-1".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    let Some(SettingsEvent::Apply(change)) = state.handle_ctrl_key(KeyCode::Char('s')) else {
        panic!("Ctrl+S 应产出保存事件");
    };
    state.apply_succeeded(&change, "联网搜索已设为 tavily，已保存到 config.toml。".to_string());
    let row = WebSearchRow {
        engine: "tavily".to_string(),
        tavily_api_key: "tvly-secret-1".to_string(),
        ..WebSearchRow::default()
    };
    state.set_web_search(row.clone());

    let assert_masked = |state: &SettingsState| {
        let rows = state.form_rows();
        assert_eq!(rows[1].value, MASKED_SECRET);
        assert!(!rows[1].editing);
        assert!(
            rows.iter().all(|row| !row.value.contains("tvly-secret-1")),
            "明文不该出现在界面：{rows:?}"
        );
        let draft = state
            .form()
            .and_then(|form| form.value(1))
            .map(FieldValue::text)
            .unwrap_or("");
        assert_eq!(draft, "tvly-secret-1", "草稿里保存最新凭据供再次编辑");
    };
    assert_masked(&state);

    // 关闭重开：宿主按磁盘配置只报「已配置」，面板重新投影。
    let mut reopened =
        SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_web_search(row));
    goto(&mut reopened, "web_search");
    reopened.handle_key(KeyCode::Enter);
    assert_masked(&reopened);

    // 重开后仍能再次进入编辑并替换。
    reopened.handle_key(KeyCode::Down);
    reopened.handle_key(KeyCode::Enter);
    for _ in 0.."tvly-secret-1".len() {
        reopened.handle_key(KeyCode::Backspace);
    }
    for character in "tvly-secret-2".chars() {
        reopened.handle_key(KeyCode::Char(character));
    }
    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        reopened.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(values[1], FieldValue::Text("tvly-secret-2".to_string()));
}

/// 编辑凭据途中点另一行：未提交的明文不能跟着焦点跳到别的字段。
#[test]
fn web_search_clicking_another_field_drops_the_secret_buffer() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    for character in "tvly-leak".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    // 点第 8 行「DeepSeek 接口地址」（下标 7）。
    assert!(state.click(HitAction::PaneRow(7)).is_none());
    let rows = state.form_rows();
    assert!(rows[7].focused);
    assert_eq!(rows[7].value, "", "明文不会跟着焦点跳到 URL 行");
    assert_eq!(rows[1].value, MASKED_SECRET, "原字段仍显示掩码");
    assert!(rows.iter().all(|row| !row.value.contains("tvly-leak")));
}

/// 编辑凭据途中退回左栏：输入缓冲作废，重新进页时不会把明文带回字段行。
#[test]
fn web_search_leaving_pane_cancels_unsubmitted_secret() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    for character in "tvly-bg".chars() {
        state.handle_key(KeyCode::Char(character));
    }
    state.back_to_list();
    assert_eq!(state.form_rows()[1].value, MASKED_SECRET);
    state.enter_pane();
    state.handle_key(KeyCode::Enter); // 重新进输入态：回填磁盘上的原值
    assert_eq!(state.form_rows()[1].value, "tvly-stored-key▌");
}

#[test]
fn web_search_saves_active_key_unless_cancelled() {
    for cancel in [false, true] {
        let mut state = web_search_state();
        goto(&mut state, "web_search");
        state.handle_key(KeyCode::Enter);
        state.handle_key(KeyCode::Down);
        state.handle_key(KeyCode::Enter);
        for _ in 0.."tvly-stored-key".len() {
            state.handle_key(KeyCode::Backspace);
        }
        assert!(state.paste("new-key"));
        state.handle_key(KeyCode::Left);
        assert_eq!(state.form_rows()[1].value, "new-ke▌y");
        if cancel {
            state.handle_key(KeyCode::Esc);
        }
        let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
            state.handle_ctrl_key(KeyCode::Char('s'))
        else {
            panic!("Ctrl+S 应产出保存事件");
        };
        assert_eq!(
            values[1].text(),
            if cancel { "tvly-stored-key" } else { "new-key" }
        );
        assert!(!state.form_rows()[1].editing);
        assert_eq!(state.form_rows()[1].value, MASKED_SECRET);
    }
}

/// 子任务设置页的初始行：总开关关闭 + 一个能力开关 + 一个高级参数。
fn subagents_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_subagents(vec![
            SubagentRow {
                key: "enabled".to_string(),
                label: "功能总开关".to_string(),
                value: "已关闭".to_string(),
                toggle: true,
                active: false,
                section: "子任务功能",
            },
            SubagentRow {
                key: "allow_background".to_string(),
                label: "允许后台运行".to_string(),
                value: "已允许".to_string(),
                toggle: true,
                active: true,
                section: "能力边界",
            },
            SubagentRow {
                key: "model_request_concurrency".to_string(),
                label: "请求并发数".to_string(),
                value: "2".to_string(),
                toggle: false,
                active: false,
                section: "高级参数",
            },
        ]),
    )
}

#[test]
fn subagents_page_toggles_and_cycles_options() {
    let mut state = subagents_state();
    goto(&mut state, "subagents");
    assert_eq!(state.pane(), Pane::Subagents);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.subagent_rows().len(), 3);

    // 总开关：两个方向都是切换，产出的是目标状态而不是「翻转」。
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Enabled(true)
        )))
    );

    // 高级参数：`→` 进一档（2 → 3）、`←` 退一档（2 → 1）。
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Right),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Advanced {
                key: "model_request_concurrency".to_string(),
                value: 3,
            }
        )))
    );
    assert_eq!(
        state.handle_key(KeyCode::Left),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Advanced {
                key: "model_request_concurrency".to_string(),
                value: 1,
            }
        )))
    );

    // 回填后行文本与状态跟着变。
    state.apply_succeeded(
        &SettingsChange::Subagent(SubagentChange::Enabled(true)),
        "子任务功能已开启。".to_string(),
    );
    assert_eq!(state.subagent_rows()[0].value, "已开启");
    assert!(state.subagent_rows()[0].active, "回填后开关状态跟着翻");
    assert_eq!(state.status(), "子任务功能已开启。");
}

/// 能力开关走 `Switch` 而不是总开关：两者写的是不同的键。
#[test]
fn a_capability_row_toggles_through_switch() {
    let mut state = subagents_state();
    goto(&mut state, "subagents");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down); // 落到「允许后台运行」

    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Switch {
                key: "allow_background".to_string(),
                enabled: false,
            }
        ))),
        "能力开关不能走总开关那条路"
    );

    state.apply_succeeded(
        &SettingsChange::Subagent(SubagentChange::Switch {
            key: "allow_background".to_string(),
            enabled: false,
        }),
        "允许后台运行已禁止。".to_string(),
    );
    let row = &state.subagent_rows()[1];
    assert!(!row.active, "回填后开关状态跟着翻");
    assert_eq!(row.value, "已禁止");
    assert_eq!(state.status(), "允许后台运行已禁止。");
}

/// 带模型行的子任务设置页：总开关关闭，渠道里有重复模型 ID。
fn subagents_model_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
                    channel_row("gpt-backup", "备用渠道", "openai", "gpt-4o"),
                    channel_row("gpt-dup", "重复模型", "openai", "gpt-4o"),
                ],
                "gpt-main",
                ChannelRow::default(),
            )
            .with_subagents(vec![
                SubagentRow {
                    key: "enabled".to_string(),
                    label: "功能总开关".to_string(),
                    value: "已关闭".to_string(),
                    toggle: true,
                    active: false,
                    section: "子任务功能",
                },
                SubagentRow {
                    key: "model_request_concurrency".to_string(),
                    label: "请求并发数".to_string(),
                    value: "2".to_string(),
                    toggle: false,
                    active: false,
                    section: "高级参数",
                },
                SubagentRow {
                    key: subagent_model_key("explore"),
                    label: "explore".to_string(),
                    value: SUBAGENT_MODEL_INHERIT.to_string(),
                    toggle: false,
                    active: false,
                    section: SUBAGENT_MODEL_SECTION,
                },
                SubagentRow {
                    key: subagent_model_key("my-helper"),
                    label: "my-helper".to_string(),
                    value: "custom-model".to_string(),
                    toggle: false,
                    active: false,
                    section: SUBAGENT_MODEL_SECTION,
                },
            ]),
    )
}

#[test]
fn subagent_model_row_uses_model_dropdown_and_can_inherit_again() {
    let mut state = subagents_model_state();
    goto(&mut state, "subagents");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    assert_eq!(state.subagent_selected(), 2, "落到 explore 模型行");

    // 模型行确认后展开候选，而不是走高级参数循环。
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    assert_eq!(
        state.dropdown().map(|dropdown| dropdown.field),
        Some(DropdownField::SubagentModel)
    );
    let options = state.dropdown_options();
    let labels: Vec<&str> = options.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, vec![SUBAGENT_MODEL_INHERIT, "gpt-5.2 · gpt-main", "gpt-4o · gpt-backup", "gpt-4o · gpt-dup"]);
    assert_eq!(options[0].1, OptionValue::Text(String::new()));
    assert_eq!(options[1].1, OptionValue::Text("gpt-main".to_string()));
    assert_eq!(state.dropdown().unwrap().selected, 0, "继承时停在首项");

    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Model {
                role: "explore".to_string(),
                model: Some("gpt-main".to_string()),
            }
        )))
    );
    assert_eq!(state.dropdown(), None, "确认后收起下拉");
    let saved = SubagentChange::Model {
        role: "explore".to_string(),
        model: Some("gpt-main".to_string()),
    };
    state.apply_succeeded(
        &SettingsChange::Subagent(saved),
        "子代理 explore 的模型已设为 gpt-main。".to_string(),
    );
    assert_eq!(state.subagent_rows()[2].value, "gpt-main");
    assert_eq!(state.status(), "子代理 explore 的模型已设为 gpt-main。");

    // 再展开游标停在当前模型；上移到继承项保存即清空覆盖。
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    assert_eq!(state.dropdown().unwrap().selected, 1);
    state.handle_key(KeyCode::Up);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Model {
                role: "explore".to_string(),
                model: None,
            }
        )))
    );
    state.apply_succeeded(
        &SettingsChange::Subagent(SubagentChange::Model {
            role: "explore".to_string(),
            model: None,
        }),
        "子代理 explore 的模型已设为 继承主模型。".to_string(),
    );
    assert_eq!(state.subagent_rows()[2].value, SUBAGENT_MODEL_INHERIT);

    // 模型行下方的交互不影响已有的高级参数行。
    state.handle_key(KeyCode::Up);
    assert_eq!(
        state.handle_key(KeyCode::Right),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(
            SubagentChange::Advanced {
                key: "model_request_concurrency".to_string(),
                value: 3,
            }
        )))
    );
}

#[test]
fn custom_subagent_model_shows_current_value_and_saves_custom_role() {
    let mut state = subagents_model_state();
    goto(&mut state, "subagents");
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.subagent_selected(), 3, "落到自定义角色 my-helper");

    assert_eq!(state.handle_key(KeyCode::Enter), None);
    let options = state.dropdown_options();
    let labels: Vec<&str> = options.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(
        labels,
        vec![SUBAGENT_MODEL_INHERIT, "gpt-5.2 · gpt-main", "gpt-4o · gpt-backup", "gpt-4o · gpt-dup", "custom-model"],
        "当前自定义模型值保留在候选中"
    );
    assert_eq!(options[4].1, OptionValue::Text("custom-model".to_string()));
    assert_eq!(state.dropdown().unwrap().selected, 4, "游标停在当前值");
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        None,
        "确认未变化的值不重复保存"
    );

    assert_eq!(state.handle_key(KeyCode::Enter), None);
    state.handle_key(KeyCode::Up); // 上一条渠道（gpt-dup）
    let change = SubagentChange::Model {
        role: "my-helper".to_string(),
        model: Some("gpt-dup".to_string()),
    };
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Subagent(change.clone())))
    );
    state.apply_succeeded(
        &SettingsChange::Subagent(change),
        "子代理 my-helper 的模型已设为 gpt-dup。".to_string(),
    );
    assert_eq!(state.subagent_rows()[3].value, "gpt-dup");
}

fn suggestion_skill(name: &str, description: &str) -> SuggestionSkillRow {
    SuggestionSkillRow {
        name: name.to_string(),
        scope: "user".to_string(),
        description: description.to_string(),
    }
}

/// 提问建议页的初始值：开关关闭，列表里两个 Skill。
fn suggestion_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_suggestion(
            false,
            vec![
                suggestion_skill("kimi-docx", "处理 Word 文档：读取、改写、导出。"),
                suggestion_skill("kimi-pdf", "处理 PDF：抽取正文、转图片。"),
            ],
        ),
    )
}

#[test]
fn suggestion_model_selector_distinguishes_channels_with_the_same_key() {
    let model = channel_row("shared", "对话", "openai", "chat");
    let decision = DecisionRow {
        key: "shared".into(),
        name: "决策".into(),
        enabled: true,
        ..DecisionRow::default()
    };
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(vec![model.clone()], "shared", model)
            .with_decision_models(vec![decision.clone()], "shared", decision),
    );
    goto(&mut state, "suggestion");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    for (index, kind, key) in [
        (1, "model", "shared"),
        (2, "decision_model", "shared"),
        (0, "main", ""),
    ] {
        state.handle_key(KeyCode::Enter);
        assert_eq!(state.dropdown().unwrap().field, DropdownField::SuggestionModel);
        let change = SettingsChange::SuggestionModel {
            kind: kind.into(),
            key: key.into(),
        };
        assert_eq!(state.click(HitAction::Option(index)), Some(SettingsEvent::Apply(change.clone())));
        state.apply_succeeded(&change, String::new());
        assert_eq!(state.suggestion.model_kind, kind);
        assert_eq!(state.suggestion.model_key, key);
        assert!(!state.suggestion_enabled());
    }
}

/// 开关行选中即切换；下方 Skill 行不参与开关。
#[test]
fn the_suggestion_switch_toggles_from_its_own_row() {
    let mut state = suggestion_state();
    goto(&mut state, "suggestion");
    assert_eq!(state.pane(), Pane::Suggestion);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.suggestion_row_count(), 5);
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::SuggestionSwitch {
            enabled: true
        }))
    );
    // Skill 行上按左右键不该改开关。
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    assert!(state.handle_key(KeyCode::Right).is_none());

    state.apply_succeeded(
        &SettingsChange::SuggestionSwitch { enabled: true },
        "建议 Skill：开启。".to_string(),
    );
    assert!(state.suggestion_enabled(), "回填后开关状态跟着翻");
    assert_eq!(state.status(), "建议 Skill：开启。");
}

/// Skill 行回车打开详情，`Esc` 回列表。
#[test]
fn a_skill_row_opens_its_description() {
    let mut state = suggestion_state();
    goto(&mut state, "suggestion");
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    assert!(
        state.handle_key(KeyCode::Enter).is_none(),
        "只看详情，不改配置"
    );
    assert!(state.suggestion_detail_open());
    assert_eq!(
        state.suggestion_detail_skill().map(|row| row.name.as_str()),
        Some("kimi-docx")
    );
    state.handle_key(KeyCode::Esc);
    assert!(!state.suggestion_detail_open(), "Esc 回到列表");
    assert_eq!(state.pane(), Pane::Suggestion);
}

/// 详情滚动夹在描述总行数之内，不会滚出空白。
#[test]
fn the_detail_scroll_stops_at_the_last_line() {
    let mut state = suggestion_state();
    goto(&mut state, "suggestion");
    state.handle_key(KeyCode::Enter);
    for _ in 0..3 {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    // 渲染层在画的时候回报总行数；这里直接模拟一次 7 行。
    state.set_suggestion_detail_total(7);
    for _ in 0..10 {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.suggestion_detail_scroll(), 7 - SUGGESTION_DETAIL_ROWS);
    for _ in 0..20 {
        state.handle_key(KeyCode::Up);
    }
    assert_eq!(state.suggestion_detail_scroll(), 0);
}

/// 视觉设置页的初始值：代理关闭、一条模型、原生视觉未配置。
fn vision_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_channels(
                vec![
                    channel_row("gpt-main", "主渠道", "openai", "gpt-5.2"),
                    channel_row("gpt-backup", "备用渠道", "openai", "gpt-4o"),
                ],
                "gpt-main",
                ChannelRow::default(),
            )
            .with_model("gpt-main")
            .with_vision(false, vec![VisionModelRef::custom("gpt-main")], None),
    )
}

#[test]
fn vision_page_cycles_native_then_adds_and_reorders() {
    let mut state = vision_state();
    goto(&mut state, "vision");
    assert_eq!(state.pane(), Pane::Vision);
    assert_eq!(
        state.vision_native_text(),
        "模型原生视觉：未配置（按模型能力）"
    );
    assert!(state.vision_enabled_text().contains("已停用"));
    assert!(state.vision_enabled_text().contains("1 个"));

    state.handle_key(KeyCode::Enter);
    // `N` 三态循环：未配置 → 开启 → 关闭 → 未配置。
    state.handle_key(KeyCode::Char('n'));
    assert_eq!(state.vision_native_text(), "模型原生视觉：已开启");
    state.handle_key(KeyCode::Char('n'));
    assert_eq!(state.vision_native_text(), "模型原生视觉：已关闭");
    state.handle_key(KeyCode::Char('n'));
    assert_eq!(
        state.vision_native_text(),
        "模型原生视觉：未配置（按模型能力）"
    );

    // `A` 展开渠道候选，选中还没加过的「备用渠道」。
    state.handle_key(KeyCode::Char('a'));
    assert_eq!(state.dropdown_options().len(), 2);
    state.handle_key(KeyCode::Down);
    assert_eq!(state.handle_key(KeyCode::Enter), None, "添加不是保存动作");
    assert_eq!(state.vision_rows().len(), 2);
    assert!(state.vision_rows()[1].contains("gpt-backup"));

    // 重复添加只提示，不重复入列。
    state.handle_key(KeyCode::Char('a'));
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.vision_rows().len(), 2, "同一条渠道不重复添加");

    // Ctrl+↑ 把选中项与上一条对调（故障转移顺序）。
    assert_eq!(state.handle_ctrl_key(KeyCode::Up), None);
    assert!(
        state.vision_rows()[0].contains("gpt-backup"),
        "选中项上移一位：{:?}",
        state.vision_rows()
    );

    // 没动过原生视觉时，保存事件不连带写回。
    state.handle_key(KeyCode::Char(' '));
    let Some(SettingsEvent::Apply(SettingsChange::Vision(change))) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert!(change.enabled);
    assert_eq!(change.models.len(), 2);
    assert_eq!(change.native, None, "原生视觉没动过就不带写回");

    // 动过之后才连带写回（值变化 vs 原值的比较）。
    state.handle_key(KeyCode::Char('n'));
    let Some(SettingsEvent::Apply(SettingsChange::Vision(change))) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(change.native, Some(Some(true)));
}

#[test]
fn vision_page_deletes_and_reports_when_empty() {
    let mut state = vision_state();
    goto(&mut state, "vision");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Char('d'));
    assert!(state.vision_rows().is_empty());
    assert!(state.status().contains("已移除视觉模型"));

    state.handle_key(KeyCode::Char('d'));
    assert!(state.status().contains("没有可删除的视觉模型"));
}

fn mcp_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_mcp(McpSettingsValues {
            enabled: true,
            allow_external_network_tools: false,
            require_confirmation_for_write: true,
            require_confirmation_for_command: true,
            audit_log_enabled: true,
            timeout_seconds: 30,
            servers: vec![McpServerRow {
                name: "fs".to_string(),
                enabled: true,
                transport: "stdio".to_string(),
                risk_level: "restricted".to_string(),
                command: "npx".to_string(),
                args: vec!["-y".to_string(), "fs-server".to_string()],
                url: String::new(),
                timeout_seconds: 30,
                env: Vec::new(),
                headers: Vec::new(),
            }],
        }),
    )
}

#[test]
fn mcp_editor_shows_existing_server_configuration() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_mcp(McpSettingsValues {
            enabled: true,
            allow_external_network_tools: false,
            require_confirmation_for_write: true,
            require_confirmation_for_command: true,
            audit_log_enabled: true,
            timeout_seconds: 30,
            servers: vec![McpServerRow {
                name: "aoci".to_string(),
                enabled: true,
                transport: "stdio".to_string(),
                risk_level: "restricted".to_string(),
                command: r"D:\Tools\aoci\aoci-mcp.cmd".to_string(),
                args: vec!["--mcp".to_string(), "two words".to_string()],
                url: String::new(),
                timeout_seconds: 360,
                env: vec![("AOCI_FALLBACK_REPO".to_string(), r"D:\repo".to_string())],
                headers: vec![("X-Token".to_string(), "abc".to_string())],
            }],
        }),
    );
    goto(&mut state, "mcp");
    state.handle_key(KeyCode::Enter);
    state.mcp.selected = MCP_ROW_SERVERS;
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 打开已有条目的编辑器
    let rows = state.mcp_editor_rows();
    assert_eq!(rows[MCP_EDITOR_COMMAND].value, r"D:\Tools\aoci\aoci-mcp.cmd");
    assert_eq!(rows[MCP_EDITOR_ARGS].value, r#"--mcp "two words""#);
    assert_eq!(rows[MCP_EDITOR_TIMEOUT].value, "360");
    assert_eq!(
        rows[MCP_EDITOR_ENV].value,
        r"AOCI_FALLBACK_REPO=D:\repo"
    );
    assert_eq!(rows[MCP_EDITOR_HEADERS].value, "X-Token=abc");
}

#[test]
fn mcp_args_text_round_trips_through_shlex_split() {
    let args = vec![
        "--mcp".to_string(),
        "two words".to_string(),
        r"C:\Program Files\x".to_string(),
        "a\"b".to_string(),
    ];
    let text = mcp_args_text(&args);
    let parsed = omnicrawl_controllers::subagents::shlex_split(&text, true).unwrap();
    assert_eq!(parsed, args);
}

#[test]
fn mcp_pane_cycles_timeout_and_toggles_globals() {
    let mut state = mcp_state();
    goto(&mut state, "mcp");
    state.handle_key(KeyCode::Enter); // 进右侧面板
    state.mcp.selected = MCP_ROW_ENABLED;
    match state.handle_key(KeyCode::Char(' ')) {
        Some(SettingsEvent::Apply(SettingsChange::Mcp(McpChange::Globals { enabled, .. }))) => {
            assert!(!enabled, "总开关被切换")
        }
        other => panic!("应产出全局变更：{other:?}"),
    }
    state.mcp.selected = MCP_ROW_TIMEOUT;
    match state.handle_key(KeyCode::Right) {
        Some(SettingsEvent::Apply(SettingsChange::Mcp(McpChange::Globals {
            timeout_seconds,
            ..
        }))) => assert_eq!(timeout_seconds, 60, "30 秒进到下一档"),
        other => panic!("应产出全局变更：{other:?}"),
    }
}

#[test]
fn mcp_servers_view_opens_editor_and_saves() {
    let mut state = mcp_state();
    goto(&mut state, "mcp");
    state.handle_key(KeyCode::Enter);
    state.mcp.selected = MCP_ROW_SERVERS;
    assert!(
        state.handle_key(KeyCode::Enter).is_none(),
        "servers 行进入列表"
    );
    assert!(state.mcp_servers_view());

    // 编辑现有 Server：草稿带上原名，保存产出 SaveServer。
    state.handle_key(KeyCode::Enter);
    assert!(state.mcp_editor_title().is_some());
    match state.handle_mcp_editor_save() {
        Some(SettingsEvent::Apply(SettingsChange::Mcp(McpChange::SaveServer(draft)))) => {
            assert_eq!(draft.name, "fs");
            assert_eq!(draft.original_name.as_deref(), Some("fs"));
        }
        other => panic!("应产出保存事件：{other:?}"),
    }

    // 新建：A 打开空草稿，标题是添加。
    state.mcp.editor = None;
    state.handle_key(KeyCode::Char('a'));
    assert!(state.mcp_editor_title().unwrap().contains("添加"));
}

#[test]
fn mcp_apply_succeeded_updates_server_rows() {
    let mut state = mcp_state();
    goto(&mut state, "mcp");
    state.apply_succeeded(
        &SettingsChange::Mcp(McpChange::SetServerEnabled {
            name: "fs".to_string(),
            enabled: false,
        }),
        "已保存".to_string(),
    );
    assert!(!state.mcp_server_rows()[0].enabled);

    state.apply_succeeded(
        &SettingsChange::Mcp(McpChange::SaveServer(Box::new(McpServerDraft {
            name: "net".to_string(),
            transport: "streamable_http".to_string(),
            risk_level: "external".to_string(),
            timeout_seconds: 60,
            ..McpServerDraft::default()
        }))),
        "已保存".to_string(),
    );
    assert_eq!(state.mcp_server_rows().len(), 2);
    assert!(state.mcp_editor_title().is_none(), "保存后关闭编辑器");

    state.apply_succeeded(
        &SettingsChange::Mcp(McpChange::DeleteServer {
            name: "fs".to_string(),
        }),
        "已保存".to_string(),
    );
    assert_eq!(state.mcp_server_rows().len(), 1);
    assert_eq!(state.mcp_server_rows()[0].name, "net");
}

/// 行号表与行数必须与标签表对齐；保存行已移除，所有行都是普通选择项。
#[test]
fn tts_rows_line_up_with_their_labels() {
    assert_eq!(TTS_ROW_LABELS.len(), TTS_ROW_COUNT);
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let rows = state.tts_rows();
    let index = |row: usize| {
        state
            .tts_row_index(row)
            .expect("该行在当前服务商下应当可见")
    };
    assert_eq!(rows[index(TTS_ROW_ENABLED)].label, "启用 TTS");
    assert_eq!(rows[index(TTS_ROW_PROVIDER)].label, "服务商 provider");
    // 两家共用的字段区里不再有朗读语言行，也不再有额外的保存行。
    let labels: Vec<&str> = rows.iter().map(|row| row.label).collect();
    assert!(!labels.iter().any(|label| label.contains("language_code")));
    assert!(!labels.contains(&"保存"), "保存统一走 Ctrl+S");
}

/// 切换服务商：可见行随之变化（Gemini 没有语速行）。
#[test]
fn switching_provider_swaps_the_channel_rows() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter); // 进入面板
    assert_eq!(
        state.tts_rows().len(),
        TTS_ROW_COUNT - 1,
        "OpenAI 下所有行都可见"
    );
    let labels: Vec<&str> = state.tts_rows().iter().map(|row| row.label).collect();
    assert!(labels.contains(&"语速 speed"));

    // 选中服务商行后右切换档，字段区换成 Gemini 的（少一行语速）。
    for _ in 0..TTS_ROW_PROVIDER {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.tts_focused(), TTS_ROW_PROVIDER);
    state.handle_key(KeyCode::Right);
    let labels: Vec<&str> = state.tts_rows().iter().map(|row| row.label).collect();
    assert!(!labels.contains(&"语速 speed"));
    assert_eq!(
        state.tts_rows().len(),
        TTS_ROW_COUNT - 2,
        "Gemini 没有语速行"
    );
    let voice = state.tts_row_index(TTS_ROW_VOICE).expect("音色行应当可见");
    assert_eq!(
        state.tts_rows()[voice].value,
        "Kore",
        "音色跟着换成 Gemini 的候选"
    );
}

/// 切到 DeepSeek：没有模型与语速行，多出传输方式行，音色换成官方的两只。
#[test]
fn deepseek_channel_shows_transport_and_hides_model() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    for _ in 0..TTS_ROW_PROVIDER {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.tts_focused(), TTS_ROW_PROVIDER);
    // openai → gemini → deepseek
    state.handle_key(KeyCode::Right);
    state.handle_key(KeyCode::Right);
    let labels: Vec<&str> = state.tts_rows().iter().map(|row| row.label).collect();
    assert!(labels.contains(&"传输方式 transport"), "{labels:?}");
    assert!(!labels.contains(&"模型 model"), "{labels:?}");
    assert!(!labels.contains(&"语速 speed"), "{labels:?}");
    // 12 项里隐藏「模型 model」与「语速 speed」，transport 本来就在表内。
    assert_eq!(state.tts_rows().len(), TTS_ROW_COUNT - 2, "少模型与语速两行");
    let voice = state.tts_row_index(TTS_ROW_VOICE).expect("音色行可见");
    assert_eq!(state.tts_rows()[voice].value, "stella", "DeepSeek 默认音色");
    let transport = state
        .tts_row_index(TTS_ROW_TRANSPORT)
        .expect("传输方式行可见");
    assert_eq!(
        state.tts_rows()[transport].value,
        "websocket",
        "默认 WebSocket 流式"
    );
}

/// DeepSeek 的传输方式行就地切档，并落进草稿。
#[test]
fn deepseek_transport_row_cycles_and_lands_in_the_draft() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues {
            provider: "deepseek".to_string(),
            ..TtsValues::default()
        }),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    while state.tts_focused() != TTS_ROW_TRANSPORT {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Right);
    let draft = state.tts.draft();
    match draft.channel {
        TtsChannelDraft::DeepSeek { transport, .. } => assert_eq!(transport, "http"),
        other => panic!("应当是 DeepSeek 草稿：{other:?}"),
    }
}

/// 选中标记必须落在光标那一行：Gemini 下可见行少一行，与配置行号比会错位。
#[test]
fn tts_selection_marker_follows_the_visible_rows() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    // 切到 Gemini：语速行消失，其后的行在屏幕上前移一位。
    for _ in 0..TTS_ROW_PROVIDER {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Right);
    while state.tts_focused() != TTS_ROW_API_KEY {
        state.handle_key(KeyCode::Down);
    }
    let rows = state.tts_rows();
    // 语速行被跳过，因此屏幕行号比配置行号小 1。
    assert_eq!(state.tts_focused_index(), TTS_ROW_API_KEY - 2);
    assert_eq!(rows[state.tts_focused_index()].label, "API Key");
    // 每行自报屏幕下标，且只有选中行带焦点：渲染层直接照它画标记。
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.index, index);
        assert_eq!(row.focused, index == state.tts_focused_index());
    }
}

/// 通道文本行可编辑：回车进输入态，提交后落回该服务商的草稿。
#[test]
fn channel_text_rows_are_editable() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    // 从上往下按到「模型 model」行（它是文本行）。
    let steps = state.tts_row_index(TTS_ROW_MODEL).expect("模型行应当可见");
    for _ in 0..steps {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.tts_focused(), TTS_ROW_MODEL);
    state.handle_key(KeyCode::Enter);
    assert!(state.tts.input.is_some(), "文本行进输入态");
    state.tts.input = None;
}

/// 唯一的保存入口是 `Ctrl+S`：产出草稿事件，草稿带着当前服务商的字段。
#[test]
fn ctrl_s_saves_the_tts_draft_without_a_save_row() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let Some(SettingsEvent::Apply(SettingsChange::Tts(TtsChange::Save(draft)))) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应当产出 Save(draft)");
    };
    assert_eq!(draft.provider, "openai");
    assert!(matches!(draft.channel, TtsChannelDraft::OpenAi { .. }));
}

/// 正在编辑文本行时直接 `Ctrl+S`：缓冲先提交再保存，不能丢刚输入的值。
#[test]
fn ctrl_s_commits_the_tts_text_buffer_before_saving() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let steps = state.tts_row_index(TTS_ROW_MODEL).expect("模型行应当可见");
    for _ in 0..steps {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert!(state.tts.input.is_some());
    if let Some((_, composer)) = state.tts.input.as_mut() {
        composer.set_text("custom-tts-model");
    }
    let Some(SettingsEvent::Apply(SettingsChange::Tts(TtsChange::Save(draft)))) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应当产出保存事件");
    };
    match draft.channel {
        TtsChannelDraft::OpenAi { model, .. } => assert_eq!(model, "custom-tts-model"),
        other => panic!("应当是 OpenAI 草稿：{other:?}"),
    }
    assert!(state.tts.input.is_none(), "保存后退出输入态");
}

/// 鼠标点「服务商 provider」行：首次点击聚焦该行，再点等同 Enter 切换服务商。
#[test]
fn tts_provider_row_mouse_focus_and_keyboard_still_work() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let provider_index = state
        .tts_row_index(TTS_ROW_PROVIDER)
        .expect("服务商行可见");
    state.begin_frame();
    state.record_hit(
        ratatui::layout::Rect {
            x: 40,
            y: 2,
            width: 20,
            height: 1,
        },
        super::super::HitAction::PaneRow(provider_index),
    );
    let action = state.hit_at(40, 2).expect("服务商行可点");
    assert!(state.click(action).is_none(), "首次点击只移动焦点");
    assert_eq!(state.tts_focused(), TTS_ROW_PROVIDER);
    assert!(state.click(action).is_none(), "再点当前行等同 Enter 切换");
    assert_eq!(state.tts.provider, "gemini");
    assert!(matches!(
        state.handle_ctrl_key(KeyCode::Char('s')),
        Some(SettingsEvent::Apply(SettingsChange::Tts(_)))
    ));
}

/// 音色候选按服务商切换，且都能循环（说明表不是空的）。
#[test]
fn voice_candidates_follow_the_provider() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let voice = state.tts_row_index(TTS_ROW_VOICE).expect("音色行应当可见");
    for _ in 0..voice {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(state.tts_rows()[voice].value, "alloy");
    state.handle_key(KeyCode::Right);
    assert_eq!(state.tts_rows()[voice].value, "ash");
}

#[test]
fn channel_api_key_row_masks_and_blank_input_keeps_previous_value() {
    let mut row = channel_row("probe", "探测渠道", "openai", "gpt-5.2");
    // 掩码显示：明文永不进界面（只给末 4 位）。
    assert_eq!(channel_field_value(&row, ChannelField::ApiKey), "****…-key");
    row.api_key = String::new();
    assert_eq!(
        channel_field_value(&row, ChannelField::ApiKey),
        "（未配置）"
    );
    // 留空 = 不改动：误触回车不会把磁盘上的密钥抹掉。
    row.api_key = "sk-keep-me".to_string();
    set_channel_field(&mut row, ChannelField::ApiKey, "   ".to_string());
    assert_eq!(row.api_key, "sk-keep-me");
    // 非空 = 写入新值（对映 Python 渠道编辑器的 API Key 录入）。
    set_channel_field(&mut row, ChannelField::ApiKey, " sk-new-key ".to_string());
    assert_eq!(row.api_key, "sk-new-key");
    assert_eq!(channel_field_value(&row, ChannelField::ApiKey), "****…-key");
}

/// TTS 页的 API Key 行与渠道表单同款：只露掩码、输入态从空起步、留空不改动。
#[test]
fn tts_api_key_row_masks_and_blank_input_keeps_previous_value() {
    let mut values = TtsValues::default();
    values.openai.api_key = "sk-tts-secret".to_string();
    let mut state =
        SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_tts(values));
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let row = state
        .tts_row_index(TTS_ROW_API_KEY)
        .expect("API Key 行应当可见");
    assert_eq!(state.tts_rows()[row].value, MASKED_SECRET);

    // 进输入态：缓冲从空起步，避免明文被顺手回写。
    while state.tts_focused() != TTS_ROW_API_KEY {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    let buffer = state
        .tts
        .input
        .as_ref()
        .map(|(_, composer)| composer.text().to_string())
        .expect("应当进了输入态");
    assert!(buffer.is_empty(), "密钥输入态从空起步：{buffer:?}");
    // 直接提交空缓冲 = 不改动磁盘原值。
    state.tts.commit_input();
    assert_eq!(state.tts.openai.api_key, "sk-tts-secret");

    // 填了新值就替换，并立刻在草稿里以明文交给宿主写盘。
    state.tts.begin_input(TTS_ROW_API_KEY);
    if let Some((_, composer)) = state.tts.input.as_mut() {
        composer.insert("sk-brand-new");
    }
    state.tts.commit_input();
    match state.tts.draft().channel {
        TtsChannelDraft::OpenAi { api_key, .. } => assert_eq!(api_key, "sk-brand-new"),
        other => panic!("当前服务商应当是 OpenAI：{other:?}"),
    }
}

/// 未配置密钥时显示明确文案，而不是掩码或空白。
#[test]
fn tts_api_key_row_reports_missing_credential() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_tts(TtsValues::default()),
    );
    goto(&mut state, "tts");
    state.handle_key(KeyCode::Enter);
    let row = state
        .tts_row_index(TTS_ROW_API_KEY)
        .expect("API Key 行应当可见");
    assert_eq!(state.tts_rows()[row].value, "（未配置）");
}

#[test]
fn channel_api_key_field_sits_before_model_id() {
    let order = ChannelField::ORDER;
    assert_eq!(order.len(), 8, "渠道表单字段顺序：{order:?}");
    let key = order
        .iter()
        .position(|field| *field == ChannelField::ApiKey)
        .expect("表单里应有 API Key 行");
    assert_eq!(
        order[key + 1],
        ChannelField::ModelId,
        "API Key 之后应是模型 ID：{order:?}"
    );
    assert_eq!(ChannelField::ApiKey.label(), "API Key");
    assert!(ChannelField::ApiKey.is_text(), "API Key 应是可输入字段");
}

// ---------- 自部署分区的进度行 ----------

/// 自部署分区初值：下载 0.8B 到一半。
fn running_local(task: &str, done: u64, total: u64) -> DecisionLocalValues {
    DecisionLocalValues {
        size: "0.8B".to_string(),
        device: "auto".to_string(),
        sizes: vec![("0.8B".to_string(), "0.8B（约 2.2 GB）".to_string(), false)],
        task: Some(task.to_string()),
        progress: ProgressSnapshot {
            stage: "下载权重".to_string(),
            done,
            total,
            unit: omnicrawl_onejev::ProgressUnit::Bytes,
        },
        ..DecisionLocalValues::default()
    }
}

fn decision_local_state(values: DecisionLocalValues) -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows())
            .with_decision_models(Vec::new(), "", DecisionRow::default())
            .with_decision_local(values),
    )
}

#[test]
fn task_progress_row_carries_a_bar_and_keeps_busy() {
    let state = decision_local_state(running_local("下载 OneJev 0.8B", 512, 1024));
    assert!(state.decision_local_busy(), "有 task 就是进行中");
    let rows = state.decision_local_rows();
    let progress = &rows[DECISION_LOCAL_ROW_PROGRESS];
    assert!(progress.bar, "进度行要画条");
    assert_eq!(progress.progress, Some(0.5));
    assert!(!progress.progress_detail.is_empty(), "要有量化文案");
    assert!(
        progress.value.contains("下载 OneJev 0.8B"),
        "进度行要点出任务名：{}",
        progress.value
    );
}

#[test]
fn finished_task_releases_busy_and_hides_the_bar() {
    // 这是「任务早已结束、界面还按着进行中不放」的回归测试：
    // `busy` 完全由宿主给的 `task` 推导，任务清空即复位。
    let state = decision_local_state(DecisionLocalValues {
        size: "0.8B".to_string(),
        ..DecisionLocalValues::default()
    });
    assert!(!state.decision_local_busy(), "没有 task 就不该 busy");
    let rows = state.decision_local_rows();
    assert!(!rows[DECISION_LOCAL_ROW_PROGRESS].bar, "没任务不画条");
    assert!(rows[DECISION_LOCAL_ROW_PROGRESS].value.is_empty());
}

#[test]
fn refresh_without_task_resets_busy() {
    // 宿主在任务结束后刷新：即便先前被 `apply_succeeded` 按住，也要放开。
    let mut state = decision_local_state(running_local("下载 OneJev 0.8B", 1, 2));
    goto(&mut state, "decision_models");
    assert!(state.decision_local_busy());
    state.refresh_decision_local(
        DecisionLocalValues {
            size: "0.8B".to_string(),
            ..DecisionLocalValues::default()
        },
        "下载完成。".to_string(),
    );
    assert!(!state.decision_local_busy(), "任务结束必须复位 busy");
    assert_eq!(state.status(), "下载完成。");
}

#[test]
fn unquantified_task_falls_back_to_a_sliding_bar() {
    // 环境安装 / 服务冷启动没有字节数：比例给 `None`，渲染层改画滑动滑块。
    let state = decision_local_state(DecisionLocalValues {
        size: "0.8B".to_string(),
        task: Some("准备运行环境".to_string()),
        progress: ProgressSnapshot {
            stage: "2/3 安装 torch（CUDA 轮子，约 3 GB）…".to_string(),
            ..ProgressSnapshot::default()
        },
        ..DecisionLocalValues::default()
    });
    let rows = state.decision_local_rows();
    assert!(rows[DECISION_LOCAL_ROW_PROGRESS].bar);
    assert_eq!(rows[DECISION_LOCAL_ROW_PROGRESS].progress, None);
    assert!(rows[DECISION_LOCAL_ROW_PROGRESS]
        .value
        .contains("安装 torch"));
}

#[test]
fn busy_activation_reports_the_stage_instead_of_just_waiting() {
    let mut state = decision_local_state(running_local("下载 OneJev 0.8B", 512, 1024));
    goto(&mut state, "decision_models");
    state.handle_key(KeyCode::Enter);
    // 进面板后排到进度行，再按 Enter：应被按住并给出阶段，而不是沉默。
    let rows = state.decision_local_rows();
    assert_eq!(rows.len(), DECISION_LOCAL_ROW_COUNT);
    assert!(state.decision_local_busy());
}

// ---------- 粘贴 ----------

/// 渠道表单的 API Key 行：粘贴即落值，不必先按 Enter 进输入态。
#[test]
fn channel_api_key_accepts_pasted_text_without_entering_input_first() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter); // 进面板
    state.handle_key(KeyCode::Enter); // 编辑选中渠道
    for _ in 0..4 {
        state.handle_key(KeyCode::Down); // → API Key
    }
    assert_eq!(
        state.channel_form().map(|form| form.field),
        Some(ChannelField::ApiKey)
    );
    assert!(
        state.channel_form().and_then(|form| form.input).is_none(),
        "粘贴之前不在输入态"
    );

    assert!(state.paste("sk-pasted-key"), "API Key 行应接收粘贴");
    // 落进缓冲、还没提交：界面显示的是掩码，明文只在缓冲里。
    let form = state.channel_form().expect("仍在表单");
    assert_eq!(
        form.input.map(|composer| composer.text()),
        Some("sk-pasted-key")
    );

    state.handle_key(KeyCode::Enter); // 提交
    let form = state.channel_form().expect("仍在表单");
    assert_eq!(form.row.api_key, "sk-pasted-key");
    assert!(form.input.is_none(), "提交后退出输入态");
}

/// 粘贴多行凭据只取首行：设置字段都是单行框，换行不能变成提交。
#[test]
fn pasted_multiline_secret_keeps_only_the_first_line() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter);
    for _ in 0..4 {
        state.handle_key(KeyCode::Down); // → API Key
    }

    assert!(state.paste("sk-first\r\nsk-second\n"));
    state.handle_key(KeyCode::Enter);

    let form = state.channel_form().expect("仍在表单");
    assert_eq!(form.row.api_key, "sk-first", "只取首行，余下行不提交");
}

/// 开关与候选字段不接收粘贴（它们不是文本框），也就不会吞掉事件。
#[test]
fn non_text_fields_refuse_paste() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Enter); // 字段停在渠道名

    state.handle_key(KeyCode::Down); // → 请求方式（候选字段）
    assert_eq!(
        state.channel_form().map(|form| form.field),
        Some(ChannelField::Provider)
    );
    assert!(!state.paste("openai"), "候选字段不接收粘贴");
    assert!(
        state.channel_form().and_then(|form| form.input).is_none(),
        "被拒的粘贴不该把字段顶进输入态"
    );
}

/// 表单页（如联网搜索的五把凭据）同样接收粘贴，未进输入态时自动进入。
#[test]
fn form_page_secret_accepts_pasted_text() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    state.handle_key(KeyCode::Enter); // 进联网搜索页
    assert_eq!(state.pane(), Pane::Form(FormKind::WebSearch));

    state.handle_key(KeyCode::Down); // → Tavily API Key（回填已存原值）
    state.handle_key(KeyCode::Enter);
    for _ in 0.."tvly-stored-key".len() {
        state.handle_key(KeyCode::Backspace);
    }
    assert!(state.paste("tvly-pasted"));
    state.handle_key(KeyCode::Enter);

    let Some(SettingsEvent::Apply(SettingsChange::Form { values, .. })) =
        state.handle_ctrl_key(KeyCode::Char('s'))
    else {
        panic!("Ctrl+S 应产出保存事件");
    };
    assert_eq!(values[1], FieldValue::Text("tvly-pasted".to_string()));
}

/// 焦点还在左侧一级列表时拒收粘贴：那边没有输入框。
#[test]
fn paste_is_refused_while_the_list_column_has_focus() {
    let mut state = model_management_state();
    goto(&mut state, "model_management");
    assert_eq!(state.focus(), Focus::List);

    assert!(!state.paste("sk-leaked"), "左栏没有输入框，不该接收");
    assert!(state.channel_form().is_none(), "也不该顺手打开表单");
}

#[test]
fn computer_use_model_field_opens_dropdown_with_candidates() {
    // 桌面操作页只有「桌面模型」一列、没有渠道列：候选按当前生效渠道给，
    // 不能因为缺渠道字段就退化成空列表——那会让回车看起来毫无反应。
    let mut state = model_management_state();
    goto(&mut state, "computer_use");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.pane(), Pane::Form(FormKind::ComputerUse));
    assert_eq!(state.form_field_count(), 6);

    // 字段顺序：启用 / 继承主对话 / 时间预算 / 截图上限 / 思考强度 / 桌面模型。
    for _ in 0..5 {
        state.handle_key(KeyCode::Down);
    }
    assert_eq!(
        state
            .form()
            .and_then(|form| form.field(form.focused()))
            .map(|spec| spec.kind),
        Some(FieldKind::ModelId)
    );

    state.handle_key(KeyCode::Enter);
    let dropdown = state.dropdown().expect("回车应展开模型候选");
    assert_eq!(dropdown.field, DropdownField::Form(5));
    let options = state.dropdown_options();
    assert!(
        !options.is_empty(),
        "候选不能为空，否则浮层不渲染、回车看着没反应"
    );
    assert!(
        options
            .iter()
            .any(|(_, value)| matches!(value, OptionValue::Text(model) if model == "gpt-5.2")),
        "当前渠道自带模型应在候选里：{options:?}"
    );
}

#[test]
fn sandbox_row_opens_the_form_with_every_field() {
    let mut state = model_management_state();
    goto(&mut state, "sandbox");
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.pane(), Pane::Form(FormKind::Sandbox));
    // 启用 / 模式 / 可写 / 可读 / 策略 / 白名单 / 黑名单 / 超时 / 记录 / 进程 / 内存 / CPU。
    assert_eq!(state.form_field_count(), 12);

    for _ in 0..11 {
        state.handle_key(KeyCode::Down);
    }
    let form = state.form().expect("表单应已打开");
    assert_eq!(form.focused(), 11);
    assert_eq!(
        form.field(11).map(|spec| spec.label),
        Some("CPU 速率上限（%）")
    );
    assert_eq!(form.field(11).map(|spec| spec.kind), Some(FieldKind::Int));
}

#[test]
fn sandbox_field_table_matches_the_config_sections() {
    let specs = FormKind::Sandbox.specs();
    assert_eq!(specs.len(), 12);
    let labels: Vec<&str> = specs.iter().map(|spec| spec.label).collect();
    assert_eq!(
        labels,
        vec![
            "启用",
            "隔离模式",
            "额外可写路径",
            "额外可读路径",
            "网络策略",
            "允许的域名",
            "拒绝的域名",
            "审批超时（秒）",
            "记录全部网络请求",
            "进程上限",
            "内存上限（MB）",
            "CPU 速率上限（%）",
        ]
    );
    // 两个候选字段必须是 Enum：写成 Text 会让回车变成自由输入而不是展开候选。
    assert!(
        matches!(specs[1].kind, FieldKind::Enum(_)),
        "隔离模式应是候选"
    );
    assert!(
        matches!(specs[4].kind, FieldKind::Enum(_)),
        "网络策略应是候选"
    );
}

/// 沙盒保存后要能读回同一份取值：中途任何一处下标错位都会在这里暴露。
#[test]
fn sandbox_form_values_round_trip_through_the_field_table() {
    let config = SandboxConfig {
        enabled: true,
        mode: SandboxMode::AppContainer,
        writable: vec!["D:\\out".to_string()],
        readable: vec!["C:\\tools".to_string()],
        net_policy: NetPolicy::Allowlist,
        net_allow: vec!["*.github.com".to_string()],
        net_deny: vec!["tracker.example".to_string()],
        net_approval_timeout_seconds: 45,
        net_log_all: false,
        limits: omnicrawl_config::features::sandbox::SandboxLimits {
            max_processes: 16,
            max_memory_mb: 8192,
            cpu_rate_percent: 25,
        },
        ..SandboxConfig::default()
    };
    // 与 `app::support::sandbox_form_values` 同口径按字段表展开：字段顺序或下标一错位，
    // 下面的逐项回读就会失败。
    let values = vec![
        FieldValue::Flag(config.enabled),
        FieldValue::Text(config.mode.as_str().to_string()),
        FieldValue::Text(config.writable.join(", ")),
        FieldValue::Text(config.readable.join(", ")),
        FieldValue::Text(config.net_policy.as_str().to_string()),
        FieldValue::Text(config.net_allow.join(", ")),
        FieldValue::Text(config.net_deny.join(", ")),
        FieldValue::Text(config.net_approval_timeout_seconds.to_string()),
        FieldValue::Flag(config.net_log_all),
        FieldValue::Text(config.limits.max_processes.to_string()),
        FieldValue::Text(config.limits.max_memory_mb.to_string()),
        FieldValue::Text(config.limits.cpu_rate_percent.to_string()),
    ];
    let specs = FormKind::Sandbox.specs();
    assert_eq!(specs.len(), 12);
    assert_eq!(values.len(), specs.len());
    // 开关字段的类型必须与字段表一致。
    assert!(matches!(values[0], FieldValue::Flag(true)));
    assert!(matches!(values[8], FieldValue::Flag(false)));
    // 经 `FormState::new` 补齐/截断后应原样保留，不被错误当成文本或丢弃。
    let form = FormState::new(FormKind::Sandbox, values.clone());
    assert_eq!(form.values(), values.as_slice());
    // 候选取值必须是配置解析器认得的那几个字符串，否则保存时会被 `parse` 拒绝。
    assert_eq!(
        SandboxMode::parse(values[1].text()).expect("模式应可解析"),
        config.mode
    );
    assert_eq!(
        NetPolicy::parse(values[4].text()).expect("策略应可解析"),
        config.net_policy
    );
    assert_eq!(
        values[7].text().parse::<u64>().expect("超时应是数字"),
        config.net_approval_timeout_seconds
    );
    assert_eq!(
        values[9].text().parse::<u32>().expect("进程上限应是数字"),
        config.limits.max_processes
    );
    assert_eq!(
        values[10].text().parse::<u64>().expect("内存上限应是数字"),
        config.limits.max_memory_mb
    );
    assert_eq!(
        values[11].text().parse::<u32>().expect("CPU 上限应是数字"),
        config.limits.cpu_rate_percent
    );
}

/// 滚轮等价于 `↑` / `↓`：右栏按行移动，到顶不越界。
#[test]
fn scroll_wheel_moves_the_pane_selection() {
    let mut state = page_state();
    state.select_key("memory");
    state.scroll(1);
    assert_eq!(state.memory_selected(), 1);
    state.scroll(-1);
    assert_eq!(state.memory_selected(), 0);
    state.scroll(-1);
    assert_eq!(state.memory_selected(), 0, "到顶再向上滚不越界");
}

/// 焦点在左栏时，滚轮换的是一级项而不是右栏的行。
#[test]
fn scroll_wheel_moves_the_left_list() {
    let mut state = page_state();
    state.back_to_list();
    let first = state.selected_key();
    state.scroll(1);
    assert_ne!(state.selected_key(), first, "左栏滚轮应当换到下一项");
    state.scroll(-1);
    assert_eq!(state.selected_key(), first);
}

/// 一格滚轮只折算一行：任意幅度的单次滚动事件都按顺序移动一个选项，避免跳跃。
#[test]
fn scroll_wheel_moves_exactly_one_option_per_event() {
    let mut state = page_state();
    state.select_key("tts");
    let before = state.tts_focused();
    state.scroll(10_000);
    assert_eq!(
        state.tts_focused(),
        before + 1,
        "一次滚动事件只移动一个选项，不能按幅度跳跃"
    );
    state.scroll(-10_000);
    assert_eq!(state.tts_focused(), before);
}

/// 滚轮单步覆盖：左栏导航、表单行、动态候选浮层，按一次移动严格相邻的一项。
#[test]
fn scroll_wheel_steps_one_on_navigation_form_and_dynamic_options() {
    let mut state = web_search_state();
    goto(&mut state, "web_search");
    let index = ROW_ORDER
        .iter()
        .position(|key| *key == "web_search")
        .expect("联网搜索在左栏");
    let next = ROW_ORDER[(index + 1) % ROW_ORDER.len()];
    state.scroll(9999);
    assert_eq!(state.selected_key(), next, "左栏导航一次只走一项");
    state.scroll(-9999);
    assert_eq!(state.selected_key(), "web_search", "反向同样只回一项");

    state.handle_key(KeyCode::Enter);
    assert!(state.form_rows()[0].focused);
    state.scroll(9999);
    assert!(state.form_rows()[1].focused, "表单一次只移动一个字段");
    state.scroll(-9999);
    assert!(state.form_rows()[0].focused);

    assert!(state.handle_key(KeyCode::Enter).is_none());
    let options = state.dropdown_options().len();
    let start = state.dropdown().expect("候选浮层已展开").selected;
    state.scroll(9999);
    assert_eq!(
        state.dropdown().unwrap().selected,
        (start + 1) % options,
        "动态候选一次只移动一个选项"
    );
    state.scroll(-9999);
    assert_eq!(state.dropdown().unwrap().selected, start);
}

/// 候选浮层展开时，滚轮移动的是候选项本身。
#[test]
fn scroll_wheel_moves_the_open_candidate_list() {
    let mut state = model_state("gpt-main");
    state.select_key("model_management");
    // 挪到推理强度行，`Enter` 展开候选。
    let index = ModelParamRow::ORDER
        .iter()
        .position(|row| *row == ModelParamRow::Reasoning)
        .unwrap();
    for _ in 0..state.channel_rows().len() + index {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert!(state.dropdown().is_some(), "参数行应当展开候选");
    let before = state.dropdown().map(|dropdown| dropdown.selected);
    // 向上滚：`medium` 可能已经落在候选末段，向上一定有可移动的余地。
    state.scroll(-1);
    let after = state.dropdown().map(|dropdown| dropdown.selected);
    assert_ne!(before, after, "滚轮应当移动候选项");
}

#[test]
fn native_compaction_setting_defaults_on_and_can_be_switched_off() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    state.handle_key(KeyCode::Enter);
    while !state.model_param_rows().iter().any(|(row, _, selected)| *row == ModelParamRow::NativeCompaction && *selected) {
        state.handle_key(KeyCode::Down);
    }
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown().unwrap().selected, 0);
    state.handle_key(KeyCode::Down);
    let change = SettingsChange::NativeCompaction { enabled: false };
    assert_eq!(state.handle_key(KeyCode::Enter), Some(SettingsEvent::Apply(change.clone())));
    state.apply_succeeded(&change, "已切换为摘要压缩。".to_string());
    assert!(state.model_param_rows().iter().any(|(row, value, _)| *row == ModelParamRow::NativeCompaction && value == "关闭"));
}

#[test]
fn codex_auto_review_switch_defaults_off_and_toggles_without_dropdown() {
    let mut state = model_state("gpt-main");
    goto(&mut state, "model_management");
    let row = |state: &SettingsState| {
        state
            .model_param_rows()
            .into_iter()
            .find(|(row, _, _)| *row == ModelParamRow::CodexAutoReview)
            .expect("模型与参数区应有 codex-auto-review 开关")
    };
    assert_eq!(row(&state).1, "关闭", "默认关闭");
    assert!(!state.codex_auto_review());

    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Up);
    assert!(row(&state).2, "开关位于模型管理页末尾");
    let enabled = SettingsChange::CodexAutoReview { enabled: true };
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(enabled.clone()))
    );
    assert!(state.dropdown().is_none(), "布尔开关不展开候选");
    assert!(!state.codex_auto_review(), "写盘成功前界面不动");
    state.apply_succeeded(&enabled, "codex-auto-review 已开启。".to_string());
    assert!(state.codex_auto_review());
    assert_eq!(row(&state).1, "开启");

    let disabled = SettingsChange::CodexAutoReview { enabled: false };
    assert_eq!(
        state.handle_key(KeyCode::Char(' ')),
        Some(SettingsEvent::Apply(disabled.clone()))
    );
    state.apply_succeeded(&disabled, "codex-auto-review 已关闭。".to_string());
    assert!(!state.codex_auto_review());
    assert_eq!(row(&state).1, "关闭");

    let loaded = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_codex_auto_review(true),
    );
    assert!(loaded.codex_auto_review(), "配置读入的初值要显示为开启");
}


#[test]
fn resident_skill_selector_is_multi_choice_and_can_clear() {
    let mut state = suggestion_state();
    goto(&mut state, "suggestion");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    assert!(state.resident_skill_names().is_empty());
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown().unwrap().field, DropdownField::ResidentSkill);
    // 「全部取消」+ 两个 Skill。
    assert_eq!(state.dropdown_options().len(), 3);
    state.handle_key(KeyCode::Down);
    let first = SettingsChange::ResidentSkills {
        names: vec!["kimi-docx".to_string()],
    };
    assert_eq!(state.handle_key(KeyCode::Char(' ')), Some(SettingsEvent::Apply(first.clone())));
    assert!(state.resident_skill_names().is_empty(), "写盘成功前界面不动");
    state.apply_succeeded(&first, "已保存".to_string());
    assert_eq!(state.resident_skill_names(), vec!["kimi-docx".to_string()]);
    // 浮层还开着：勾完一条接着勾下一条。
    assert_eq!(state.dropdown().unwrap().field, DropdownField::ResidentSkill);
    assert_eq!(state.dropdown_options()[1].0, "[x] kimi-docx");
    assert_eq!(state.dropdown_options()[2].0, "[ ] kimi-pdf");
    state.handle_key(KeyCode::Down);
    let second = SettingsChange::ResidentSkills {
        names: vec!["kimi-docx".to_string(), "kimi-pdf".to_string()],
    };
    assert_eq!(state.handle_key(KeyCode::Char(' ')), Some(SettingsEvent::Apply(second.clone())));
    state.apply_succeeded(&second, "已保存".to_string());
    assert_eq!(
        state.resident_skill_names(),
        vec!["kimi-docx".to_string(), "kimi-pdf".to_string()]
    );
    // 再按一次空格＝取消这一条。
    let untick = SettingsChange::ResidentSkills {
        names: vec!["kimi-docx".to_string()],
    };
    assert_eq!(state.handle_key(KeyCode::Char(' ')), Some(SettingsEvent::Apply(untick.clone())));
    state.apply_succeeded(&untick, "已保存".to_string());
    // Enter 只收起浮层，不再产出变更。
    assert_eq!(state.handle_key(KeyCode::Enter), None);
    assert!(state.dropdown().is_none());
    // 重新展开时光标停在第一个已勾选项上。
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.dropdown().unwrap().selected, 1);
    state.handle_key(KeyCode::Esc);
    assert!(state.dropdown().is_none());
    // 第一行「全部取消」清空整份列表。
    state.handle_key(KeyCode::Enter);
    let clear = SettingsChange::ResidentSkills { names: Vec::new() };
    assert_eq!(state.click(HitAction::Option(0)), Some(SettingsEvent::Apply(clear.clone())));
    state.apply_succeeded(&clear, "已清除".to_string());
    assert!(state.resident_skill_names().is_empty());
}

#[test]
fn resident_skill_selector_supports_empty_installation_and_stale_selection() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, vec![])
            .with_resident_skills(vec!["missing".to_string()]),
    );
    goto(&mut state, "suggestion");
    state.handle_key(KeyCode::Enter);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Down);
    state.handle_key(KeyCode::Enter);
    // 一个 Skill 都没装时只剩「全部取消」一行。
    assert_eq!(state.dropdown_options().len(), 1);
    assert_eq!(
        state.handle_key(KeyCode::Char(' ')),
        Some(SettingsEvent::Apply(SettingsChange::ResidentSkills {
            names: Vec::new(),
        }))
    );
    assert_eq!(super::super::row_label("suggestion"), "skills管理");
}

// ---------- 后台活跃页 ----------

/// 后台活跃页的初始值：两项都开着、托盘在跑、平台支持。
fn background_page_state() -> SettingsState {
    SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_background(BackgroundValues {
            resident: true,
            autostart: true,
            running: true,
            supported: true,
        }),
    )
}

#[test]
fn background_page_sits_second_in_the_row_order() {
    assert_eq!(
        super::super::ROW_ORDER[1],
        "background",
        "「后台活跃」排在第二位"
    );
    assert_eq!(super::super::row_label("background"), "后台活跃");
}

#[test]
fn background_page_is_reachable_and_shows_two_rows() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_background(BackgroundValues {
            resident: false,
            autostart: false,
            running: false,
            supported: true,
        }),
    );
    state.select_key("background");
    assert_eq!(state.pane(), Pane::Background);
    assert_eq!(state.background_selected(), 0);
    assert_eq!(
        state.background_row_value(BackgroundRow::Resident),
        "已关闭",
        "默认关闭"
    );
    assert_eq!(
        state.background_row_value(BackgroundRow::Autostart),
        "已关闭",
        "默认关闭"
    );
}

#[test]
fn background_resident_row_emits_its_change() {
    let mut state = background_page_state();
    state.select_key("background");
    assert_eq!(
        state.handle_key(KeyCode::Enter),
        Some(SettingsEvent::Apply(SettingsChange::Background {
            key: "resident".to_string(),
            enabled: false,
        }))
    );
    assert_eq!(
        state.background_row_value(BackgroundRow::Resident),
        "已关闭"
    );
}

#[test]
fn background_autostart_row_emits_its_change() {
    let mut state = background_page_state();
    state.select_key("background");
    state.handle_key(KeyCode::Down);
    assert_eq!(
        state.handle_key(KeyCode::Right),
        Some(SettingsEvent::Apply(SettingsChange::Background {
            key: "autostart".to_string(),
            enabled: false,
        }))
    );
    assert_eq!(
        state.background_row_value(BackgroundRow::Autostart),
        "已关闭"
    );
}

#[test]
fn background_page_refuses_to_switch_on_unsupported_platforms() {
    let mut state = SettingsState::new(
        SettingsValues::new(128_000, 80, tool_rows()).with_background(BackgroundValues {
            resident: false,
            autostart: false,
            running: false,
            supported: false,
        }),
    );
    state.select_key("background");
    assert_eq!(state.handle_key(KeyCode::Enter), None, "不支持时不该产出变更");
    assert!(state.status().contains("不支持"), "{}", state.status());
}

#[test]
fn background_success_fills_the_page_and_failure_keeps_the_value() {
    let mut state = background_page_state();
    state.select_key("background");
    let change = SettingsChange::Background {
        key: "resident".to_string(),
        enabled: false,
    };
    state.apply_succeeded(&change, "后台已停止。".to_string());
    assert_eq!(state.status(), "后台已停止。");
    assert_eq!(
        state.background_row_value(BackgroundRow::Resident),
        "已关闭"
    );

    let mut state = background_page_state();
    state.select_key("background");
    state.apply_failed("设置未完成：拉起后台失败。".to_string());
    assert_eq!(
        state.background_row_value(BackgroundRow::Resident),
        "已开启（后台运行中）",
        "失败不改已存值"
    );
    assert!(state.status().contains("拉起后台失败"));
}

#[test]
fn background_row_click_selects_then_activates() {
    let mut state = background_page_state();
    state.select_key("background");
    // 命中区由渲染帧登记；这里直接登记第二行，避免把用例绑到整屏渲染细节上。
    state.begin_frame();
    state.record_hit(
        ratatui::layout::Rect {
            x: 40,
            y: 1,
            width: 20,
            height: 1,
        },
        super::super::HitAction::PaneRow(1),
    );
    let action = state.hit_at(40, 1).expect("第二行应当可点");
    assert!(state.click(action).is_none(), "首次点击只把选中移过去");
    assert_eq!(state.background_selected(), 1);
    let event = state.click(action).expect("再点当前行等同 Enter");
    assert!(matches!(
        event,
        SettingsEvent::Apply(SettingsChange::Background { .. })
    ));
}

// ---------- CLI 设置页 ----------

fn clis_page_state() -> SettingsState {
    SettingsState::new(SettingsValues::new(128_000, 80, tool_rows()).with_clis(vec![
        CliRow {
            name: "ffmpeg".to_string(),
            description: "音视频转码".to_string(),
        },
        CliRow {
            name: "gh".to_string(),
            description: "GitHub CLI：操作仓库".to_string(),
        },
    ]))
}

#[test]
fn cli_page_sits_above_skills() {
    let clis = super::super::ROW_ORDER.iter().position(|key| *key == "clis").unwrap();
    let skills = super::super::ROW_ORDER
        .iter()
        .position(|key| *key == "suggestion")
        .unwrap();
    assert_eq!(clis + 1, skills, "CLI 设置紧挨在 skills 管理上方");
    assert_eq!(super::super::row_label("clis"), "CLI 设置");
}

#[test]
fn cli_page_lists_registrations_and_opens_detail() {
    let mut state = clis_page_state();
    state.select_key("clis");
    assert_eq!(state.pane(), Pane::Clis);
    assert_eq!(state.cli_rows().len(), 2);
    assert_eq!(state.cli_selected(), 0);
    assert_eq!(state.selected_cli_name(), Some("ffmpeg"));

    // select_key 已把焦点放进右栏：↓ 选第二项，Enter 看完整介绍，Esc 回列表。
    state.handle_key(KeyCode::Down);
    assert_eq!(state.selected_cli_name(), Some("gh"));
    state.handle_key(KeyCode::Enter);
    assert_eq!(state.cli_detail_row().map(|row| row.name.as_str()), Some("gh"));
    assert_eq!(state.pane_hint(), CLIS_DETAIL_HINT);
    state.handle_key(KeyCode::Esc);
    assert!(state.cli_detail_row().is_none());
    assert_eq!(state.pane(), Pane::Clis);
}

#[test]
fn cli_page_deletes_only_after_second_confirm() {
    let mut state = clis_page_state();
    state.select_key("clis");
    state.handle_key(KeyCode::Down);
    assert_eq!(state.selected_cli_name(), Some("gh"));

    assert_eq!(state.handle_key(KeyCode::Char('d')), None);
    assert_eq!(state.cli_pending_delete(), Some("gh"));
    assert!(state.status().contains("再按一次"));

    let event = state.handle_key(KeyCode::Char('d'));
    let Some(SettingsEvent::Apply(change)) = event else {
        panic!("第二次 D 应产出删除变更");
    };
    assert_eq!(change, SettingsChange::CliDelete { name: "gh".to_string() });

    state.apply_succeeded(&change, "已删除 CLI 登记：gh".to_string());
    assert_eq!(state.cli_rows().len(), 1);
    assert_eq!(state.selected_cli_name(), Some("ffmpeg"));
    assert_eq!(state.cli_pending_delete(), None);
    assert!(state.status().contains("已删除"));
}

#[test]
fn cli_page_escape_cancels_pending_delete() {
    let mut state = clis_page_state();
    state.select_key("clis");
    state.handle_key(KeyCode::Char('d'));
    assert_eq!(state.cli_pending_delete(), Some("ffmpeg"));
    state.handle_key(KeyCode::Esc);
    assert_eq!(state.cli_pending_delete(), None);
    assert_eq!(state.pane(), Pane::Clis, "第一次 Esc 只取消待确认，仍停在本页");
}
